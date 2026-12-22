//! Session-level display topology sync state machine:
//! tracks a single session's sent topology generation, input injector sync generation and drift
//! probe throttling,
//! ensuring that with concurrent sessions a topology change triggered by any session is fully
//! delivered to the others, failed sends retry automatically per tick,
//! and stale snapshots are refused when a display closes or the generation advances during async
//! enumeration.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::SessionId;
use nndesk_protocol::DisplayDescriptor;

use crate::{AppError, host::HostSessionOrchestrator, ports::media::DisplayInfo};

/// Display topology delivery and drift probe state of a single session.
#[derive(Clone, Debug)]
pub struct SessionTopologySyncState {
    last_delivered_gen: u64,
    last_injector_gen: u64,
    last_probe_at: Option<Instant>,
    pending_resync: bool,
}

impl SessionTopologySyncState {
    /// An operation is confirmed only when both the display switch enqueue and the local send
    /// succeed; expiry at any waiting point lets the new generation take over.
    pub async fn publish_control(
        current: impl Fn() -> bool,
        switch: impl FnOnce() -> Result<(), AppError>,
        broadcast: impl Future<Output = Result<(), AppError>>,
    ) -> Result<(), AppError> {
        let ensure_current = || {
            current()
                .then_some(())
                .ok_or_else(|| AppError::Cancelled("The display state changed".into()))
        };
        ensure_current()?;
        switch()?;
        ensure_current()?;
        broadcast.await?;
        ensure_current()
    }

    /// Driver-provided device names are checked first. A nameless handle may only claim the single
    /// newly added virtual display; neither size nor temporary ID can rule out slot cross-talk.
    pub fn attachment_target<'a>(
        displays: &'a [DisplayInfo],
        previous: &std::collections::HashSet<String>,
        expected: Option<&str>,
    ) -> Option<&'a DisplayInfo> {
        let mut candidates = displays.iter().filter(|display| {
            display.is_virtual
                && !display.name.trim().is_empty()
                && match expected {
                    Some(name) => name.eq_ignore_ascii_case(&display.name),
                    None => !previous
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&display.name)),
                }
        });
        let target = candidates.next()?;
        candidates.next().is_none().then_some(target)
    }

    /// Runtime probes keep empty results so the caller retries, avoiding committing the handshake's
    /// default display as a real device.
    pub fn probe_descriptors(displays: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
        displays.iter().map(DisplayInfo::to_descriptor).collect()
    }

    /// The handshake carries no sent generation, so the first tick resends starting from the
    /// reserved value zero, covering changes made before the task was created.
    pub fn for_startup() -> Self {
        Self::new(0)
    }

    /// Session setup reuses the handshake snapshot and does not inherit other sessions' unfinished
    /// probe requests.
    pub fn new(initial_generation: u64) -> Self {
        Self {
            last_delivered_gen: initial_generation,
            last_injector_gen: initial_generation,
            last_probe_at: None,
            pending_resync: false,
        }
    }

    /// The injector reports a request only once; it is recorded before throttling, so a cooldown,
    /// empty enumeration or generation conflict cannot swallow the only recovery chance.
    pub fn should_probe_drift(
        &mut self,
        now: Instant,
        cooldown: Duration,
        resync_requested: bool,
        captured_drifted: bool,
    ) -> bool {
        self.pending_resync |= resync_requested;
        if !self.pending_resync && !captured_drifted {
            return false;
        }
        self.last_probe_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
    }

    /// Records when this async enumeration probe was started.
    pub fn mark_probed(&mut self, now: Instant) {
        self.last_probe_at = Some(now);
    }

    /// The same display is still checked by the media layer's pixel alignment rules. When an input
    /// request finds the original display gone or renumbered, old frame sizes cannot veto the new
    /// topology.
    pub fn accepts_drift_probe(
        &self,
        previous: &DisplayDescriptor,
        refreshed: &[DisplayDescriptor],
        matches_capture: impl FnOnce(&DisplayDescriptor) -> bool,
    ) -> bool {
        let current = refreshed.iter().find(|display| display.id == previous.id);
        if self.pending_resync
            && !refreshed.is_empty()
            && current.is_none_or(|display| !display.name.eq_ignore_ascii_case(&previous.name))
        {
            return true;
        }
        current.is_some_and(matches_capture)
    }

    /// Periodic and direct enumeration share the same commit validation, and a snapshot that cannot
    /// be located must not consume the single input request.
    pub fn commit_probe(
        &mut self,
        orchestrator: &HostSessionOrchestrator,
        session_id: SessionId,
        base_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        let generation =
            orchestrator.try_commit_drifted_displays(session_id, base_generation, displays)?;
        self.pending_resync = false;
        Some(generation)
    }

    /// Checks whether the session has a newer topology generation not yet delivered to the peer:
    /// - returns `None` if the session is invalid or the latest generation has been delivered;
    /// - otherwise returns `Some((cur_gen, need_injector_sync, displays))`, where
    ///   `need_injector_sync` means the injector still needs a refresh.
    pub fn pending_delivery(
        &self,
        orchestrator: &HostSessionOrchestrator,
        session_id: SessionId,
    ) -> Option<(u64, bool, Vec<DisplayDescriptor>)> {
        if !orchestrator.is_session_active(session_id) {
            return None;
        }
        let (cur_gen, displays) = orchestrator.displays_with_generation();
        if cur_gen <= self.last_delivered_gen {
            return None;
        }
        let need_injector_sync = cur_gen > self.last_injector_gen;
        Some((cur_gen, need_injector_sync, displays))
    }

    /// Marks this session's input injector as synced to the given topology generation.
    pub fn mark_injector_synced(&mut self, generation: u64) {
        if generation > self.last_injector_gen {
            self.last_injector_gen = generation;
        }
    }

    /// A successful send only stops local retries; it does not mean the peer applied the new
    /// topology or that old input has drained.
    pub fn mark_delivered(&mut self, generation: u64) {
        if generation > self.last_delivered_gen {
            self.last_delivered_gen = generation;
        }
    }

    /// Returns the topology generation already delivered to the peer (for external test
    /// assertions).
    pub fn last_delivered_generation(&self) -> u64 {
        self.last_delivered_gen
    }
}
