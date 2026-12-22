//! Reliable control message routing for established host sessions: enforces the `FullControl`
//! permission gate and cross-session slot ownership for multi-slot virtual display attach/detach
//! and single-connection multi-display subscriptions.
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, SessionId, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, KeyState, PeerCapabilitiesExtInfo,
    StreamNegotiation,
};

use nndesk_protocol::ReliableInputEvent;

use crate::{
    error::AppError,
    host::{
        auth::{
            apply_software_codec_clamp, fit_dimensions_within_caps, negotiate_stream_for_display,
        },
        display_slots::AUTO_VIRTUAL_DISPLAY_SLOT,
        host_orchestrator::{
            ActiveHostSession, CommittedHostMediaProfile, EffectiveStreamConstraint,
            HostMediaProfileTransaction, HostSessionOrchestrator,
        },
        slot_ownership::{
            purge_detached_virtual_displays, resolve_detached_display_ids_in_topology,
        },
    },
    ports::media::{InputInjector, VirtualDisplaySpec},
};

/// Reads the last successfully committed media config and the current candidate revision fence; the
/// two are deliberately independent so candidate B cannot pollute committed A.
fn committed_media_snapshot(entry: &ActiveHostSession) -> CommittedHostMediaProfile {
    CommittedHostMediaProfile {
        profile: entry.record.last_committed_profile.clone(),
        effective_fallback: entry.record.last_committed_effective_fallback.clone(),
        revision: entry.media_revision,
    }
}

/// Atomically installs the candidate under the same state lock the caller holds, returning the
/// exact transaction of this install.
///
/// Subscription can only fail on an illegal profile, so validation and subscription complete first;
/// a successful transaction never ends up
/// in a half state of "candidate installed but the caller has no revision". Standalone app sessions
/// keep the original behaviour of not recomputing the main stream.
fn apply_media_profile_update(
    entry: &mut ActiveHostSession,
    profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
    standalone_app: bool,
) -> Result<HostMediaProfileTransaction, AppError> {
    profile.validate()?;
    if !standalone_app {
        let active_display_id = entry.record.active_display_id;
        entry
            .display_slots
            .subscribe_display(active_display_id, profile.clone())?;
    }

    let previous = entry.record.current_profile.clone();
    let snapshot = committed_media_snapshot(entry);
    let candidate_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = Some(snapshot.clone());
    entry.media_revision = candidate_revision;
    entry.record.current_profile = profile.clone();
    if !standalone_app
        && (previous.preferred_codec != profile.preferred_codec
            || previous.chroma != profile.chroma
            || previous.color_depth != profile.color_depth)
    {
        entry.effective_fallback = None;
    }

    // Candidate negotiation is computed and snapshotted from the candidate profile under the same
    // lock; standalone apps only return the transaction and never write back the original main
    // stream state.
    let candidate_negotiation =
        negotiate_session_stream(entry, profile, Some(&previous), host_caps, displays, None);
    if !standalone_app {
        entry.record.negotiated = candidate_negotiation.clone();
        entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    }
    Ok(HostMediaProfileTransaction {
        snapshot,
        candidate_revision,
        candidate_profile: profile.clone(),
        candidate_negotiation,
    })
}

/// Restores the last successfully committed config; the caller must already have completed its own
/// transaction's revision fence.
fn restore_committed_media_profile(
    entry: &mut ActiveHostSession,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let restore_profile = entry.record.last_committed_profile.clone();
    let restore_fallback = entry.record.last_committed_effective_fallback.clone();
    let active_display_id = entry.record.active_display_id;
    if entry
        .display_slots
        .subscribe_display(active_display_id, restore_profile.clone())
        .is_err()
    {
        return false;
    }
    entry.record.current_profile = restore_profile;
    entry.effective_fallback = restore_fallback;
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    // Rollback itself advances the revision fence, so a late commit of a failed candidate can never
    // take effect again.
    entry.media_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = None;
    recompute_session_negotiation(entry, Some(candidate_profile), host_caps, displays, None);
    true
}

