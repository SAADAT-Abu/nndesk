//! Host session orchestrator: manages active sessions, the view-mode gate, multi-slot virtual
//! displays and multi-display subscriptions, and bounded reclamation.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessMode, AccessPolicy, BruteForceGuard, ChromaSubsampling, ColorDepth, DeviceOs,
    EndpointIdentity, SessionId, StreamProfile, TemporaryPin, VideoCodecKind,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, StreamNegotiation,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::HostAuthVerifier,
        control_router::{recompute_session_negotiation, reconcile_restored_displays},
        display_slots::{SessionVirtualDisplaySlots, rewrite_handle_device_rebinding},
        incoming_handshake::pin_params_for_policy,
        slot_ownership::{VirtualDisplaySlotRegistry, extract_physical_displays},
    },
    ports::{
        media::{DisplayInfo, VirtualDisplayHandle, VirtualDisplayPort},
        transport::PeerTransport,
    },
};

/// Host display enumeration dependency.
///
/// Design: real DXGI/SCK enumeration can only run on a desktop host, while desktop-less acceptance
/// tests and headless scenarios need a visible device snapshot consistent with the virtual display
/// port,
/// so that ID rebinding after "the device is really visible to the system once created" can be
/// verified in the same control loop.
/// Constraint: only injected by the composition root, and must return stable IDs consistent with
/// the device names in handle tokens, never guessing identity from temporary IDs.
pub type DisplayEnumerator = Arc<dyn Fn() -> Vec<DisplayInfo> + Send + Sync>;

/// Remote assistance authentication method gating policy: strictly constrains which interactive
/// authentication methods inbound connections may use.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AssistAuthMode {
    TempPinOnly,
    UnattendedOnly,
    #[default]
    Both,
}

/// Host static capabilities and initial display configuration.
#[derive(Clone, Debug)]
pub struct HostSessionConfig {
    pub host_name: String,
    pub host_os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub displays: Vec<DisplayDescriptor>,
    pub default_profile: StreamProfile,
}

/// Record of an active inbound session that passed authentication and completed negotiation.
#[derive(Clone, Debug)]
pub struct HostSessionRecord {
    pub session_id: SessionId,
    pub logical_session_id: uuid::Uuid,
    pub session_generation: u64,
    pub connection_purpose: crate::ports::transport::ConnectionPurpose,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub auth_method: AuthMethod,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub peer_capabilities: CodecCapabilities,
    pub initial_profile: StreamProfile,
    pub current_profile: StreamProfile,
    /// The most recent media config that was really committed successfully; never overwritten by a
    /// candidate profile still being rebuilt.
    pub last_committed_profile: StreamProfile,
    /// Runtime downgrade constraints paired with last_committed_profile, only updated on a real
    /// successful commit.
    pub last_committed_effective_fallback: Option<EffectiveStreamConstraint>,
    pub active_display_id: u16,
    pub subscribed_displays: BTreeMap<u16, StreamProfile>,
    pub force_relay: bool,
    pub selected_audio_output_device: Option<String>,
    pub selected_audio_input_device: Option<String>,
    pub accepted_at: DateTime<Utc>,
}

impl HostSessionRecord {
    /// When the same device is renumbered only the target moves, keeping the negotiated resolution
    /// and encoding parameters, so no display is re-picked before the topology refreshes.
    fn remap_active_display(&mut self, display_id: u16) {
        self.active_display_id = display_id;
        self.negotiated.display_id = display_id;
    }

    /// Only desktop video may wake the display, enumerate devices and attach virtual displays.
    pub fn is_desktop_video_session(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::Desktop
            && !self.peer_capabilities.supported_codecs.is_empty()
    }

    /// An app holds the interactive desktop exclusively even before binding a window; lightweight
    /// tools do not take a slot.
    pub fn owns_interactive_slot(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp
            || self.is_desktop_video_session()
    }
}

/// Session-level encoding fallback constraints already in effect: until the codec or
/// hardware/software preference is explicitly changed, the topology is reprobed, or a new session
/// starts,
/// routine bitrate/frame rate updates must not compute a downgraded session back to an unavailable
/// high-fidelity format.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveStreamConstraint {
    pub codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub reasons: Vec<String>,
}

/// The last successfully committed media config and the current candidate revision fence, used by
/// both the commit and rollback fences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedHostMediaProfile {
    pub profile: StreamProfile,
    pub effective_fallback: Option<EffectiveStreamConstraint>,
    pub revision: u64,
}

/// Atomic install result of one UpdateProfile; the composition root must not take another snapshot
/// or derive the candidate revision itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostMediaProfileTransaction {
    pub snapshot: CommittedHostMediaProfile,
    pub candidate_revision: u64,
    pub candidate_profile: StreamProfile,
    /// Independent negotiation snapshot at the moment the candidate is installed; restoring the
    /// committed profile later must not overwrite it.
    pub candidate_negotiation: StreamNegotiation,
}

/// Commit semantics of an effective stream update; format restore and candidate profile promotion
/// must go through different branches.
#[derive(Clone, Copy)]
enum EffectiveStreamUpdate<'a> {
    Legacy,
    ProfileRevision(u64),
    CommittedProfile(&'a StreamProfile),
}

pub(crate) struct ActiveHostSession {
    pub record: HostSessionRecord,
    pub transport: Arc<dyn PeerTransport>,
    pub display_slots: SessionVirtualDisplaySlots,
    pub prefer_hardware_codec: bool,
    pub peer_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
    pub effective_fallback: Option<EffectiveStreamConstraint>,
    pub media_revision: u64,
    pub rollback_snapshot: Option<CommittedHostMediaProfile>,
}

