//! Host cross-session virtual display slot ownership table, physical topology snapshot self-healing
//! and reclamation when the same peer reconnects.
//!
//! Root-cause design notes:
//! 1. Ownership switches atomically only after a newer generation of the same endpoint, purpose and
//!    logical session completes negotiation; on failure the existing virtual displays and transport
//!    stay unchanged.
//! 2. **Global slot ownership protection (`VirtualDisplaySlotRegistry`)**: records the
//!    authoritative `SessionId` currently owning each extended slot `0..3` and
//!    `SuperScreenExclusive`,
//!    so no late cleanup from an old session or concurrent cross-session request can tear down
//!    virtual displays already taken over by another active session;
//! 3. **Strict one-way lock order**: whenever hardware topology operations and in-memory state
//!    updates are combined, the one-way order `virtual_display_op_lock -> state` is always
//!    followed,
//!    and synchronous mutexes are never held across `.await`.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use nndesk_domain::{
    AccessMode, EndpointIdentity, MAX_EXTEND_VIRTUAL_DISPLAYS, SessionId, VirtualDisplayMode,
};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        control_router::reconcile_restored_displays,
        display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots},
        host_orchestrator::{
            ActiveHostSession, HostInternalState, HostSessionOrchestrator, HostSessionRecord,
        },
    },
    ports::media::VirtualDisplayHandle,
};

/// Maximum wait budget for closing an old QUIC connection that may be black-holed when replacing
/// the old session, so the new connection's handshake is not slowed.
const SUPERSEDED_TRANSPORT_CLOSE_BUDGET: Duration = Duration::from_millis(200);

enum RestorePolicy {
    RetainOnFailure,
    ForceRevoke,
    Reconnect(SessionId),
}

/// Cross-session ownership registry for virtual display hardware slots and the exclusive super
/// display.
#[derive(Clone, Debug, Default)]
pub(crate) struct VirtualDisplaySlotRegistry {
    extend_slot_owners: BTreeMap<u8, SessionId>,
    super_screen_owner: Option<SessionId>,
    pending_revocations: Vec<VirtualDisplayHandle>,
}

impl VirtualDisplaySlotRegistry {
    /// Creates an empty cross-session virtual display slot ownership table.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns the set of extended virtual display slots currently held by other active sessions
    /// (`!= session_id`).
    pub(crate) fn occupied_slots_excluding(&self, session_id: SessionId) -> BTreeSet<u8> {
        self.extend_slot_owners
            .iter()
            .filter_map(|(&slot, &owner)| (owner != session_id).then_some(slot))
            .collect()
    }

    /// Returns whether another active session currently holds the exclusive super display.
    pub(crate) fn has_other_session_super_screen(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
    }

    /// Returns whether another active session currently holds the super display or any extended
    /// virtual display.
    pub(crate) fn has_other_session_virtual_displays(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
            || self
                .extend_slot_owners
                .values()
                .any(|&owner| owner != session_id)
    }