/// Compatibility fence for the old snapshot API; new callers should use the transaction API's exact
/// candidate_revision rather than this heuristic.
fn rollback_media_profile_entry(
    entry: &mut ActiveHostSession,
    snapshot: &CommittedHostMediaProfile,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let revision_matches = entry.media_revision == snapshot.revision
        || entry.media_revision == snapshot.revision.wrapping_add(1);
    if !revision_matches || &entry.record.current_profile != candidate_profile {
        return false;
    }
    restore_committed_media_profile(entry, candidate_profile, host_caps, displays)
}

/// Transaction rollback only accepts the current revision exactly equal to candidate_revision,
/// never guessing the candidate generation from the snapshot revision.
fn rollback_media_profile_transaction_entry(
    entry: &mut ActiveHostSession,
    transaction: &HostMediaProfileTransaction,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    if entry.media_revision != transaction.candidate_revision {
        return false;
    }
    restore_committed_media_profile(entry, &transaction.candidate_profile, host_caps, displays)
}

impl HostSessionOrchestrator {
    /// Returns the last successfully committed media config and the current candidate revision
    /// fence, never treating an uncommitted candidate as committed.
    pub fn committed_host_media_profile(
        &self,
        session_id: SessionId,
    ) -> Option<CommittedHostMediaProfile> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(committed_media_snapshot)
    }

    /// Atomically marks the current candidate committed per expected_revision; a stale revision
    /// returns `false`, and success does not advance the revision.
    pub fn commit_host_media_profile(
        &self,
        session_id: SessionId,
        expected_revision: u64,
        effective_fallback: Option<EffectiveStreamConstraint>,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if entry.media_revision != expected_revision {
            return false;
        }
        entry.record.last_committed_profile = entry.record.current_profile.clone();
        entry.record.last_committed_effective_fallback = effective_fallback;
        entry.rollback_snapshot = None;
        true
    }

    /// Only rolls back when the revision equals the snapshot value or its next candidate value, and
    /// the candidate is still the latest profile.
    pub fn rollback_host_media_profile(
        &self,
        session_id: SessionId,
        snapshot: &CommittedHostMediaProfile,
        candidate_profile: &StreamProfile,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_entry(entry, snapshot, candidate_profile, &host_caps, &displays)
    }

    /// Rolls back a candidate by atomic transaction; the last committed config is restored only
    /// when the current revision exactly equals `tx.candidate_revision`.
    pub fn rollback_host_media_profile_transaction(
        &self,
        session_id: SessionId,
        tx: &HostMediaProfileTransaction,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_transaction_entry(entry, tx, &host_caps, &displays)
    }

    /// Compatibility for older callers: uses the snapshot the router saved automatically before the
    /// candidate, likewise restoring the profile and runtime fallback.
    ///
    /// Returns `false` when the session does not exist, the snapshot does not match, the restored
    /// config is illegal or the current revision has changed.
    pub fn rollback_profile_if_unchanged(
        &self,
        session_id: SessionId,
        failed_profile: &StreamProfile,
        restore_profile: StreamProfile,
    ) -> bool {
        if restore_profile.validate().is_err() {
            return false;
        }
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if &entry.record.current_profile != failed_profile {
            return false;
        }
        let Some(snapshot) = entry.rollback_snapshot.clone() else {
            return false;
        };
        if snapshot.profile != restore_profile {
            return false;
        }
        rollback_media_profile_entry(entry, &snapshot, failed_profile, &host_caps, &displays)
    }

    /// Atomically handles UpdateProfile within a single state-lock acquisition, returning the
    /// snapshot, candidate revision and candidate profile.
    ///
    /// The composition root should commit/roll back using the returned value directly, and must not
    /// call `committed_host_media_profile` again or derive the revision by adding one.
    pub fn handle_profile_update_control(
        &self,
        session_id: SessionId,
        profile: &StreamProfile,
    ) -> Result<HostMediaProfileTransaction, AppError> {
        let message = ControlMessage::UpdateProfile(profile.clone());
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays = state.config.displays.clone();
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("Session {session_id} not found")))?;
        let purpose = entry.record.connection_purpose;
        if !purpose.allows_host_control(&message) {
            return Err(AppError::PermissionDenied(
                "This connection's purpose does not allow this control message".into(),
            ));
        }
        let standalone_app = purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp;
        if !standalone_app && !entry.record.is_desktop_video_session() {
            return Err(AppError::PermissionDenied(
                "This operation requires a desktop video session".into(),
            ));
        }
        apply_media_profile_update(entry, profile, &host_caps, &displays, standalone_app)
    }

    /// Handles reliable control messages for established sessions: strictly blocks `ViewOnly`
    /// modifying commands and supports ownership-protected multi-slot virtual display attach,
    /// single detach and multi-display subscription.
    /// Batch restore rolls back by handle source, and only screens this session has detached may
    /// clean up temporary subscriptions not yet in the topology.
    /// Standalone apps are routed by a purpose allowlist; video-free tools take no interactive slot
    /// and cannot use full-control permission to inject input or change the desktop topology.
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some((removed, restore)) = self.remove_session_and_restore(session_id, false)
            else {
                return Ok(());
            };
            if removed.record.is_desktop_video_session()
                && removed.record.granted_mode == AccessMode::FullControl
            {
                let release = input_injector.release_all_modifiers();
                return restore.and(release);
            }
            return restore;
        }

        // Messages touching virtual display hardware slots always take `virtual_display_op_lock`
        // first, strictly keeping the one-way lock order `virtual_display_op_lock -> state`.
        let changes_virtual_displays = matches!(
            message,
            ControlMessage::AttachVirtualDisplay { .. }
                | ControlMessage::DetachVirtualDisplay { .. }
                | ControlMessage::RequestVirtualDisplay { .. }
                | ControlMessage::RestoreDisplays
        );
        let _vdd_guard = changes_virtual_displays.then(|| {
            self.virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned")
        });

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let (detach_target, detach_owned_by_other_session) = match message {
            ControlMessage::DetachVirtualDisplay { display_id } => {
                let target = state
                    .config
                    .displays
                    .iter()
                    .find(|display| display.id == *display_id);
                let owned_by_other = state.sessions.iter().any(|(&sid, other)| {
                    sid != session_id
                        && other.display_slots.contains_display_id(*display_id, target)
                });
                (target, owned_by_other)
            }
            _ => (None, false),
        };
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("Session {session_id} not found")))?;
        let purpose = entry.record.connection_purpose;
        if !purpose.allows_host_control(message) {
            return Err(AppError::PermissionDenied(
                "This connection's purpose does not allow this control message".into(),
            ));
        }
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp {
            if let ControlMessage::UpdateProfile(profile) = message {
                let host_caps = state.config.capabilities.clone();
                let displays = state.config.displays.clone();
                apply_media_profile_update(entry, profile, &host_caps, &displays, true)?;
            }
            return Ok(());
        }
        if !entry.record.is_desktop_video_session()
            && (changes_virtual_displays
                || matches!(
                    message,
                    ControlMessage::InputReliable(_)
                        | ControlMessage::LockRemoteInput { .. }
                        | ControlMessage::TrackedLockRemoteInput { .. }
                        | ControlMessage::RequestInputElevation
                        | ControlMessage::PrivacyScreen { .. }
                        | ControlMessage::SetPrivacyMode { .. }
                        | ControlMessage::TrackedSetPrivacyMode { .. }
                        | ControlMessage::SwitchDisplay { .. }
                        | ControlMessage::SubscribeDisplay { .. }
                        | ControlMessage::UnsubscribeDisplay { .. }
                        | ControlMessage::UpdateProfile(_)
                        | ControlMessage::SetDisplayMode { .. }
                        | ControlMessage::SetDisplayScale { .. }
                        | ControlMessage::SetDisplayDpiScale { .. }
                        | ControlMessage::MobileViewportFitRequest { .. }
                ))
        {
            return Err(AppError::PermissionDenied(
                "This operation requires a desktop video session".into(),
            ));
        }
        let physical_display_count = state
            .config
            .displays
            .iter()
            .filter(|d| !d.is_virtual)
            .count();
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(
                    entry.record.granted_mode,
                    "Inject keyboard and mouse input events",
                )?;
                input_injector.inject_reliable(event)?;
                // Clipboard ownership moves only after real foreground interactive injection
                // succeeds: release events and rejected input must never take ownership.
                if claims_clipboard_ownership(event) {
                    let peer = entry.record.peer_endpoint.clone();
                    state.clipboard_owners.insert(peer, session_id);
                }
                Ok(())
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                apply_media_profile_update(entry, profile, &host_caps, &displays_snapshot, false)?;
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
                if entry.prefer_hardware_codec != *enabled {
                    entry.effective_fallback = None;
                }
                entry.prefer_hardware_codec = *enabled;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            } => {
                entry
                    .display_slots
                    .subscribe_display(*display_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::UnsubscribeDisplay { display_id } => {
                entry.display_slots.unsubscribe_display(*display_id);
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            } => {
                require_full_control(entry.record.granted_mode, "Mount a remote virtual display")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState(
                        "This host has not enabled the virtual display capability".to_owned(),
                    )
                })?;
                let resolved_slot = state.slot_registry.resolve_slot_for_session(
                    &entry.display_slots,
                    session_id,
                    *slot,
                    *mode,
                )?;
                let other_virtual_count = state
                    .slot_registry
                    .occupied_slots_excluding(session_id)
                    .len();
                let hz = u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60);
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count.saturating_add(other_virtual_count),
                    VirtualDisplaySpec {
                        slot: resolved_slot,
                        width: *width,
                        height: *height,
                        refresh_hz: hz,
                        make_primary: *mode == VirtualDisplayMode::SuperScreenExclusive,
                        mode: *mode,
                    },
                )?;
                let handle = entry
                    .display_slots
                    .ensure_unique_display_id(&handle, &displays_snapshot);
                state.slot_registry.record_attached(session_id, &handle);
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::DetachVirtualDisplay { display_id } => {
                require_full_control(
                    entry.record.granted_mode,
                    "Unmount a remote virtual display",
                )?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState(
                        "This host has not enabled the virtual display capability".to_owned(),
                    )
                })?;
                if detach_owned_by_other_session {
                    return Err(AppError::Conflict(format!(
                        "Virtual display #{display_id} is used by another active remote control session and cannot be closed separately"
                    )));
                }
                match entry
                    .display_slots
                    .detach_in_topology(port, *display_id, detach_target)
                {
                    Ok(removed) => {
                        state
                            .slot_registry
                            .release_detached_handle(session_id, &removed);
                    }
                    Err(AppError::NotFound(not_found_msg)) => {
                        let Some(target) = detach_target.filter(|display| display.is_virtual)
                        else {
                            return Err(AppError::NotFound(not_found_msg));
                        };
                        let retained = &mut state.retained_virtual_displays;
                        if let Some(index) = retained.iter().position(|handle| {
                            handle
                                .device_name()
                                .is_some_and(|name| name.eq_ignore_ascii_case(&target.name))
                        }) {
                            match port.detach_virtual_display(&retained[index]) {
                                Ok(()) | Err(AppError::NotFound(_)) => {
                                    retained.remove(index);
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            port.detach_untracked_virtual_display(*display_id, &target.name)?;
                        }
                        entry.display_slots.unsubscribe_display(*display_id);
                    }
                    Err(err) => return Err(err),
                }
                purge_detached_virtual_displays(
                    &mut state.config.displays,
                    &state.last_physical_displays,
                    &[*display_id],
                );
                state.topology_generation = state.topology_generation.saturating_add(1);
                let updated_displays = &state.config.displays;
                if entry.record.active_display_id == *display_id {
                    select_fallback_display(entry, updated_displays)?;
                    recompute_session_negotiation(entry, None, &host_caps, updated_displays, None);
                }
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                require_full_control(
                    entry.record.granted_mode,
                    "Change the remote display topology",
                )?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState(
                        "This host has not enabled the virtual display capability".to_owned(),
                    )
                })?;
                let (requested_slot, mode) = if *make_primary {
                    (0, VirtualDisplayMode::SuperScreenExclusive)
                } else {
                    (AUTO_VIRTUAL_DISPLAY_SLOT, VirtualDisplayMode::Extend)
                };
                let resolved_slot = state.slot_registry.resolve_slot_for_session(
                    &entry.display_slots,
                    session_id,
                    requested_slot,
                    mode,
                )?;
                let other_virtual_count = state
                    .slot_registry
                    .occupied_slots_excluding(session_id)
                    .len();
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count.saturating_add(other_virtual_count),
                    VirtualDisplaySpec {
                        slot: resolved_slot,
                        width: *width,
                        height: *height,
                        refresh_hz: *refresh_hz,
                        make_primary: *make_primary,
                        mode,
                    },
                )?;
                let handle = entry
                    .display_slots
                    .ensure_unique_display_id(&handle, &displays_snapshot);
                state.slot_registry.record_attached(session_id, &handle);
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::RestoreDisplays => {
                require_full_control(
                    entry.record.granted_mode,
                    "Restore the remote display topology",
                )?;
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let owned_handles = state
                        .slot_registry
                        .claim_owned_handles_for_teardown(session_id, &mut entry.display_slots);
                    let retained_handles = if state
                        .slot_registry
                        .has_other_session_virtual_displays(session_id)
                    {
                        Vec::new()
                    } else {
                        std::mem::take(&mut state.retained_virtual_displays)
                    };
                    let mut detached_handles = Vec::new();
                    let mut first_error: Option<AppError> = None;
                    let owned = owned_handles.into_iter().map(|handle| (handle, false));
                    let retained = retained_handles.into_iter().map(|handle| (handle, true));
                    for (mut handle, is_retained) in owned.chain(retained) {
                        if is_retained {
                            if handle.token.trim().is_empty() {
                                first_error.get_or_insert_with(|| {
                                    AppError::InvalidState(
                                        "Cannot confirm the identity of the staged virtual display"
                                            .to_owned(),
                                    )
                                });
                                state.retained_virtual_displays.push(handle);
                                continue;
                            }
                            if let Some(dev) = handle.device_name()
                                && let Some(live) = displays_snapshot
                                    .iter()
                                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                            {
                                handle.display_id = live.id;
                            }
                        }
                        match port.restore_physical_topology(&handle) {
                            // Subscriptions and cached topology are removed only after a real
                            // successful detach or when the device is confirmed offline (NotFound);
                            // when identity cannot be confirmed (InvalidState) or on other errors,
                            // the original state must be kept with explicit feedback.
                            Ok(()) | Err(AppError::NotFound(_)) => {
                                if !is_retained {
                                    entry.unsubscribe_if_absent(
                                        handle.display_id,
                                        &displays_snapshot,
                                    );
                                }
                                if handle.device_name().is_some() {
                                    detached_handles.push(handle);
                                }
                            }
                            Err(err) => {
                                first_error.get_or_insert(err);
                                if is_retained {
                                    state.retained_virtual_displays.push(handle);
                                } else {
                                    state.slot_registry.record_attached(session_id, &handle);
                                    entry
                                        .display_slots
                                        .restore_handle_after_failed_teardown(handle);
                                }
                            }
                        }
                    }
                    let detached_ids = resolve_detached_display_ids_in_topology(
                        &displays_snapshot,
                        &detached_handles,
                    );
                    purge_detached_virtual_displays(
                        &mut state.config.displays,
                        &state.last_physical_displays,
                        &detached_ids,
                    );
                    if !detached_ids.is_empty() {
                        state.topology_generation = state.topology_generation.saturating_add(1);
                    }
                    reconcile_restored_displays(
                        entry,
                        &detached_ids,
                        &host_caps,
                        &state.config.displays,
                    )?;
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                }
                Ok(())
            }
            ControlMessage::SetForceRelay { enabled } => {
                entry.record.force_relay = *enabled;
                Ok(())
            }
            ControlMessage::SelectAudioOutputDevice { device_id } => {
                require_full_control(
                    entry.record.granted_mode,
                    "Switch the host audio output capture device",
                )?;
                entry.record.selected_audio_output_device = device_id.clone();
                Ok(())
            }
            ControlMessage::SelectAudioInputDevice { device_id } => {
                require_full_control(
                    entry.record.granted_mode,
                    "Switch the host microphone injection device",
                )?;
                entry.record.selected_audio_input_device = device_id.clone();
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. }
            | ControlMessage::SetPrivacyMode { .. }
            | ControlMessage::TrackedSetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "Toggle the privacy black screen")
            }
            ControlMessage::LockRemoteInput { .. }
            | ControlMessage::TrackedLockRemoteInput { .. } => require_full_control(
                entry.record.granted_mode,
                "Lock the remote keyboard & mouse",
            ),
            ControlMessage::SystemControlAckTracked { .. } => Ok(()),
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(
                    entry.record.granted_mode,
                    "Toggle the host physical speaker mute",
                )
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "Toggle microphone passthrough")
            }
            ControlMessage::SetVoiceIntercom { .. } => {
                require_full_control(entry.record.granted_mode, "Toggle voice chat")
            }
            ControlMessage::SetDisplayMode { .. } => require_full_control(
                entry.record.granted_mode,
                "Adjust the host display resolution",
            ),
            ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
                require_full_control(entry.record.granted_mode, "Adjust the host display scaling")
            }
            ControlMessage::LaunchRemoteApp { .. } => {
                require_full_control(entry.record.granted_mode, "Launch a host quick launch app")
            }
            ControlMessage::PowerAction(_) => require_full_control(
                entry.record.granted_mode,
                "Run a remote power or secure key combination action",
            ),
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "Write the host clipboard")
            }
            ControlMessage::RequestInputElevation => require_full_control(
                entry.record.granted_mode,
                "Request enabling the host elevated system service",
            ),
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                entry.peer_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits: *feature_bits,
                    hw_encode: *hw_encode,
                    capture_backend: capture_backend.clone(),
                });
                Ok(())
            }
            ControlMessage::RemoteFilesOffered { .. } => require_full_control(
                entry.record.granted_mode,
                "Deliver a remote file offer to the host",
            ),
            ControlMessage::MobileViewportFitRequest { .. } => require_full_control(
                entry.record.granted_mode,
                "Adjust the host active window viewport adaptation",
            ),
            ControlMessage::DiagProbeRequest { .. }
            | ControlMessage::DiagProbeResponse { .. }
            | ControlMessage::MobileViewportFitAck { .. }
            | ControlMessage::ListAppsCatalogV2
            | ControlMessage::AppsCatalogV2 { .. }
            | ControlMessage::WebRtcSignal { .. } => Ok(()),
            _ => Ok(()),
        }
    }
}