/// When A's committed-format restore overlaps candidate B, only A's last-committed fallback is
/// written, keeping B's runtime negotiation state intact.
///
/// The return value is only for A's restore caller; it is not the current candidate B's negotiation
/// and must not be written back to shared candidate fields.
fn commit_committed_format_during_candidate(
    entry: &mut ActiveHostSession,
    effective: StreamNegotiation,
) -> StreamNegotiation {
    let mut merged = effective;
    if let Some(previous) = entry.record.last_committed_effective_fallback.clone() {
        for reason in previous.reasons {
            if !merged.adjustment_reasons.contains(&reason) {
                merged.adjustment_reasons.push(reason);
            }
        }
    }
    let constraint = EffectiveStreamConstraint {
        codec: merged.selected_codec,
        chroma: merged.chroma,
        color_depth: merged.color_depth,
        reasons: merged.adjustment_reasons.clone(),
    };
    entry.record.last_committed_effective_fallback = Some(constraint);
    merged
}

pub(crate) struct HostInternalState {
    pub policy: AccessPolicy,
    pub assist_auth_mode: AssistAuthMode,
    pub platform_capabilities: HostPlatformCapabilities,
    pub brute_force: BruteForceGuard,
    pub temporary_pin: Option<TemporaryPin>,
    pub unattended_secret: Option<Vec<u8>>,
    pub config: HostSessionConfig,
    pub topology_generation: u64,
    pub last_physical_displays: Vec<DisplayDescriptor>,
    pub slot_registry: VirtualDisplaySlotRegistry,
    pub keep_virtual_displays_on_disconnect: bool,
    pub retained_virtual_displays: Vec<VirtualDisplayHandle>,
    pub discarded_retained_displays: Vec<VirtualDisplayHandle>,
    pub sessions: HashMap<SessionId, ActiveHostSession>,
    pub clipboard_owners: HashMap<EndpointIdentity, SessionId>,
    pub revoked_app_claims: VecDeque<(EndpointIdentity, uuid::Uuid)>,
    pub replaced_app_sessions: VecDeque<(SessionId, EndpointIdentity, uuid::Uuid)>,
}

impl HostInternalState {
    /// Increments the global display topology generation, used for multi-session topology delivery
    /// tracking and to block stale snapshots from async enumeration.
    pub(crate) fn bump_topology_generation(&mut self) -> u64 {
        self.topology_generation = self.topology_generation.saturating_add(1);
        self.topology_generation
    }

    /// Keeps the most recent standalone app physical IDs for locating kicks; an ordinary disconnect
    /// does not revoke authorization by itself.
    pub(crate) fn remove_session(&mut self, session_id: SessionId) -> Option<ActiveHostSession> {
        let session = self.sessions.remove(&session_id)?;
        self.clipboard_owners
            .retain(|_, owner| *owner != session_id);
        if session.record.connection_purpose
            == crate::ports::transport::ConnectionPurpose::StandaloneApp
        {
            if self.replaced_app_sessions.len() == 4096 {
                self.replaced_app_sessions.pop_front();
            }
            self.replaced_app_sessions.push_back((
                session.record.session_id,
                session.record.peer_endpoint.clone(),
                session.record.logical_session_id,
            ));
        }
        Some(session)
    }
}

/// Core host orchestrator: enforces access policy, brute-force lockout, capability negotiation,
/// multi-slot virtual display ownership isolation, and reclamation when the same peer reconnects.
pub struct HostSessionOrchestrator {
    pub(crate) admission: tokio::sync::Mutex<()>,
    pub(crate) interactive_desktop: fn() -> bool,
    pub(crate) virtual_display_op_lock: Mutex<()>,
    pub(crate) peer_handshake_locks: Mutex<HashMap<EndpointIdentity, Weak<tokio::sync::Mutex<()>>>>,
    pub(crate) state: Mutex<HostInternalState>,
    pub(crate) verifier: Arc<dyn HostAuthVerifier>,
    pub(crate) virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    pub(crate) display_enumerator: Option<DisplayEnumerator>,
    pub(crate) clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
}

impl HostSessionOrchestrator {
    /// Creates the host orchestrator, injecting the security policy, local capability config,
    /// authentication verifier and an optional multi-slot virtual display port.
    ///
    /// Design: the initial `assist_auth_mode` (`Both` or `TempPinOnly`) is derived from
    /// `policy.allow_unattended` at construction,
    /// avoiding an early hard-coded `Both` that left the policy and runtime authentication gating
    /// initially inconsistent.
    /// Constraint: the policy and default stream config must pass domain validation first; after
    /// that, `assist_auth_mode` is the authoritative gate at runtime.
    pub fn new(
        policy: AccessPolicy,
        config: HostSessionConfig,
        verifier: Arc<dyn HostAuthVerifier>,
        virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    ) -> Result<Self, AppError> {
        policy.validate()?;
        config.default_profile.validate()?;
        let last_physical_displays = extract_physical_displays(&config.displays);
        let assist_auth_mode = if policy.allow_unattended {
            AssistAuthMode::Both
        } else {
            AssistAuthMode::TempPinOnly
        };
        Ok(Self {
            admission: tokio::sync::Mutex::new(()),
            interactive_desktop: || false,
            virtual_display_op_lock: Mutex::new(()),
            peer_handshake_locks: Mutex::new(HashMap::new()),
            state: Mutex::new(HostInternalState {
                policy,
                assist_auth_mode,
                platform_capabilities: HostPlatformCapabilities::default(),
                brute_force: BruteForceGuard::new(),
                temporary_pin: None,
                unattended_secret: None,
                config,
                topology_generation: 1,
                last_physical_displays,
                slot_registry: VirtualDisplaySlotRegistry::new(),
                keep_virtual_displays_on_disconnect: false,
                retained_virtual_displays: Vec::new(),
                discarded_retained_displays: Vec::new(),
                sessions: HashMap::new(),
                clipboard_owners: HashMap::new(),
                revoked_app_claims: VecDeque::new(),
                replaced_app_sessions: VecDeque::new(),
            }),
            verifier,
            virtual_display_port,
            display_enumerator: None,
            clock: None,
        })
    }