    /// Resolves and validates the target virtual display slot for a session, blocking cross-session
    /// slot conflicts and exclusive super display takeover.
    pub(crate) fn resolve_slot_for_session(
        &self,
        session_slots: &SessionVirtualDisplaySlots,
        session_id: SessionId,
        requested_slot: u8,
        mode: VirtualDisplayMode,
    ) -> Result<u8, AppError> {
        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.has_other_session_virtual_displays(session_id) {
                    return Err(AppError::Conflict(
                        "Other active remote control sessions are using virtual displays, so the dedicated super display cannot be taken over".to_owned(),
                    ));
                }
                Ok(0)
            }
            VirtualDisplayMode::Extend => {
                if self
                    .super_screen_owner
                    .is_some_and(|owner| owner != session_id)
                {
                    return Err(AppError::Conflict(
                        "Another remote control session is in dedicated super display mode, so extended virtual displays cannot be mounted at the same time".to_owned(),
                    ));
                }
                let occupied_by_others = self.occupied_slots_excluding(session_id);
                if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
                    for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                        if !session_slots.has_extend_slot(candidate)
                            && !occupied_by_others.contains(&candidate)
                        {
                            return Ok(candidate);
                        }
                    }
                    return Err(AppError::InvalidState(format!(
                        "The extended virtual display limit was reached (at most {MAX_EXTEND_VIRTUAL_DISPLAYS})"
                    )));
                }
                if usize::from(requested_slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    return Err(AppError::InvalidState(format!(
                        "Extended virtual display slot #{requested_slot} is out of range (only 0..{} allowed)",
                        MAX_EXTEND_VIRTUAL_DISPLAYS - 1
                    )));
                }
                if occupied_by_others.contains(&requested_slot) {
                    return Err(AppError::Conflict(format!(
                        "Virtual display slot #{requested_slot} is used by another active session"
                    )));
                }
                Ok(requested_slot)
            }
        }
    }

    /// Registers the latest authoritative ownership of the slot or exclusive super display after
    /// the driver attach succeeds.
    pub(crate) fn record_attached(&mut self, session_id: SessionId, handle: &VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.extend_slot_owners
                    .retain(|_, owner| *owner != session_id);
                self.super_screen_owner = Some(session_id);
            }
            VirtualDisplayMode::Extend => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                }
                self.extend_slot_owners.insert(handle.slot, session_id);
            }
        }
    }

    /// Returns whether the given handle still belongs to the session, so targeted reclamation never
    /// tears down a slot or display that was taken over.
    pub(crate) fn owns(&self, session_id: SessionId, handle: &VirtualDisplayHandle) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen_owner == Some(session_id),
            VirtualDisplayMode::Extend => {
                self.extend_slot_owners.get(&handle.slot) == Some(&session_id)
            }
        }
    }

    /// Releases the ownership record of a single detached handle, returning whether it really
    /// belonged to this session before release.
    pub(crate) fn release_detached_handle(
        &mut self,
        session_id: SessionId,
        handle: &VirtualDisplayHandle,
    ) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                    true
                } else {
                    false
                }
            }
            VirtualDisplayMode::Extend => {
                if self.extend_slot_owners.get(&handle.slot) == Some(&session_id) {
                    self.extend_slot_owners.remove(&handle.slot);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// On session exit or `RestoreDisplays`, atomically claims the virtual display handles still
    /// owned by `session_id` and unregisters them;
    /// if a slot was taken over by a new session, the handle is skipped automatically so late
    /// cleanup cannot restore the new session's display.
    pub(crate) fn claim_owned_handles_for_teardown(
        &mut self,
        session_id: SessionId,
        slots: &mut SessionVirtualDisplaySlots,
    ) -> Vec<VirtualDisplayHandle> {
        let (super_handle, extend_handles) = slots.take_all_handles_for_teardown();
        let mut owned = Vec::new();
        if let Some(handle) = super_handle
            && self.super_screen_owner == Some(session_id)
        {
            self.super_screen_owner = None;
            owned.push(handle);
        }
        for (slot, handle) in extend_handles {
            if self.extend_slot_owners.get(&slot) == Some(&session_id) {
                self.extend_slot_owners.remove(&slot);
                owned.push(handle);
            }
        }
        owned
    }

    /// Whole-machine exit is cleaned up by the port as a whole, and earlier forced revocation
    /// retries must not carry over to the next run.
    pub(crate) fn clear_all(&mut self) {
        self.extend_slot_owners.clear();
        self.super_screen_owner = None;
        self.pending_revocations.clear();
    }
}

/// Extracts every non-virtual physical display from the display list, ensuring at least one is
/// marked primary when non-empty as a restore fallback.
pub(crate) fn extract_physical_displays(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    let mut physical: Vec<DisplayDescriptor> =
        displays.iter().filter(|d| !d.is_virtual).cloned().collect();
    if !physical.is_empty() && !physical.iter().any(|d| d.is_primary) {
        physical[0].is_primary = true;
    }
    physical
}

/// Removes the just-detached virtual display `display_id` from the cached topology; if exiting the
/// exclusive super display empties the list, refills it with the last known physical display
/// snapshot.
pub(crate) fn purge_detached_virtual_displays(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    detached_ids: &[u16],
) {
    if detached_ids.is_empty() {
        return;
    }
    current_displays.retain(|d| !(d.is_virtual && detached_ids.contains(&d.id)));
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else if !current_displays.is_empty() && !current_displays.iter().any(|d| d.is_primary) {
        if let Some(first_phys) = current_displays.iter_mut().find(|d| !d.is_virtual) {
            first_phys.is_primary = true;
        } else {
            current_displays[0].is_primary = true;
        }
    }
}

/// Resolves the real `display_id` of the virtual display actually detached by stable device name in
/// the latest topology, so after a renumber another virtual display reusing the old numeric ID is
/// never cleared.
pub(super) fn resolve_detached_display_ids_in_topology(
    current_displays: &[DisplayDescriptor],
    detached_handles: &[VirtualDisplayHandle],
) -> Vec<u16> {
    let mut ids = Vec::with_capacity(detached_handles.len());
    for handle in detached_handles {
        let Some(dev) = handle.device_name() else {
            continue;
        };
        if let Some(id) = current_displays
            .iter()
            .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            .map(|d| d.id)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// Single-display close and disconnect cleanup share the decision, so Windows device paths, macOS
/// display identifiers or compound tokens are never treated as opaque tokens.
pub(super) fn is_opaque_display_token(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty() && !token.contains(['=', '\\', '/', ':'])
}

/// Dedupes by stable identity; different devices that appeared in the same slot over time must all
/// be kept, so no detach handle is lost.
fn retain_unique(pending: &mut Vec<VirtualDisplayHandle>, handles: Vec<VirtualDisplayHandle>) {
    for handle in handles {
        let same_identity = pending.iter().any(|existing| {
            (!handle.token.is_empty() && existing.token == handle.token)
                || handle.device_name().is_some_and(|dev| {
                    existing
                        .device_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(dev))
                })
        });
        if !same_identity {
            pending.push(handle);
        }
    }
}

/// A legacy opaque token may refill the physical display by ID only when the just-claimed exclusive
/// primary matches the full snapshot.
fn exclusive_snapshot(
    handles: &[VirtualDisplayHandle],
    displays: &[DisplayDescriptor],
) -> Option<DisplayDescriptor> {
    match (handles, displays) {
        ([handle], [display])
            if handle.mode == VirtualDisplayMode::SuperScreenExclusive
                && is_opaque_display_token(&handle.token)
                && display.is_virtual
                && display.is_primary
                && display.id == handle.display_id =>
        {
            Some(display.clone())
        }
        _ => None,
    }
}

impl HostSessionOrchestrator {
    /// Lock the hardware first, then remove the session, so a reconnect cannot adopt the old
    /// display before it is stashed. The old connection is still returned for the caller to close
    /// if cleanup fails.
    pub(crate) fn remove_session_and_restore(
        &self,
        session_id: SessionId,
        force_restore: bool,
    ) -> Option<(ActiveHostSession, Result<(), AppError>)> {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (session, handles, snapshot) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut session = guard.remove_session(session_id)?;
            let handles = guard
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, &mut session.display_slots);
            if !force_restore && guard.keep_virtual_displays_on_disconnect {
                retain_unique(&mut guard.retained_virtual_displays, handles);
                return Some((session, Ok(())));
            }
            let snapshot = exclusive_snapshot(&handles, &guard.config.displays);
            (session, handles, snapshot)
        };
        let policy = if force_restore {
            RestorePolicy::ForceRevoke
        } else {
            RestorePolicy::RetainOnFailure
        };
        let result = self.restore_claimed_displays(&vdd_guard, handles, policy, snapshot);
        Some((session, result))
    }

    /// Failed handles are already quarantined and queued per policy, recording the retry reason
    /// without refusing unrelated new connections. The resident switch only affects ordinary
    /// stashed displays.
    pub(crate) fn cleanup_retained_virtual_displays_if_disabled(&self) {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (revoked, retained) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let revoked = std::mem::take(&mut guard.slot_registry.pending_revocations);
            let retained = if guard.keep_virtual_displays_on_disconnect {
                Vec::new()
            } else {
                std::mem::take(&mut guard.retained_virtual_displays)
            };
            (revoked, retained)
        };
        let revoke_result =
            self.restore_claimed_displays(&vdd_guard, revoked, RestorePolicy::ForceRevoke, None);
        let retained_result = self.restore_claimed_displays(
            &vdd_guard,
            retained,
            RestorePolicy::RetainOnFailure,
            None,
        );
        if let Err(err) = revoke_result {
            eprintln!(
                "A forcibly revoked virtual display still needs cleanup; isolated and waiting to retry: {err}"
            );
        }
        if let Err(err) = retained_result {
            eprintln!(
                "Cleaning up the staged virtual display failed; keeping the handle for a retry: {err}"
            );
        }
    }

    /// Calls the driver without the state lock and reconciles by the latest device name. Reconnect
    /// rollback only cleans up subscriptions of detached devices, including temporary displays not
    /// yet in the topology.
    /// When an old port only has opaque tokens, the physical display can be refilled only if the
    /// just-claimed unique exclusive primary was clearly detached and the full snapshot is
    /// unchanged.
    fn restore_claimed_displays(
        &self,
        _vdd_guard: &std::sync::MutexGuard<'_, ()>,
        handles: Vec<VirtualDisplayHandle>,
        policy: RestorePolicy,
        exclusive_snapshot: Option<DisplayDescriptor>,
    ) -> Result<(), AppError> {
        if handles.is_empty() {
            return Ok(());
        }
        let mut detached_handles = Vec::with_capacity(handles.len());
        let mut retry_handles = Vec::new();
        let mut first_error: Option<AppError> = None;
        let mut restored_exclusive = None;
        for handle in handles {
            let result = match self.virtual_display_port.as_deref() {
                None => Err(AppError::InvalidState(
                    "This host has not enabled the virtual display capability".to_owned(),
                )),
                Some(_) if handle.token.trim().is_empty() => Err(AppError::InvalidState(
                    "Cannot confirm the identity of the virtual display to unmount".to_owned(),
                )),
                Some(port) => port.restore_physical_topology(&handle),
            };
            match result {
                Ok(()) => {
                    restored_exclusive = exclusive_snapshot.as_ref();
                    detached_handles.push(handle);
                }
                Err(AppError::NotFound(_)) => detached_handles.push(handle),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    retry_handles.push(handle);
                }
            }
        }

        {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut detached_ids =
                resolve_detached_display_ids_in_topology(&guard.config.displays, &detached_handles);
            if detached_ids.is_empty()
                && let Some(snapshot) = restored_exclusive
                && guard.config.displays == std::slice::from_ref(snapshot)
            {
                detached_ids.push(snapshot.id);
            }
            let last_physical = guard.last_physical_displays.clone();
            purge_detached_virtual_displays(
                &mut guard.config.displays,
                &last_physical,
                &detached_ids,
            );
            if !detached_ids.is_empty() {
                guard.bump_topology_generation();
            }
            let state = &mut *guard;
            match policy {
                RestorePolicy::Reconnect(id) if let Some(owner) = state.sessions.get_mut(&id) => {
                    for handle in retry_handles {
                        state.slot_registry.record_attached(id, &handle);
                        owner
                            .display_slots
                            .restore_handle_after_failed_teardown(handle);
                    }
                    if first_error.is_some() && !detached_handles.is_empty() {
                        for handle in &detached_handles {
                            owner.unsubscribe_if_absent(handle.display_id, &state.config.displays);
                        }
                        reconcile_restored_displays(
                            owner,
                            &detached_ids,
                            &state.config.capabilities,
                            &state.config.displays,
                        )?;
                    }
                }
                RestorePolicy::RetainOnFailure => {
                    retain_unique(&mut state.retained_virtual_displays, retry_handles);
                }
                RestorePolicy::ForceRevoke | RestorePolicy::Reconnect(_) => {
                    retain_unique(&mut state.slot_registry.pending_revocations, retry_handles);
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// The same verified peer may hold a desktop remote session and a standalone app connection at
    /// the same time (in either order); other peers are still blocked by the existing desktop
    /// coexistence/interactive exclusivity rules.
    /// A same-purpose reconnect may only replace atomically with a higher generation of the same
    /// logical ID, and cannot use cross-purpose coexistence to bypass revocation or generation
    /// checks.
    pub(crate) fn check_slot_owner(
        &self,
        peer_id: &EndpointIdentity,
        purpose: crate::ports::transport::ConnectionPurpose,
        claim: Option<(uuid::Uuid, u64)>,
    ) -> Result<Option<SessionId>, AppError> {
        use crate::ports::transport::ConnectionPurpose;

        let guard = self.state.lock().expect("host state mutex poisoned");
        if purpose == ConnectionPurpose::StandaloneApp
            && let Some((id, _)) = claim
            && guard
                .revoked_app_claims
                .iter()
                .any(|(peer, revoked)| peer == peer_id && *revoked == id)
        {
            return Err(AppError::PermissionDenied(
                "The single app session was revoked by the host".into(),
            ));
        }
        let mut replaced = None;
        for owner in guard
            .sessions
            .values()
            .map(|entry| &entry.record)
            .filter(|record| record.owns_interactive_slot())
        {
            if owner.peer_endpoint == *peer_id {
                if owner.connection_purpose != purpose {
                    // Desktop remote control and standalone apps are coexisting purposes; identity
                    // is determined by the peer identifier verified by the transport layer.
                    continue;
                }
                if claim.is_some_and(|(id, generation)| {
                    id == owner.logical_session_id && generation > owner.session_generation
                }) {
                    replaced = Some(owner.session_id);
                    continue;
                }
                return Err(AppError::Conflict(format!(
                    "SessionConflict {{ active_kind: {:?} }}",
                    owner.connection_purpose
                )));
            }
            if owner.is_desktop_video_session()
                && owner.connection_purpose == ConnectionPurpose::Desktop
                && purpose == ConnectionPurpose::Desktop
                && claim.is_none_or(|(id, _)| id != owner.logical_session_id)
            {
                continue;
            }
            return Err(AppError::Conflict(format!(
                "SessionConflict {{ active_kind: {:?} }}",
                owner.connection_purpose
            )));
        }
        Ok(replaced)
    }

    /// Resident displays are handed over or old displays restored only after desktop negotiation
    /// succeeds. On driver failure the old connection is kept; standalone apps and lightweight
    /// tools take no part in display handover.
    pub(crate) fn commit_admission(
        &self,
        replaced: Option<SessionId>,
        mut incoming: ActiveHostSession,
    ) -> Result<(HostSessionRecord, Option<ActiveHostSession>), AppError> {
        let hardware = incoming.record.is_desktop_video_session().then(|| {
            self.virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned")
        });
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(hardware) = &hardware {
            let state = &mut *guard;
            if state.keep_virtual_displays_on_disconnect {
                state.handover_retained_displays(replaced, &mut incoming)?;
            } else if let Some(id) = replaced
                && let Some(owner) = state.sessions.get_mut(&id)
            {
                let handles = state
                    .slot_registry
                    .claim_owned_handles_for_teardown(id, &mut owner.display_slots);
                let snapshot = exclusive_snapshot(&handles, &state.config.displays);
                drop(guard);
                self.restore_claimed_displays(
                    hardware,
                    handles,
                    RestorePolicy::Reconnect(id),
                    snapshot,
                )?;
                guard = self.state.lock().expect("host state mutex poisoned");
            }
        }
        let stale = replaced.and_then(|id| guard.remove_session(id));
        let record = incoming.record.clone();
        guard.sessions.insert(record.session_id, incoming);
        Ok((record, stale))
    }

    /// Only closes the exact old connection that was atomically removed; a black-holed network must
    /// not hold up the new connection indefinitely.
    pub(crate) async fn retire_superseded(stale: ActiveHostSession, deadline: ShutdownDeadline) {
        let close_until = deadline
            .as_instant()
            .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
        let _ = tokio::time::timeout(
            SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
            stale
                .transport
                .close("superseded by authenticated reconnect", close_until),
        )
        .await;
    }
}

impl HostInternalState {
    /// Old displays cannot be torn down before negotiation is written; the device about to be
    /// detached is only excluded from a copy of the topology, keeping other desktop sessions'
    /// online displays.
    pub(crate) fn displays_for_admission(
        &self,
        replaced: Option<SessionId>,
    ) -> Vec<DisplayDescriptor> {
        let mut displays = self.config.displays.clone();
        if !self.keep_virtual_displays_on_disconnect
            && let Some(owner) = replaced.and_then(|id| self.sessions.get(&id))
        {
            let handles = owner.display_slots.active_handles();
            let mut detached = resolve_detached_display_ids_in_topology(&displays, &handles);
            if let Some(snapshot) = exclusive_snapshot(&handles, &displays) {
                detached.push(snapshot.id);
            }
            purge_detached_virtual_displays(&mut displays, &self.last_physical_displays, &detached);
        }
        displays
    }

    /// Merges the old connection and the stash pool on a copy, verifies by live device name and
    /// completes all subscriptions before publishing ownership, so old slots are not lost on
    /// failure.
    fn handover_retained_displays(
        &mut self,
        replaced: Option<SessionId>,
        incoming: &mut ActiveHostSession,
    ) -> Result<(), AppError> {
        let mut registry = self.slot_registry.clone();
        let mut retained = self.retained_virtual_displays.clone();
        if let Some(id) = replaced
            && let Some(owner) = self.sessions.get(&id)
        {
            let mut slots = owner.display_slots.clone();
            let owned = registry.claim_owned_handles_for_teardown(id, &mut slots);
            retain_unique(&mut retained, owned);
        }
        if incoming.record.granted_mode == AccessMode::FullControl && !retained.is_empty() {
            let id = incoming.record.session_id;
            let (adopted, remaining, discarded) = incoming.display_slots.adopt_retained_handles(
                retained,
                &self.config.displays,
                &registry.occupied_slots_excluding(id),
                registry.has_other_session_super_screen(id),
                registry.has_other_session_virtual_displays(id),
            );
            for handle in adopted {
                incoming.display_slots.subscribe_display(
                    handle.display_id,
                    incoming.record.current_profile.clone(),
                )?;
                registry.record_attached(id, &handle);
            }
            incoming.record.subscribed_displays =
                incoming.display_slots.subscribed_displays().clone();
            self.discarded_retained_displays.extend(discarded);
            retained = remaining;
        }
        self.slot_registry = registry;
        self.retained_virtual_displays = retained;
        Ok(())
    }
}