impl ActiveHostSession {
    /// The driver may detach this session's temporary display before the topology refreshes. The
    /// old ID may be unsubscribed directly only if no online display uses it.
    pub(super) fn unsubscribe_if_absent(
        &mut self,
        display_id: u16,
        displays: &[DisplayDescriptor],
    ) {
        if !displays.iter().any(|display| display.id == display_id) {
            self.display_slots.unsubscribe_display(display_id);
        }
    }
}

/// Batch restore and reconnect rollback share the same wrap-up logic; on partial detach success the
/// old connection must also switch back to an online display and resync main stream parameters.
pub(super) fn reconcile_restored_displays(
    entry: &mut ActiveHostSession,
    detached_ids: &[u16],
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    for &display_id in detached_ids {
        entry.display_slots.unsubscribe_display(display_id);
    }
    let active = entry.record.active_display_id;
    if detached_ids.contains(&active) || !displays.iter().any(|display| display.id == active) {
        select_fallback_display(entry, displays)?;
    }
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    recompute_session_negotiation(entry, None, host_caps, displays, None);
    Ok(())
}

/// On reconnect an exclusive super display may be the only subscription; the fallback only adds
/// missing main stream subscriptions for online targets, keeping existing split-window quality
/// settings.
fn select_fallback_display(
    entry: &mut ActiveHostSession,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    let target = entry
        .display_slots
        .active_handles()
        .iter()
        .rev()
        .find_map(|handle| {
            let name = handle.device_name()?;
            displays
                .iter()
                .find(|display| display.is_virtual && display.name.eq_ignore_ascii_case(name))
        })
        .or_else(|| displays.iter().find(|d| d.is_primary && !d.is_virtual))
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first());
    if let Some(display) = target
        && !entry
            .display_slots
            .subscribed_displays()
            .contains_key(&display.id)
    {
        entry
            .display_slots
            .subscribe_display(display.id, entry.record.current_profile.clone())?;
    }
    entry.record.active_display_id = target.map_or(0, |display| display.id);
    Ok(())
}