    /// The composition root injects the host display enumeration dependency, so desktop-less
    /// acceptance tests and real DXGI enumeration reuse the same display control loop.
    pub fn with_display_enumerator(mut self, enumerate: DisplayEnumerator) -> Self {
        self.display_enumerator = Some(enumerate);
        self
    }

    /// Returns the injected display enumeration dependency; when the production composition root
    /// injects none, callers fall back to system enumeration.
    pub fn display_enumerator(&self) -> Option<DisplayEnumerator> {
        self.display_enumerator.clone()
    }

    /// The composition root injects a live check, so "not locked at startup" is never mistaken for
    /// permanent authorization.
    pub fn with_interactive_desktop(mut self, check: fn() -> bool) -> Self {
        self.interactive_desktop = check;
        self
    }

    /// The composition root injects a live clock callback, so the async handshake reads the latest
    /// time during network round trips rather than the inbound snapshot time.
    ///
    /// Design: keeps the `now` parameter in the inbound method signature for deterministic unit
    /// tests; once production injects a live clock,
    /// the precheck and final verification each read the latest timestamp, so temporary PIN or
    /// trust expiry checks do not lag while waiting for the peer's messages.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Resolves the timestamp to use at the current stage: calls the clock callback if a live clock
    /// is injected, otherwise falls back to `fallback`.
    pub(super) fn resolve_now(&self, fallback: DateTime<Utc>) -> DateTime<Utc> {
        self.clock.as_ref().map_or(fallback, |clock| clock())
    }