/// Computes session negotiation purely from the given profile, so candidate transaction snapshots
/// and the final write-back share one set of clamping and fallback rules.
/// Explicit virtual display geometry not yet reported by the topology also goes through the same
/// proportional size function, so this transient path cannot reintroduce independent width/height
/// clamping.
fn negotiate_session_stream(
    entry: &ActiveHostSession,
    profile: &StreamProfile,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) -> StreamNegotiation {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            (negotiated.width, negotiated.height) = fit_dimensions_within_caps(
                w,
                h,
                entry
                    .record
                    .peer_capabilities
                    .max_width
                    .min(host_caps.max_width),
                entry
                    .record
                    .peer_capabilities
                    .max_height
                    .min(host_caps.max_height),
            );
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, profile);
    }
    if let Some(constraint) = &entry.effective_fallback {
        negotiated.selected_codec = constraint.codec;
        negotiated.chroma = constraint.chroma;
        negotiated.color_depth = constraint.color_depth;
        for reason in &constraint.reasons {
            if !negotiated.adjustment_reasons.contains(reason) {
                negotiated.adjustment_reasons.push(reason.clone());
            }
        }
    }
    negotiated
}

/// Recomputes and writes back the session's authoritative `StreamNegotiation`: guarantees that
/// after switching displays or attaching a virtual display, `negotiated.display_id`
/// always matches `active_display_id` strictly (never flashing back to `0` before the topology
/// refreshes), and forces H.264 8-bit in software mode.
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let negotiated = negotiate_session_stream(
        entry,
        &entry.record.current_profile,
        previous_profile,
        host_caps,
        displays_snapshot,
        explicit_geometry,
    );
    entry.record.negotiated = negotiated;
}

/// Decides whether a reliable input event represents real foreground interaction: only
/// press/text/wheel can move clipboard ownership,
/// while release events (including `ReleaseAllModifiers`) must leave existing ownership untouched.
fn claims_clipboard_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { .. } | ReliableInputEvent::MouseWheel { .. } => true,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

/// Enforces that the current session has `FullControl` permission, refusing any `ViewOnly` change
/// to host state.
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "View-only sessions cannot {action}"
        )));
    }
    Ok(())
}