    /// Hot-updates the remote assistance authentication mode (`TempPinOnly` / `UnattendedOnly` /
    /// `Both`).
    ///
    /// Design: makes `assist_auth_mode` the single runtime authority and keeps the derived bit
    /// `policy.allow_unattended` in sync under the same state lock, so the confirmation semantics
    /// and gating of `AccessPolicy::evaluate_peer` stay consistent.
    /// Trade-off: `assist_auth_mode` overrides `policy.allow_unattended`, avoiding split-brain
    /// state when both are written externally.
    pub fn set_assist_auth_mode(&self, mode: AssistAuthMode) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.assist_auth_mode = mode;
        guard.policy.allow_unattended =
            matches!(mode, AssistAuthMode::UnattendedOnly | AssistAuthMode::Both);
    }

    /// Queries the remote assistance authentication mode in effect.
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode
    }

    /// Hot-updates the host platform capabilities and missing permission declarations.
    pub fn set_platform_capabilities(&self, capabilities: HostPlatformCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities = capabilities;
    }

    /// Queries the currently cached snapshot of the host platform capability matrix.
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities
            .clone()
    }

    /// Hot-updates the "keep virtual displays after remote control disconnects" switch (off by
    /// default).
    ///
    /// Design intent: when on, a disconnecting remote session (including being replaced by a
    /// reconnect from the same peer) no longer detaches the virtual displays it attached;
    /// instead the handles are stashed in `retained_virtual_displays` for automatic re-adoption on
    /// the next reconnect, meeting the need for an always-on high-resolution server desktop.
    pub fn set_keep_virtual_displays_on_disconnect(&self, enabled: bool) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .keep_virtual_displays_on_disconnect = enabled;
        if !enabled {
            self.cleanup_retained_virtual_displays_if_disabled();
        }
    }

    /// Queries the current state of the "keep virtual displays after remote control disconnects"
    /// switch.
    pub fn keep_virtual_displays_on_disconnect(&self) -> bool {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .keep_virtual_displays_on_disconnect
    }

    /// Returns a snapshot of the virtual display handles currently stashed for disconnect retention
    /// and waiting to be adopted on the next reconnect.
    pub fn retained_virtual_displays(&self) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .retained_virtual_displays
            .clone()
    }

    /// Takes and clears the list of retained virtual display handles discarded on re-adoption
    /// because the device was offline or invalid, for host logs/diagnostics to record explicitly.
    pub fn take_discarded_retained_displays(&self) -> Vec<VirtualDisplayHandle> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .expect("host state mutex poisoned")
                .discarded_retained_displays,
        )
    }

    /// Rotates the local 6-digit temporary assistance PIN and returns the new PIN.
    pub fn rotate_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<TemporaryPin, AppError> {
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// Issues and replaces the local 6-digit temporary assistance PIN per the current
    /// `AccessPolicy.pin_rotation` policy.
    pub fn rotate_temporary_pin_with_policy(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// Checks whether the current temporary PIN is still valid; rotates automatically per policy if
    /// it is missing, expired or already used once.
    pub fn ensure_fresh_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(pin) = guard.temporary_pin.as_ref()
            && pin.is_active(now)
        {
            return Ok(pin.clone());
        }
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// Configures or clears the unattended mode verification secret.
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .unattended_secret = secret;
    }

    /// Queries whether a non-empty unattended access secret is currently configured.
    ///
    /// Design: treats `None` and an empty byte slice alike as unconfigured, so the precheck and
    /// host status diagnostics share one definition without exposing the secret.
    /// Constraint: only reflects whether a secret exists; it does not replace the
    /// `assist_auth_mode` check for whether the mode is enabled.
    pub fn has_unattended_secret(&self) -> bool {
        let guard = self.state.lock().expect("host state mutex poisoned");
        guard
            .unattended_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    }

    /// Verifies an unattended proof against the current runtime secret and authentication policy,
    /// without changing the PIN, sessions or brute-force counters.
    ///
    /// Design: uses `assist_auth_mode` (`UnattendedOnly | Both`) directly as the only mode gate and
    /// checks for a non-empty
    /// `unattended_secret`, removing the redundant dependency on the derived bit
    /// `policy.allow_unattended` so split-brain state cannot wrongly refuse or allow.
    /// Constraint: diagnostics and end-to-end regressions reuse the same verifier as the real
    /// handshake, so an old proof always fails once the secret is cleared or emptied.
    pub fn verify_unattended_proof(
        &self,
        peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        now: DateTime<Utc>,
    ) -> bool {
        let guard = self.state.lock().expect("host state mutex poisoned");
        let method_allowed = proof.method == AuthMethod::UnattendedPassword
            && matches!(
                guard.assist_auth_mode,
                AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
            );
        let secret = guard.unattended_secret.as_deref().filter(|s| !s.is_empty());
        method_allowed
            && secret.is_some()
            && self
                .verifier
                .verify_proof(peer, nonce, proof, None, secret, now)
    }

    /// Updates the runtime security access policy.
    ///
    /// Design: keeps caller-updated fields such as `allow_incoming`, `trusted_peers` and
    /// `pin_rotation`,
    /// while forcing `policy.allow_unattended` to stay consistent with the current
    /// `assist_auth_mode`, so an external sync of an old
    /// `AccessPolicy` snapshot cannot overwrite `allow_unattended` back to `false` and split the
    /// policy.
    /// Constraint: `AccessPolicy::validate` must still pass before calling; to change whether
    /// unattended access is enabled, call `set_assist_auth_mode`.
    pub fn update_access_policy(&self, mut policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        policy.allow_unattended = matches!(
            guard.assist_auth_mode,
            AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
        );
        guard.policy = policy;
        Ok(())
    }

    /// Returns a snapshot of the security access policy in effect.
    pub fn access_policy(&self) -> AccessPolicy {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .policy
            .clone()
    }

    /// Returns the encoder capability matrix the host currently announces.
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities
            .clone()
    }

    /// Hot-updates the encoder and audio device capability matrix the host announces.
    pub fn update_host_capabilities(&self, capabilities: CodecCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities = capabilities;
    }

    /// Hot-updates the computer display name the host advertises (used to sync later `HostInfo`
    /// after the user renames this machine).
    pub fn update_host_name(&self, host_name: impl Into<String>) {
        let next = host_name.into();
        let trimmed = next.trim();
        if !trimmed.is_empty() {
            self.state
                .lock()
                .expect("host state mutex poisoned")
                .config
                .host_name = trimmed.chars().take(64).collect();
        }
    }

    /// Queries the computer display name the host currently advertises.
    pub fn host_name(&self) -> String {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .host_name
            .clone()
    }

    /// Atomically moves slots, subscriptions and main stream IDs by stable device name, so a reused
    /// old ID never cross-streams, and recomputes the active display's `StreamNegotiation`
    /// resolution.
    pub fn update_displays(&self, displays: Vec<DisplayDescriptor>) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let rebindings = self.take_port_device_rebindings();
        Self::apply_displays_locked(&mut guard, displays, &rebindings);
    }

    /// Consumes the device name mapping produced by a port-side PnP restart before topology
    /// alignment, so handles with old names never mismatch the new topology.
    fn take_port_device_rebindings(&self) -> Vec<(String, String)> {
        self.virtual_display_port
            .as_ref()
            .map(|port| port.take_device_rebindings())
            .unwrap_or_default()
    }

    /// Returns the current global display topology snapshot and its monotonically increasing
    /// generation, for multi-session sync and stale enumeration checks.
    pub fn displays_with_generation(&self) -> (u64, Vec<DisplayDescriptor>) {
        let guard = self.state.lock().expect("host state mutex poisoned");
        (guard.topology_generation, guard.config.displays.clone())
    }

    /// Returns whether the given session is still in the active session table.
    pub fn is_session_active(&self, session_id: SessionId) -> bool {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .contains_key(&session_id)
    }

    /// Conditional commit after an async resolution-drift enumeration completes:
    /// commits and advances the generation only when `session_id` is still valid and the current
    /// `topology_generation == expected_generation`;
    /// if the user closed a virtual display or another topology change advanced the generation
    /// during async enumeration, the stale snapshot is refused and `None` returned.
    /// Shares snapshot validation with direct control, so transient duplicate IDs cannot pollute
    /// the device binding history.
    pub fn try_commit_drifted_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        self.try_commit_control_displays(session_id, expected_generation, displays, None)
    }

    /// Under the lock, atomically refreshes the cached topology, aligns every active/stashed
    /// virtual display ID, recomputes active session negotiation and increments the topology
    /// generation.
    ///
    /// Device name rebinding must strictly precede `reconcile_display_ids`: after a PnP restart the
    /// old `\\.\DISPLAY#`
    /// may already belong to a new display, and aligning by ID/old name first would bind handles
    /// and subscriptions to a different display output.
    fn apply_displays_locked(
        guard: &mut HostInternalState,
        displays: Vec<DisplayDescriptor>,
        rebindings: &[(String, String)],
    ) -> u64 {
        let physical = extract_physical_displays(&displays);
        if !physical.is_empty() {
            guard.last_physical_displays = physical;
        }
        for entry in guard.sessions.values_mut() {
            entry.display_slots.apply_device_rebindings(rebindings);
        }
        for handle in &mut guard.retained_virtual_displays {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
        let host_caps = guard.config.capabilities.clone();
        for entry in guard.sessions.values_mut() {
            let remapped = entry.display_slots.reconcile_display_ids(&displays);
            if !remapped.is_empty() {
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                if let Some(&(_, new_active)) = remapped
                    .iter()
                    .find(|&&(old_id, _)| old_id == entry.record.active_display_id)
                {
                    entry.record.remap_active_display(new_active);
                }
            }
            if displays
                .iter()
                .any(|d| d.id == entry.record.active_display_id)
            {
                recompute_session_negotiation(entry, None, &host_caps, &displays, None);
            }
        }
        // Also aligns the IDs of stashed resident virtual display handles by stable device name, so
        // after a renumber an old ID reused by another virtual display is never cleared by mistake.
        for handle in &mut guard.retained_virtual_displays {
            if let Some(dev) = handle.device_name()
                && let Some(live) = displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            {
                handle.display_id = live.id;
            }
        }
        guard.config.displays = displays;
        guard.bump_topology_generation()
    }

    /// Reads the raw handles and generation after this attach completes, so two independent reads
    /// are never combined into state from different versions.
    pub fn active_display_attachment(
        &self,
        session_id: SessionId,
    ) -> Option<(u64, VirtualDisplayHandle)> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        let entry = guard.sessions.get(&session_id)?;
        let mut handles = entry
            .display_slots
            .active_handles()
            .into_iter()
            .filter(|handle| handle.display_id == entry.record.active_display_id);
        let handle = handles.next()?;
        handles
            .next()
            .is_none()
            .then_some((guard.topology_generation, handle))
    }

    /// The periodic broadcast only syncs the whole topology and is not invalidated by the user
    /// switching displays manually on the same topology.
    pub fn session_has_topology(&self, session_id: SessionId, generation: u64) -> bool {
        self.control_target_current(session_id, generation, None)
    }

    /// A manual display switch does not advance the topology generation; async attach and close
    /// must also check the main stream target under the same lock, so it never switches back to an
    /// old display.
    pub fn control_target_current(
        &self,
        session_id: SessionId,
        generation: u64,
        target: Option<u16>,
    ) -> bool {
        let guard = self.state.lock().expect("host state mutex poisoned");
        guard.topology_generation == generation
            && guard
                .sessions
                .get(&session_id)
                .is_some_and(|entry| target.is_none_or(|id| entry.record.active_display_id == id))
    }

    /// On close the slot may be renumbered by the topology commit, so the real main stream target
    /// must be read from the session record of the same generation.
    pub fn control_switch_target(&self, session_id: SessionId, generation: u64) -> Option<u16> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        let active = guard.sessions.get(&session_id)?.record.active_display_id;
        (guard.topology_generation == generation
            && guard
                .config
                .displays
                .iter()
                .any(|display| display.id == active))
        .then_some(active)
    }

    /// The display may have been closed or the primary changed during enumeration. All
    /// preconditions, rebinding and the topology commit happen in one critical section, with no
    /// partial write on refusal.
    ///
    /// Reorder handling: when a virtual display is added, real hosts renumber existing displays as
    /// a whole (A: 2 -> 3 while new display B takes 2),
    /// so this no longer refuses based on "is the target ID already used by another handle";
    /// instead it requires a complete and unique device identity
    /// to plan the target IDs of all handles first, then `apply_displays_locked` moves them
    /// atomically within the same critical section;
    /// a missing/duplicate identity, overlapping old IDs or collisions after the reorder make the
    /// plan fail and it stays refused, without relaxing validation.
    pub fn try_commit_control_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
        attachment: Option<(&VirtualDisplayHandle, u16)>,
    ) -> Option<u64> {
        if displays.is_empty()
            || displays.iter().enumerate().any(|(index, display)| {
                display.name.trim().is_empty()
                    || display.width == 0
                    || display.height == 0
                    || displays[..index].iter().any(|other| {
                        other.id == display.id || other.name.eq_ignore_ascii_case(&display.name)
                    })
            })
        {
            return None;
        }
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if guard.topology_generation != expected_generation {
            return None;
        }
        let entry = guard.sessions.get_mut(&session_id)?;
        if let Some((handle, target)) = attachment {
            let handles = entry.display_slots.active_handles();
            let selected = displays.iter().find(|display| display.id == target)?;
            if entry.record.active_display_id != handle.display_id
                || !handles.contains(handle)
                || !selected.is_virtual
                || handle
                    .device_name()
                    .is_some_and(|name| !name.eq_ignore_ascii_case(&selected.name))
            {
                return None;
            }
            let plan = entry.display_slots.plan_display_rebind(&displays)?;
            let planned = plan
                .iter()
                .find(|(old, _)| *old == handle.display_id)
                .map(|(_, new)| *new)?;
            if planned != target {
                return None;
            }
        }
        let rebindings = self.take_port_device_rebindings();
        Some(Self::apply_displays_locked(
            &mut guard,
            displays,
            &rebindings,
        ))
    }

    /// Reads the session's main stream identity and registered handles within one critical section,
    /// establishing the rollback baseline for an attach attempt.
    ///
    /// Design: the main stream ID may be reused by a later hot-plugged display, so recording only
    /// the ID would switch to a different display on rollback;
    /// the baseline must also carry the device identity so rollback can return to the original
    /// display by device name.
    pub fn display_attach_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<(Option<DisplayDescriptor>, Vec<VirtualDisplayHandle>)> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        let entry = guard.sessions.get(&session_id)?;
        let active = guard
            .config
            .displays
            .iter()
            .find(|display| display.id == entry.record.active_display_id)
            .cloned();
        Some((active, entry.display_slots.active_handles()))
    }

    /// Reclaims this attempt's virtual display attach that the system never confirmed, handing the
    /// session's main stream back to the display used before the attach.
    ///
    /// Design: when the driver created a display but enumeration never sees the target, the
    /// temporary ID stays in the slot table as the main stream indefinitely,
    /// and client retries keep taking new slots. Reclamation is strictly limited to the single
    /// handle "added beyond the pre-attach snapshot and not yet in the topology",
    /// located by slot, mode and token rather than guessing the device from an ID that may be
    /// reordered or reused; confirmed devices (whose IDs may have been reordered),
    /// handles replaced by a new request on the same slot, slots whose ownership moved and other
    /// sessions' displays are all kept.
    /// When the driver detach fails, the handle is kept as the retry basis for restore/disconnect
    /// cleanup, and the main stream goes back to the original display first so the session is not
    /// dragged down.
    /// Handing back the main stream is checked by device identity (name), so it never switches to
    /// another display when the old ID was reused by a hot-plugged one;
    /// a successful reclaim advances the topology generation, invalidating in-flight enumeration
    /// snapshots so they cannot broadcast the just-reclaimed display again.
    /// The caller must already hold this session's async display operation lock, so the "new handle
    /// difference" still accurately represents this request.
    pub fn rollback_unconfirmed_attachment(
        &self,
        session_id: SessionId,
        before: &[VirtualDisplayHandle],
        restore_active: Option<&DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let Some(current) = guard.sessions.get(&session_id).and_then(|entry| {
            SessionVirtualDisplaySlots::newly_attached_handle(
                before,
                &entry.display_slots.active_handles(),
            )
        }) else {
            return Ok(());
        };
        // No reclaim when identity is uncertain (no device name): there is no proof the display was
        // unconfirmed, so restore/disconnect cleanup handles it by token.
        let Some(device) = current.device_name() else {
            return Ok(());
        };
        // Confirmed: an online virtual display of the same device is already in the topology; even
        // if its ID was reordered it is a confirmed device and must not be torn down.
        let confirmed = displays
            .iter()
            .any(|display| display.is_virtual && device.eq_ignore_ascii_case(&display.name));
        if confirmed || !guard.slot_registry.owns(session_id, &current) {
            return Ok(());
        }
        let detached_id = current.display_id;
        let detached = match guard.sessions.get_mut(&session_id) {
            Some(entry) => match self.virtual_display_port.as_deref() {
                // Targeted detach by (slot + mode + token): even if the temporary ID now collides
                // with another display, only the one created by this attempt is torn down.
                Some(port) => entry.display_slots.detach_exact(port, &current),
                None => Err(AppError::InvalidState(
                    "This host has not enabled the virtual display capability".to_owned(),
                )),
            },
            None => return Ok(()),
        };
        let removed = matches!(&detached, Ok(true));
        if removed {
            guard
                .slot_registry
                .release_detached_handle(session_id, &current);
            // A successful teardown advances the generation immediately: even if converging the
            // main stream later fails, in-flight enumeration snapshots can no longer broadcast this
            // display back.
            guard.bump_topology_generation();
        }
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        // The main stream is handed back only while it still points at this attempt's unconfirmed
        // display; checking by device name avoids switching to another display when the old ID was
        // reused by a hot-plugged one.
        if entry.record.active_display_id == detached_id
            && let Some(previous) = restore_active.and_then(|expected| {
                (!expected.name.trim().is_empty())
                    .then_some(expected)
                    .and_then(|expected| {
                        displays
                            .iter()
                            .find(|display| display.name.eq_ignore_ascii_case(&expected.name))
                            .map(|display| display.id)
                    })
            })
        {
            entry.record.active_display_id = previous;
        }
        let detached_ids: Vec<u16> = removed.then_some(detached_id).into_iter().collect();
        reconcile_restored_displays(entry, &detached_ids, &host_caps, &displays)?;
        detached.map(|_| ())
    }

    /// A standalone rebind must also invalidate the old generation of concurrent enumerations, so
    /// later snapshots cannot overwrite the main stream ID.
    pub fn rebind_virtual_display_id(
        &self,
        session_id: SessionId,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if !Self::rebind_locked(entry, old_display_id, new_display_id) {
            return false;
        }
        guard.bump_topology_generation();
        true
    }

    /// Rebinding and the topology commit share the lock already held, so releasing it midway never
    /// exposes inconsistent subscriptions and main stream IDs.
    fn rebind_locked(
        entry: &mut ActiveHostSession,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        let rebound = entry
            .display_slots
            .rebind_display_id(old_display_id, new_display_id);
        if rebound {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
            if entry.record.active_display_id == old_display_id {
                entry.record.remap_active_display(new_display_id);
            }
        }
        rebound
    }

    /// Returns the display topology snapshot currently cached by the host.
    pub fn displays(&self) -> Vec<DisplayDescriptor> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .displays
            .clone()
    }

    /// Queries the target primary display currently bound to an active session.
    pub fn active_display_id(&self, session_id: SessionId) -> Option<u16> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.active_display_id)
    }

    /// Queries a snapshot of every multi-slot virtual display handle active in a session.
    pub fn session_virtual_displays(&self, session_id: SessionId) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.active_handles())
            .unwrap_or_default()
    }

    /// Queries every single-connection split-window subscription `(display_id -> StreamProfile)`
    /// mapping of a session.
    pub fn subscribed_displays(&self, session_id: SessionId) -> BTreeMap<u16, StreamProfile> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.subscribed_displays().clone())
            .unwrap_or_default()
    }

    /// Records the session that most recently got foreground input/focus activity as the sole owner
    /// of the clipboard shared with that peer, so desktop and standalone apps do not overwrite each
    /// other or steal focus.
    ///
    /// Returns `false` when the session does not exist or may not take ownership (e.g. view mode,
    /// ended session); callers must not infer success from it.
    pub fn set_clipboard_owner(&self, session_id: SessionId) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(entry) = guard.sessions.get(&session_id) else {
            return false;
        };
        if entry.record.granted_mode != AccessMode::FullControl {
            return false;
        }
        let peer = entry.record.peer_endpoint.clone();
        guard.clipboard_owners.insert(peer, session_id);
        true
    }

    /// Conditionally releases clipboard ownership: removes it only if this session currently holds
    /// ownership for that peer, letting closing/background sessions yield to the foreground one.
    pub fn release_clipboard_owner_if(&self, session_id: SessionId) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard
            .clipboard_owners
            .retain(|_, owner| *owner != session_id);
    }

    /// Only the session currently granted foreground activity by the verified peer has clipboard
    /// sync rights; with no valid owner, the first calling session claims it atomically.
    pub fn owns_clipboard_sync(&self, session_id: SessionId) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(peer) = guard
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.peer_endpoint.clone())
        else {
            return false;
        };
        if let Some(owner) = guard.clipboard_owners.get(&peer).copied() {
            if owner == session_id {
                return true;
            }
            if guard.sessions.contains_key(&owner) {
                return false;
            }
        }
        guard.clipboard_owners.insert(peer, session_id);
        true
    }

    /// Returns a snapshot of every active inbound session.
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// Explicitly syncs a session's hardware/software codec preference (including the
    /// software-rebuild-failure rollback case) and recomputes the authoritative
    /// `StreamNegotiation`.
    /// A preference change clears earlier runtime fallback constraints, allowing the hardware
    /// encoding the user requested to be tried again.
    pub fn set_session_hardware_codec(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.prefer_hardware_codec != enabled {
            entry.effective_fallback = None;
        }
        entry.prefer_hardware_codec = enabled;
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// Compatibility for old unfenced calls; while a candidate is pending only the runtime
    /// negotiation is updated, without promoting the profile, updating the committed fallback or
    /// clearing the rollback snapshot.
    pub fn commit_effective_stream(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::Legacy,
            effective,
        )
    }

    /// Commits a candidate profile behind both the session generation fence and the media revision
    /// fence; this is the only effective-stream path allowed to promote a candidate profile.
    pub fn commit_effective_stream_for_revision(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        expected_revision: u64,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::ProfileRevision(expected_revision),
            effective,
        )
    }

    /// Only commits a hardware switch / encoder restore format for an already confirmed profile,
    /// never promoting a pending candidate or clearing its rollback snapshot.
    ///
    /// `expected_committed_profile` must still equal the last-committed profile; so A's restore may
    /// overlap B pending,
    /// but if B committed first, a late A restore is refused. This path deliberately does not
    /// compare the candidate revision.
    pub fn update_effective_stream_without_promoting_profile(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        expected_committed_profile: &StreamProfile,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::CommittedProfile(expected_committed_profile),
            effective,
        )
    }

    /// Merges the effective stream under the same session lock, then decides by update semantics
    /// which last-committed fields may change.
    fn commit_effective_stream_inner(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        update: EffectiveStreamUpdate<'_>,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let entry = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("Session {session_id} not found")))?;
        if entry.record.session_generation != expected_generation {
            return Err(AppError::InvalidState(
                "The session generation changed; ignoring the expired effective stream config"
                    .to_owned(),
            ));
        }
        if let EffectiveStreamUpdate::ProfileRevision(expected_revision) = &update
            && entry.media_revision != *expected_revision
        {
            return Err(AppError::Conflict(format!(
                "The media revision changed (expected {expected_revision}, current {}); ignoring the expired commit stream",
                entry.media_revision
            )));
        }
        if let EffectiveStreamUpdate::CommittedProfile(expected_profile) = &update
            && &entry.record.last_committed_profile != *expected_profile
        {
            return Err(AppError::Conflict(
                "The committed profile for the effective stream changed; ignoring expired hardware or recovery results".to_owned(),
            ));
        }
        let candidate_pending = entry.record.current_profile != entry.record.last_committed_profile
            || entry.rollback_snapshot.is_some();
        if candidate_pending && matches!(update, EffectiveStreamUpdate::CommittedProfile(_)) {
            // Must return before the generic merge logic, so candidate B's negotiation and
            // effective_fallback are not read/taken early.
            return Ok(commit_committed_format_during_candidate(entry, effective));
        }
        let previous = entry.record.negotiated.clone();
        let mut merged = effective;
        merged.display_id = previous.display_id;
        for reason in &previous.adjustment_reasons {
            if !merged.adjustment_reasons.contains(reason) {
                merged.adjustment_reasons.push(reason.clone());
            }
        }
        let mut new_reasons: Vec<String> = merged
            .adjustment_reasons
            .iter()
            .filter(|reason| !previous.adjustment_reasons.contains(reason))
            .cloned()
            .collect();
        if let Some(prev) = entry.effective_fallback.take() {
            for reason in prev.reasons {
                if !new_reasons.contains(&reason) {
                    new_reasons.push(reason.clone());
                }
                if !merged.adjustment_reasons.contains(&reason) {
                    merged.adjustment_reasons.push(reason);
                }
            }
        }
        let constraint = EffectiveStreamConstraint {
            codec: merged.selected_codec,
            chroma: merged.chroma,
            color_depth: merged.color_depth,
            reasons: new_reasons,
        };
        entry.record.negotiated = merged.clone();
        entry.effective_fallback = Some(constraint.clone());
        match update {
            EffectiveStreamUpdate::ProfileRevision(_) => {
                entry.record.last_committed_profile = entry.record.current_profile.clone();
                entry.record.last_committed_effective_fallback = Some(constraint);
                entry.rollback_snapshot = None;
            }
            EffectiveStreamUpdate::CommittedProfile(_) => {
                entry.record.last_committed_effective_fallback = Some(constraint);
            }
            EffectiveStreamUpdate::Legacy => {
                if entry.rollback_snapshot.is_none()
                    && entry.record.current_profile == entry.record.last_committed_profile
                {
                    entry.record.last_committed_effective_fallback = Some(constraint);
                }
            }
        }
        Ok(merged)
    }

    /// Queries a session's current hardware/software codec preference (default `true`).
    pub fn session_prefers_hardware_codec(&self, session_id: SessionId) -> Option<bool> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.prefer_hardware_codec)
    }

    /// Queries the extended capability snapshot reported by a session's peer (`None` when an older
    /// viewer did not report it).
    pub fn peer_capabilities_ext(&self, session_id: SessionId) -> Option<PeerCapabilitiesExtInfo> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .and_then(|entry| entry.peer_capabilities_ext.clone())
    }

    /// Gets or lazily creates the async handshake mutex isolated per `peer_id`, automatically
    /// reclaiming weak entries with no active handshake.
    ///
    /// Design: when the same viewer reconnects concurrently, the whole handshake up to session
    /// registration must be serialized, so the later connection always replaces the earlier session
    /// after authentication,
    /// eliminating the race of two active video sessions and two encoder pumps; `Weak` storage
    /// prevents memory leaks from huge numbers of random `EndpointIdentity` values.
    pub(crate) fn peer_handshake_mutex(
        &self,
        peer_id: &EndpointIdentity,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .peer_handshake_locks
            .lock()
            .expect("peer handshake locks mutex poisoned");
        if let Some(existing) = guard.get(peer_id).and_then(Weak::upgrade) {
            return existing;
        }
        guard.retain(|_, weak| weak.strong_count() > 0);
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(peer_id.clone(), Arc::downgrade(&mutex));
        mutex
    }

    /// Revocation and admission are serialized; old IDs only map to the same peer and logical
    /// session; records are limited to the most recent 4096.
    pub async fn revoke_standalone_session(&self, session_id: SessionId) -> Option<SessionId> {
        let _admission = self.admission.lock().await;
        let mut state = self.state.lock().expect("host state mutex poisoned");
        let claim = state
            .sessions
            .get(&session_id)
            .map(|session| &session.record)
            .filter(|record| {
                record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
            })
            .map(|record| (record.peer_endpoint.clone(), record.logical_session_id))
            .or_else(|| {
                state
                    .replaced_app_sessions
                    .iter()
                    .find(|(id, _, _)| *id == session_id)
                    .map(|(_, peer, logical)| (peer.clone(), *logical))
            })?;
        let active = state
            .sessions
            .values()
            .find(|session| {
                session.record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
                    && session.record.peer_endpoint == claim.0
                    && session.record.logical_session_id == claim.1
            })
            .map(|session| session.record.session_id);
        if !state.revoked_app_claims.contains(&claim) {
            if state.revoked_app_claims.len() == 4096 {
                state.revoked_app_claims.pop_front();
            }
            state.revoked_app_claims.push_back(claim);
        }
        active
    }

    /// Disconnects and reclaims a single inbound session (passive network loss / channel end path):
    /// removes it from the active table, handles virtual displays per the resident switch, then
    /// closes the transport within bounds.
    pub async fn disconnect_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        self.disconnect_session_inner(session_id, reason, deadline, false)
            .await
    }

    /// An active kick first bans the standalone app's logical identity and locates the latest
    /// connection; for desktops it only forcibly detaches that session's virtual displays.
    pub async fn revoke_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        let revoke = self.revoke_standalone_session(session_id);
        let target = tokio::time::timeout(deadline.remaining(), revoke)
            .await
            .map_err(|_| {
                AppError::Timeout("Timed out waiting for the interactive session revocation".into())
            })?
            .unwrap_or(session_id);
        self.disconnect_session_inner(target, reason, deadline, true)
            .await
    }

    /// The session is removed and its slots handed over under the hardware lock first, then the
    /// transport is closed without the lock; even on driver failure the connection is closed and
    /// the cleanup error is reported first.
    async fn disconnect_session_inner(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
        force_restore: bool,
    ) -> Result<bool, AppError> {
        let Some((session, restore)) = self.remove_session_and_restore(session_id, force_restore)
        else {
            return Ok(false);
        };
        let close = session.transport.close(reason, deadline.as_instant()).await;
        restore.and(close)?;
        Ok(true)
    }

    /// Closes every active inbound connection by the shared absolute deadline, and unconditionally
    /// restores the topology of every active virtual display.
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.slot_registry.clear_all();
            guard.retained_virtual_displays.clear();
            if !guard.last_physical_displays.is_empty() {
                guard.config.displays = guard.last_physical_displays.clone();
            } else {
                guard.config.displays.retain(|d| !d.is_virtual);
            }
            guard.bump_topology_generation();
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for mut session in drained {
            {
                let _vdd_guard = self
                    .virtual_display_op_lock
                    .lock()
                    .expect("virtual display op mutex poisoned");
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let _ = session.display_slots.restore_all_for_session(port);
                }
            }
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
        }

        let restore_all_res = {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned");
            self.virtual_display_port
                .as_ref()
                .map_or(Ok(()), |port| port.restore_all())
        };
        restore_all_res?;
        Ok(())
    }
}

/// Confirmation state of one virtual display attach attempt.
///
/// Design: in the control loop, "has the system confirmed this attach" and "was this topology
/// delivered" are two separate things:
/// a failure of `apply_runner_and_broadcast_topology` covers both "never committed" and "committed
/// but the switch/send failed".
/// If rollback only looked at the latest topology, another session later committing a snapshot
/// missing this display would get the confirmed device torn down by mistake.
/// So the confirmation fact is recorded on the attempt object: once a commit succeeds it is
/// confirmed permanently, and a later snapshot missing it no longer triggers rollback;
/// only unconfirmed attempts are reclaimed against the pre-attach snapshot, and a failure is never
/// reported as success.
#[derive(Clone, Debug, Default)]
pub struct PendingDisplayAttach {
    before: Vec<VirtualDisplayHandle>,
    restore_active: Option<DisplayDescriptor>,
    confirmed: bool,
}

impl PendingDisplayAttach {
    /// Reads the pre-attach main stream identity and registered handles in one critical section,
    /// establishing this attempt's baseline.
    pub fn begin(host: &HostSessionOrchestrator, session_id: SessionId) -> Self {
        let (restore_active, before) = host
            .display_attach_baseline(session_id)
            .unwrap_or((None, Vec::new()));
        Self {
            before,
            restore_active,
            confirmed: false,
        }
    }

    /// Records the result of one topology commit: a successful commit confirms identity, and a
    /// later delivery failure must not roll back.
    pub fn observe_commit(&mut self, committed: bool) {
        self.confirmed |= committed;
    }

    /// Whether this attach has been confirmed by the system (a confirmed device is never rolled
    /// back, even if it briefly disappears from a snapshot).
    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    /// Only performs targeted reclamation for unconfirmed attempts; does nothing (without advancing
    /// the generation) when confirmed or nothing is reclaimable.
    pub fn rollback(
        &self,
        host: &HostSessionOrchestrator,
        session_id: SessionId,
    ) -> Result<(), AppError> {
        if self.confirmed {
            return Ok(());
        }
        host.rollback_unconfirmed_attachment(session_id, &self.before, self.restore_active.as_ref())
    }
}
