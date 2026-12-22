//! Host/viewer cursor coordinator: unifies epoch negotiation, frame gating, legacy peer fallback
//! and single-cursor rendering state.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nndesk_domain::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorMode,
    CursorPresentation, CursorRenderDecision, HostCursorResolution, ViewerCursorDecisionInput,
    resolve_host_cursor_capture, resolve_viewer_cursor_decision,
};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
};

use crate::ports::media::CursorObservation;

/// A cursor update that is prepared but not yet confirmed as queued; it only carries the message
/// and commit receipt and does not move the coordinator's cursor.
#[derive(Clone, Debug)]
pub struct PreparedCursorUpdate {
    modern: Option<CursorStateUpdate>,
    legacy: Option<CursorShapeUpdate>,
    epoch: u64,
    delivery_generation: u64,
    peer_supports_cursor_presentation: bool,
    next_sequence: Option<u64>,
    shape_id: u64,
    visible: bool,
    position: (u16, u16),
    observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    receipt_id: u64,
}

impl PreparedCursorUpdate {
    /// Returns the modern message being prepared, for inspection before publishing without
    /// advancing send state.
    pub fn modern(&self) -> Option<&CursorStateUpdate> {
        self.modern.as_ref()
    }

    /// Returns the legacy message being prepared, for inspection before publishing without
    /// advancing send state.
    pub fn legacy(&self) -> Option<&CursorShapeUpdate> {
        self.legacy.as_ref()
    }

    /// Takes the message to queue; the receipt metadata stays, and `commit_state_update` must still
    /// be called after a successful send.
    pub fn take_messages(&mut self) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        (self.modern.take(), self.legacy.take())
    }
}

/// Cursor negotiation and send dedup state for a single host stream.
#[derive(Debug)]
pub struct HostCursorCoordinator {
    stream: CursorStreamScope,
    epoch: u64,
    state_sequence: u64,
    delivery_generation: u64,
    requested_mode: CursorMode,
    backend_caps: CursorBackendCapabilities,
    privacy_active: bool,
    view_only: bool,
    peer_supports_cursor_presentation: bool,
    effective_capture_mode: CursorCaptureMode,
    effective_presentation: CursorPresentation,
    fallback_reason: Option<CursorFallbackReason>,
    last_sent_shape_id: Option<u64>,
    last_sent_visible: Option<bool>,
    last_sent_position: Option<(u16, u16)>,
    last_observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    next_receipt_id: AtomicU64,
    latest_committed_receipt_id: u64,
}

impl Clone for HostCursorCoordinator {
    /// Cloning copies the negotiation and send state but keeps an independent receipt counter, so
    /// two coordinators never consume each other's IDs.
    fn clone(&self) -> Self {
        Self {
            stream: self.stream.clone(),
            epoch: self.epoch,
            state_sequence: self.state_sequence,
            delivery_generation: self.delivery_generation,
            requested_mode: self.requested_mode,
            backend_caps: self.backend_caps,
            privacy_active: self.privacy_active,
            view_only: self.view_only,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            effective_capture_mode: self.effective_capture_mode,
            effective_presentation: self.effective_presentation,
            fallback_reason: self.fallback_reason,
            last_sent_shape_id: self.last_sent_shape_id,
            last_sent_visible: self.last_sent_visible,
            last_sent_position: self.last_sent_position,
            last_observed_shape: self.last_observed_shape.clone(),
            next_receipt_id: AtomicU64::new(self.next_receipt_id.load(Ordering::Relaxed)),
            latest_committed_receipt_id: self.latest_committed_receipt_id,
        }
    }
}

impl HostCursorCoordinator {
    /// Creates a coordinator for one media stream; the initial presentation is derived by a pure
    /// function of backend capabilities.
    pub fn new(
        stream: CursorStreamScope,
        requested_mode: CursorMode,
        backend_caps: CursorBackendCapabilities,
        view_only: bool,
    ) -> Self {
        let initial = resolve_host_cursor_capture(requested_mode, view_only, backend_caps, false);
        Self {
            stream,
            epoch: 0,
            state_sequence: 0,
            delivery_generation: 0,
            requested_mode,
            backend_caps,
            privacy_active: false,
            view_only,
            peer_supports_cursor_presentation: false,
            effective_capture_mode: initial.capture_mode,
            effective_presentation: initial.presentation,
            fallback_reason: initial.fallback_reason,
            last_sent_shape_id: None,
            last_sent_visible: None,
            last_sent_position: None,
            last_observed_shape: None,
            next_receipt_id: AtomicU64::new(1),
            latest_committed_receipt_id: 0,
        }
    }

    /// Clears the "sent" markers without rolling back sequence numbers, so the first frame after a
    /// capability or mode change resyncs fully.
    fn reset_delivery_history(&mut self) {
        self.delivery_generation = self.delivery_generation.wrapping_add(1);
        self.last_sent_shape_id = None;
        self.last_sent_visible = None;
        self.last_sent_position = None;
    }

    /// Sets the peer's modern cursor protocol capability; switching keeps the monotonic sequence
    /// but forces a snapshot on the next frame.
    pub fn set_peer_supports_cursor_presentation(&mut self, supported: bool) {
        if self.peer_supports_cursor_presentation != supported {
            self.peer_supports_cursor_presentation = supported;
            self.reset_delivery_history();
        }
    }

    /// Hot-updates the view permission and forces a cursor state resync before the next commit.
    pub fn set_view_only(&mut self, view_only: bool) {
        if self.view_only != view_only {
            self.view_only = view_only;
            self.reset_delivery_history();
        }
    }

    /// Plans the capture mode from current backend capabilities without changing committed state.
    pub fn plan_capture_mode(
        &self,
        requested: CursorMode,
        privacy_active: bool,
    ) -> HostCursorResolution {
        resolve_host_cursor_capture(requested, self.view_only, self.backend_caps, privacy_active)
    }
}

/// Keeps only the capabilities matching the actual capture mode, so the committed result describes
/// the real backend rather than the planned one.
fn capabilities_for_actual(mode: CursorCaptureMode) -> CursorBackendCapabilities {
    CursorBackendCapabilities {
        supports_embedded: mode == CursorCaptureMode::Embedded,
        supports_separate_shape: mode == CursorCaptureMode::Separate,
        supports_excluded: mode == CursorCaptureMode::Excluded,
    }
}

impl HostCursorCoordinator {
    /// Commits the capturer's real mode and advances the epoch; only modern peers get a
    /// presentation migration message.
    pub fn commit_capture_mode(
        &mut self,
        requested: CursorMode,
        actual_capture_mode: CursorCaptureMode,
        effective_from_frame_seq: u64,
        privacy_active: bool,
    ) -> Option<CursorPresentationUpdate> {
        let resolution = resolve_host_cursor_capture(
            requested,
            self.view_only,
            capabilities_for_actual(actual_capture_mode),
            privacy_active,
        );
        let transition_changed = self.requested_mode != requested
            || self.privacy_active != privacy_active
            || self.effective_capture_mode != actual_capture_mode
            || self.effective_presentation != resolution.presentation
            || self.fallback_reason != resolution.fallback_reason;
        if transition_changed {
            self.reset_delivery_history();
        }
        self.requested_mode = requested;
        self.privacy_active = privacy_active;
        self.effective_capture_mode = actual_capture_mode;
        self.effective_presentation = resolution.presentation;
        self.fallback_reason = resolution.fallback_reason;
        self.epoch = self.epoch.wrapping_add(1);

        self.peer_supports_cursor_presentation
            .then(|| CursorPresentationUpdate {
                stream: self.stream.clone(),
                epoch: self.epoch,
                requested_mode: requested,
                capture_mode: actual_capture_mode,
                effective_mode: resolution.presentation,
                effective_from_frame_seq,
                fallback_reason: resolution.fallback_reason,
            })
    }

    /// Encodes a legacy visibility update as an empty hide message, or the cached bitmap as a full
    /// shape.
    fn legacy_shape(
        shape_id: u64,
        visible: bool,
        shape: Option<&CursorBitmap>,
    ) -> Option<CursorShapeUpdate> {
        if !visible {
            return Some(CursorShapeUpdate {
                shape_id,
                visible: false,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_pixels: Vec::new(),
            });
        }
        shape.map(|shape| CursorShapeUpdate {
            shape_id,
            visible: true,
            width: shape.width,
            height: shape.height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            rgba_pixels: shape.rgba_pixels.clone(),
        })
    }

    /// Non-destructively prepares a state update; only Separate capture has reliable cursor
    /// metadata to publish.
    ///
    /// Repeated calls return the same sequence; nothing in `last_sent_*` or the state sequence
    /// advances until queueing is confirmed.
    pub fn prepare_state_update(
        &self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> Option<PreparedCursorUpdate> {
        if self.effective_capture_mode != CursorCaptureMode::Separate {
            return None;
        }
        let position = (obs.x_norm, obs.y_norm);
        let position_changed = self.last_sent_position != Some(position);
        let visibility_changed = self.last_sent_visible != Some(obs.visible);
        let shape_id_changed = self.last_sent_shape_id != Some(obs.shape_id);
        let observed_shape = obs
            .shape
            .as_ref()
            .map(|shape| (obs.shape_id, Arc::clone(shape)));
        let receipt = |modern, legacy, next_sequence| PreparedCursorUpdate {
            modern,
            legacy,
            epoch: self.epoch,
            delivery_generation: self.delivery_generation,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            next_sequence,
            shape_id: obs.shape_id,
            visible: obs.visible,
            position,
            observed_shape: observed_shape.clone(),
            receipt_id: self.next_receipt_id.fetch_add(1, Ordering::Relaxed),
        };

        if self.peer_supports_cursor_presentation {
            if !force_snapshot && !position_changed && !visibility_changed && !shape_id_changed {
                return None;
            }
            let sequence = self.state_sequence.wrapping_add(1);
            return Some(receipt(
                Some(CursorStateUpdate {
                    stream: self.stream.clone(),
                    epoch: self.epoch,
                    sequence,
                    visible: obs.visible,
                    x_norm: obs.x_norm,
                    y_norm: obs.y_norm,
                    shape_id: obs.shape_id,
                    shape: obs.shape.as_ref().map(|shape| (**shape).clone()),
                }),
                None,
                Some(sequence),
            ));
        }

        let shape_changed = obs.shape.is_some() && shape_id_changed;
        if !force_snapshot && !shape_changed && !visibility_changed {
            return None;
        }
        let shape = match (&obs.shape, &self.last_observed_shape) {
            (Some(shape), _) => Some(shape.as_ref()),
            (None, Some((shape_id, shape))) if *shape_id == obs.shape_id => Some(shape.as_ref()),
            _ => None,
        };
        let legacy = Self::legacy_shape(obs.shape_id, obs.visible, shape)?;
        Some(receipt(None, Some(legacy), None))
    }

    /// Commits monotonically by receipt ID after the outbound queue succeeds; stale
    /// epochs/capabilities/generations and out-of-order old receipts are rejected.
    pub fn commit_state_update(&mut self, receipt: &PreparedCursorUpdate) -> bool {
        if receipt.epoch != self.epoch
            || receipt.delivery_generation != self.delivery_generation
            || receipt.peer_supports_cursor_presentation != self.peer_supports_cursor_presentation
        {
            return false;
        }
        match receipt.receipt_id.cmp(&self.latest_committed_receipt_id) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Greater => {}
        }
        self.latest_committed_receipt_id = receipt.receipt_id;
        if let Some(sequence) = receipt.next_sequence {
            self.state_sequence = sequence;
        }
        self.last_sent_shape_id = Some(receipt.shape_id);
        self.last_sent_visible = Some(receipt.visible);
        self.last_sent_position = Some(receipt.position);
        if let Some((shape_id, shape)) = &receipt.observed_shape {
            self.last_observed_shape = Some((*shape_id, Arc::clone(shape)));
        }
        true
    }

    /// Compatibility for older callers: performs "prepare + commit" immediately; new publishers
    /// should commit the receipt only after queueing succeeds.
    pub fn build_state_update(
        &mut self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        let Some(mut prepared) = self.prepare_state_update(obs, force_snapshot) else {
            return (None, None);
        };
        let messages = prepared.take_messages();
        self.commit_state_update(&prepared);
        messages
    }
}

/// Viewer local window and native-hide capability context; remote state is filled in per display by
/// the coordinator.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerDecisionContext {
    pub is_streaming: bool,
    pub window_active: bool,
    pub pointer_in_video: bool,
    pub pointer_over_local_ui: bool,
    pub view_only: bool,
    pub requested_mode: CursorMode,
    pub native_hide_supported: bool,
    pub native_hide_failed: bool,
    pub pointer_lock_active: bool,
}

/// Cursor state for a future epoch not yet at its frame boundary; its sequence numbers are
/// independent of the current confirmed state.
#[derive(Clone, Debug)]
struct PendingEpochCursorState {
    sequence: u64,
    visible: bool,
    position_norm: (u16, u16),
    shape_id: u64,
}

/// Confirmed presentation, confirmed cursor state and a bounded future-state cache for a single
/// display or app stream.
#[derive(Clone, Debug)]
struct ViewerDisplayState {
    scope: CursorStreamScope,
    binding_generation: u64,
    confirmed_epoch: u64,
    confirmed_presentation_epoch: Option<u64>,
    confirmed_capture_mode: CursorCaptureMode,
    confirmed_presentation: CursorPresentation,
    has_legacy_cursor_evidence: bool,
    fallback_reason: Option<CursorFallbackReason>,
    pending_transitions: VecDeque<CursorPresentationUpdate>,
    last_presented_frame_seq: Option<u64>,
    confirmed_state_epoch: Option<u64>,
    confirmed_state_seq: u64,
    confirmed_visible: Option<bool>,
    confirmed_position_norm: Option<(u16, u16)>,
    confirmed_shape_id: Option<u64>,
    pending_epoch_states: BTreeMap<u64, PendingEpochCursorState>,
    shape_cache: BTreeMap<u64, Arc<CursorBitmap>>,
}

/// Returns the viewer slot and binding generation for the stream scope; standalone apps use their
/// unique `stream_slot`.
fn scope_identity(scope: &CursorStreamScope) -> (u16, u64) {
    match scope {
        CursorStreamScope::Display {
            display_id,
            binding_generation,
        } => (*display_id, *binding_generation),
        CursorStreamScope::AppWindow {
            stream_slot,
            generation,
            ..
        } => (*stream_slot, *generation),
    }
}

impl ViewerDisplayState {
    /// Creates a blank stream state; no old epoch, sequence or shape may carry over across
    /// bindings.
    fn new(scope: CursorStreamScope) -> Self {
        let (_, binding_generation) = scope_identity(&scope);
        Self {
            scope,
            binding_generation,
            confirmed_epoch: 0,
            confirmed_presentation_epoch: None,
            confirmed_capture_mode: CursorCaptureMode::Excluded,
            confirmed_presentation: CursorPresentation::NativeLocal,
            has_legacy_cursor_evidence: false,
            fallback_reason: None,
            pending_transitions: VecDeque::new(),
            last_presented_frame_seq: None,
            confirmed_state_epoch: None,
            confirmed_state_seq: 0,
            confirmed_visible: None,
            confirmed_position_norm: None,
            confirmed_shape_id: None,
            pending_epoch_states: BTreeMap::new(),
            shape_cache: BTreeMap::new(),
        }
    }
}

impl ViewerDisplayState {
    /// A same-generation capability refresh only invalidates old Ownership, shapes and pending
    /// promotion evidence, keeping the frame watermark and old epoch fence.
    ///
    /// Keeping `confirmed_epoch` still rejects late old epochs from before the capability refresh;
    /// keeping the frame watermark lets
    /// a presentation that arrives after its frame was already presented be promoted immediately
    /// within the same generation, without waiting for a repeat frame.
    fn invalidate_for_capability_refresh(&mut self) {
        self.confirmed_presentation_epoch = None;
        self.confirmed_capture_mode = CursorCaptureMode::Excluded;
        self.confirmed_presentation = CursorPresentation::NativeLocal;
        self.has_legacy_cursor_evidence = false;
        self.fallback_reason = None;
        self.pending_transitions.clear();
        self.confirmed_state_epoch = None;
        self.confirmed_state_seq = 0;
        self.confirmed_visible = None;
        self.confirmed_position_norm = None;
        self.confirmed_shape_id = None;
        self.pending_epoch_states.clear();
        self.shape_cache.clear();
    }
}

/// Viewer cursor state coordinator across connections and displays.
#[derive(Clone, Debug, Default)]
pub struct ViewerCursorCoordinator {
    connection_generation: u64,
    peer_supports_cursor_presentation: bool,
    legacy_backend_label: Option<String>,
    displays: BTreeMap<u16, ViewerDisplayState>,
}

/// The exact migration returned when a presentation is really promoted to confirmed state; not the
/// same as the message acceptance result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommittedCursorPresentation {
    pub display_id: u16,
    /// Connection and stream binding generations bound atomically to this promotion, so callbacks
    /// outside the lock can reject a late reconcile.
    pub connection_generation: u64,
    pub stream_binding_generation: u64,
    pub epoch: u64,
    pub requested_mode: CursorMode,
    pub capture_mode: CursorCaptureMode,
    pub presentation: CursorPresentation,
}

/// Presentation identity read atomically from the same confirmed display state, so callbacks
/// outside the lock never mix in a stale cached binding generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfirmedCursorPresentationIdentity {
    pub connection_generation: u64,
    pub display_id: u16,
    pub stream_binding_generation: u64,
    pub epoch: u64,
}

/// Viewer shape cache cap; when exceeded, non-current shapes are evicted first so long sessions
/// cannot grow memory without bound.
const MAX_CACHED_CURSOR_SHAPES: usize = 64;
/// Cap on future epochs kept per stream, so an abnormal peer cannot force unbounded caching.
const MAX_PENDING_CURSOR_EPOCHS: usize = 16;

/// Puts a bitmap into the bounded cache, protecting the latest shapes of the confirmed and each
/// future epoch so promotion never lacks a texture.
fn cache_shape(state: &mut ViewerDisplayState, shape_id: u64, shape: CursorBitmap) {
    if !state.shape_cache.contains_key(&shape_id)
        && state.shape_cache.len() >= MAX_CACHED_CURSOR_SHAPES
    {
        let evict = state
            .shape_cache
            .keys()
            .find(|&&candidate| {
                Some(candidate) != state.confirmed_shape_id
                    && !state
                        .pending_epoch_states
                        .values()
                        .any(|pending| pending.shape_id == candidate)
            })
            .copied();
        if let Some(evict) = evict {
            state.shape_cache.remove(&evict);
        }
    }
    state.shape_cache.insert(shape_id, Arc::new(shape));
}

/// Atomically commits the presentation and the same-epoch cursor state; with no matching future
/// state the old epoch is cleared and never reused on the new picture.
fn commit_presentation(state: &mut ViewerDisplayState, update: &CursorPresentationUpdate) {
    let previous_epoch = state.confirmed_epoch;
    let new_epoch = update.epoch;
    state.confirmed_epoch = new_epoch;
    state.confirmed_presentation_epoch = Some(new_epoch);
    state.confirmed_capture_mode = update.capture_mode;
    state.confirmed_presentation = update.effective_mode;
    state.fallback_reason = update.fallback_reason;

    // A repeated presentation notice for the same epoch only updates presentation metadata and must
    // not clear already confirmed cursor state.
    if new_epoch == previous_epoch {
        state
            .pending_epoch_states
            .retain(|epoch, _| *epoch > new_epoch);
        return;
    }

    if let Some(pending) = state.pending_epoch_states.remove(&new_epoch) {
        state.confirmed_state_epoch = Some(new_epoch);
        state.confirmed_state_seq = pending.sequence;
        state.confirmed_visible = Some(pending.visible);
        state.confirmed_position_norm = Some(pending.position_norm);
        state.confirmed_shape_id = Some(pending.shape_id);
    } else {
        state.confirmed_state_epoch = None;
        state.confirmed_state_seq = 0;
        state.confirmed_visible = None;
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = None;
    }
    state
        .pending_epoch_states
        .retain(|epoch, _| *epoch > new_epoch);
}

/// Merges the frame number seen by the caller with the coordinator's internal watermark, persisting
/// the newer Some value under the same display lock.
fn merge_presented_frame(state: &mut ViewerDisplayState, presented: Option<u64>) -> u64 {
    if let Some(sequence) = presented {
        state.last_presented_frame_seq = Some(
            state
                .last_presented_frame_seq
                .map_or(sequence, |current| current.max(sequence)),
        );
    }
    state.last_presented_frame_seq.unwrap_or(0)
}

/// Commits the highest due epoch migration under the current authoritative frame watermark and
/// returns exactly what was committed.
fn promote_eligible_transitions(
    state: &mut ViewerDisplayState,
    presented_frame_seq: u64,
    connection_generation: u64,
) -> Option<CommittedCursorPresentation> {
    state
        .pending_transitions
        .retain(|pending| pending.epoch >= state.confirmed_epoch);
    let next = state
        .pending_transitions
        .iter()
        .filter(|pending| pending.effective_from_frame_seq <= presented_frame_seq)
        .max_by_key(|pending| pending.epoch)
        .cloned();
    let update = next?;
    let transition = CommittedCursorPresentation {
        display_id: scope_identity(&update.stream).0,
        connection_generation,
        stream_binding_generation: state.binding_generation,
        epoch: update.epoch,
        requested_mode: update.requested_mode,
        capture_mode: update.capture_mode,
        presentation: update.effective_mode,
    };
    let epoch = update.epoch;
    commit_presentation(state, &update);
    state
        .pending_transitions
        .retain(|pending| pending.epoch > epoch);
    Some(transition)
}

impl ViewerCursorCoordinator {
    /// Creates an empty viewer coordinator, equivalent to `Default`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current connection generation, so callers can check which connection an async
    /// callback belongs to.
    pub fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    /// On reconnect, atomically clears capabilities, backend labels, all stream state, future
    /// epochs and the shape cache, waiting for a brand-new handshake.
    pub fn reset_for_connection(&mut self, connection_generation: u64) {
        self.connection_generation = connection_generation;
        self.peer_supports_cursor_presentation = false;
        self.legacy_backend_label = None;
        self.displays.clear();
    }

    /// A same-generation capability refresh invalidates old Ownership/shape/pending evidence but
    /// keeps each display's presented-frame watermark.
    ///
    /// Only `reset_for_connection` clears the whole map; a capability message arriving after the
    /// first frame must not leave a due migration pending forever.
    pub fn set_peer_capabilities(
        &mut self,
        supports_cursor_presentation: bool,
        backend_label: Option<&str>,
    ) {
        let label = backend_label.map(str::to_owned);
        if self.peer_supports_cursor_presentation != supports_cursor_presentation
            || self.legacy_backend_label != label
        {
            self.peer_supports_cursor_presentation = supports_cursor_presentation;
            self.legacy_backend_label = label;
            for state in self.displays.values_mut() {
                state.invalidate_for_capability_refresh();
            }
        }
    }

    /// Infers a legacy peer's capture mode; unknown labels conservatively return `Excluded`.
    fn legacy_capture_mode(&self) -> CursorCaptureMode {
        self.legacy_backend_label
            .as_deref()
            .and_then(CursorBackendCapabilities::legacy_capture_mode_for_backend)
            .unwrap_or(CursorCaptureMode::Excluded)
    }

    /// Validates and prepares stream state; a lower generation, or a different scope at the same
    /// generation, is always rejected.
    fn prepare_display(&mut self, scope: &CursorStreamScope) -> Option<&mut ViewerDisplayState> {
        let (display_id, generation) = scope_identity(scope);
        let replace = match self.displays.get(&display_id) {
            None => true,
            Some(state) if generation < state.binding_generation => return None,
            Some(state) if generation > state.binding_generation => true,
            Some(state) if &state.scope != scope => return None,
            Some(_) => false,
        };
        if replace {
            // A rebind within the same connection must not lose the frame watermark the UI already
            // presented; only an explicit clear or reconnect resets it.
            let last_presented_frame_seq = self
                .displays
                .get(&display_id)
                .and_then(|state| state.last_presented_frame_seq);
            let mut new_state = ViewerDisplayState::new(scope.clone());
            new_state.last_presented_frame_seq = last_presented_frame_seq;
            self.displays.insert(display_id, new_state);
        }
        self.displays.get_mut(&display_id)
    }

    /// Accepts a presentation, returning the exact migration only when this call really commits it.
    ///
    /// Returns `(accepted, committed_transition)`; `(true, None)` when it is only queued for a
    /// future frame.
    /// When the caller passes `None` it relies entirely on the coordinator's frame watermark,
    /// removing a presented-frame lost wakeup across mutexes.
    pub fn on_presentation_changed_committed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> (bool, Option<CommittedCursorPresentation>) {
        let connection_generation = self.connection_generation;
        let Some(state) = self.prepare_display(&update.stream) else {
            return (false, None);
        };
        let effective_presented = merge_presented_frame(state, presented_frame_seq);
        if update.epoch < state.confirmed_epoch {
            return (false, None);
        }
        let epoch = update.epoch;
        state
            .pending_transitions
            .retain(|pending| pending.epoch != epoch);
        state.pending_transitions.push_back(update);
        let committed =
            promote_eligible_transitions(state, effective_presented, connection_generation);
        (true, committed)
    }

    /// Acceptance result wrapper for older callers; callers that need to tell queued from committed
    /// should use `.._committed`.
    pub fn on_presentation_changed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> bool {
        self.on_presentation_changed_committed(update, presented_frame_seq)
            .0
    }

    /// Compatibility for older callers: an explicit frame number is still merged with the internal
    /// maximum and takes the same race-free path.
    pub fn on_presentation_update(
        &mut self,
        update: CursorPresentationUpdate,
        current_presented_frame_seq: u64,
    ) -> bool {
        self.on_presentation_changed(update, Some(current_presented_frame_seq))
    }

    /// Advances the frame watermark monotonically, returning the exact migration only when this
    /// frame presentation really promoted a pending migration.
    pub fn on_frame_presented_committed(
        &mut self,
        display_id: u16,
        presented_frame_seq: u64,
    ) -> Option<CommittedCursorPresentation> {
        let connection_generation = self.connection_generation;
        let state = self.displays.entry(display_id).or_insert_with(|| {
            ViewerDisplayState::new(CursorStreamScope::Display {
                display_id,
                binding_generation: 0,
            })
        });
        let effective_presented = merge_presented_frame(state, Some(presented_frame_seq));
        promote_eligible_transitions(state, effective_presented, connection_generation)
    }

    /// Boolean wrapper for older callers; the frame number is persisted even when there is no
    /// migration to promote.
    pub fn on_frame_presented(&mut self, display_id: u16, presented_frame_seq: u64) -> bool {
        self.on_frame_presented_committed(display_id, presented_frame_seq)
            .is_some()
    }

    /// The current epoch updates confirmed state directly; future epochs only enter the bounded
    /// pending table and never overwrite the current picture.
    pub fn on_cursor_state(&mut self, update: CursorStateUpdate) -> bool {
        if update.validate().is_err() {
            return false;
        }
        let Some(state) = self.prepare_display(&update.stream) else {
            return false;
        };
        if update.epoch < state.confirmed_epoch {
            return false;
        }

        if update.epoch == state.confirmed_epoch {
            if state.confirmed_state_epoch == Some(update.epoch)
                && update.sequence <= state.confirmed_state_seq
            {
                return false;
            }
            state.confirmed_state_epoch = Some(update.epoch);
            state.confirmed_state_seq = update.sequence;
            state.confirmed_visible = Some(update.visible);
            state.confirmed_position_norm = Some((update.x_norm, update.y_norm));
            state.confirmed_shape_id = Some(update.shape_id);
            if let Some(shape) = update.shape {
                cache_shape(state, update.shape_id, shape);
            }
            return true;
        }

        if let Some(pending) = state.pending_epoch_states.get(&update.epoch)
            && update.sequence <= pending.sequence
        {
            return false;
        }
        if !state.pending_epoch_states.contains_key(&update.epoch)
            && state.pending_epoch_states.len() >= MAX_PENDING_CURSOR_EPOCHS
        {
            // Keeps the 16 future states closest to the current epoch and rejects further
            // overflowing epochs.
            let Some((&farthest_epoch, _)) = state.pending_epoch_states.iter().next_back() else {
                return false;
            };
            if update.epoch > farthest_epoch {
                return false;
            }
            state.pending_epoch_states.remove(&farthest_epoch);
        }
        state.pending_epoch_states.insert(
            update.epoch,
            PendingEpochCursorState {
                sequence: update.sequence,
                visible: update.visible,
                position_norm: (update.x_norm, update.y_norm),
                shape_id: update.shape_id,
            },
        );
        if let Some(shape) = update.shape {
            cache_shape(state, update.shape_id, shape);
        }
        true
    }

    /// Handles legacy shape messages; once the modern protocol is negotiated they are rejected,
    /// avoiding dual Ownership.
    pub fn on_legacy_cursor_shape(&mut self, display_id: u16, shape: CursorShapeUpdate) -> bool {
        if self.peer_supports_cursor_presentation || shape.validate().is_err() {
            return false;
        }
        let scope = CursorStreamScope::Display {
            display_id,
            binding_generation: 0,
        };
        let legacy_capture_mode = self.legacy_capture_mode();
        let Some(state) = self.prepare_display(&scope) else {
            return false;
        };
        state.has_legacy_cursor_evidence = true;
        state.confirmed_capture_mode = legacy_capture_mode;
        state.confirmed_presentation = match state.confirmed_capture_mode {
            CursorCaptureMode::Embedded => CursorPresentation::EmbeddedVideo,
            CursorCaptureMode::Separate => CursorPresentation::LocalOverlay,
            CursorCaptureMode::Excluded => CursorPresentation::NativeLocal,
        };
        let CursorShapeUpdate {
            shape_id,
            visible,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba_pixels,
        } = shape;
        state.confirmed_state_epoch = Some(state.confirmed_epoch);
        state.confirmed_state_seq = 0;
        state.confirmed_visible = Some(visible);
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = (width > 0 && height > 0).then_some(shape_id);
        state.pending_epoch_states.clear();
        if width > 0 && height > 0 {
            cache_shape(
                state,
                shape_id,
                CursorBitmap {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba_pixels,
                },
            );
        } else {
            state.confirmed_shape_id = None;
            state.shape_cache.remove(&shape_id);
        }
        true
    }

    /// Removes all migrations, positions, visibility and shape cache for the given display.
    pub fn clear_display(&mut self, display_id: u16) {
        self.displays.remove(&display_id);
    }

    /// Returns the confirmed capture mode; before any modern presentation commit or legacy evidence
    /// it always uses the negotiated legacy backend inference.
    pub fn effective_capture_mode(&self, display_id: u16) -> CursorCaptureMode {
        self.displays.get(&display_id).map_or_else(
            || self.legacy_capture_mode(),
            |state| {
                if state.confirmed_presentation_epoch.is_none() && !state.has_legacy_cursor_evidence
                {
                    self.legacy_capture_mode()
                } else {
                    state.confirmed_capture_mode
                }
            },
        )
    }

    /// Returns the actual committed epoch of the first and later modern CursorPresentationUpdate;
    /// the default placeholder state is `None`.
    pub fn confirmed_presentation_epoch(&self, display_id: u16) -> Option<u64> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.confirmed_presentation_epoch)
    }

    /// Atomically reads the confirmed presentation identity from a single display state under one
    /// lock; returns `None` if unconfirmed or absent.
    ///
    /// Constraint: callers must not combine `confirmed_presentation_epoch()` with a separately
    /// cached binding generation to form a lower bound,
    /// because when a new binding commits before the coordinator callback, the epoch and the old
    /// binding_generation would mismatch.
    pub fn confirmed_presentation_identity(
        &self,
        display_id: u16,
    ) -> Option<ConfirmedCursorPresentationIdentity> {
        let state = self.displays.get(&display_id)?;
        let epoch = state.confirmed_presentation_epoch?;
        Some(ConfirmedCursorPresentationIdentity {
            connection_generation: self.connection_generation,
            display_id,
            stream_binding_generation: state.binding_generation,
            epoch,
        })
    }

    /// Returns the confirmed presentation, for the UI to show the real fallback state.
    pub fn confirmed_presentation(&self, display_id: u16) -> CursorPresentation {
        self.displays
            .get(&display_id)
            .map_or(CursorPresentation::NativeLocal, |state| {
                state.confirmed_presentation
            })
    }

    /// Only returns the shape of the confirmed epoch; future or old epoch state must not be
    /// rendered early.
    pub fn current_shape(&self, display_id: u16) -> Option<Arc<CursorBitmap>> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state.shape_cache.get(&shape_id).cloned()
        })
    }

    /// Only returns the paired shape_id when the confirmed bitmap really exists, so the mobile
    /// cache never mismatches pixels and IDs.
    pub fn confirmed_shape_id(&self, display_id: u16) -> Option<u64> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state
                .shape_cache
                .contains_key(&shape_id)
                .then_some(shape_id)
        })
    }

    /// Returns the remote visibility of the confirmed epoch; `None` when unknown or unconfirmed.
    pub fn remote_visibility(&self, display_id: u16) -> Option<bool> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_visible)
                .flatten()
        })
    }

    /// Returns the remote normalized coordinates of the confirmed epoch.
    pub fn remote_position_norm(&self, display_id: u16) -> Option<(u16, u16)> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_position_norm)
                .flatten()
        })
    }

    /// Returns the current presentation fallback reason.
    pub fn fallback_reason(&self, display_id: u16) -> Option<CursorFallbackReason> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.fallback_reason)
    }

    /// Merges local context with the confirmed remote state; a confirmed Hidden/RemoteOverlay is
    /// not overridden by an optimistic requested_mode.
    pub fn decide(&self, display_id: u16, input: ViewerDecisionContext) -> CursorRenderDecision {
        let capture_mode = self.effective_capture_mode(display_id);
        let confirmed_presentation = self.confirmed_presentation(display_id);
        let remote_visible = self.remote_visibility(display_id);
        let remote_position = self.remote_position_norm(display_id);
        let has_active_shape = self.current_shape(display_id).is_some();
        let decision_input = ViewerCursorDecisionInput {
            is_streaming: input.is_streaming,
            window_active: input.window_active,
            pointer_in_video: input.pointer_in_video,
            pointer_over_local_ui: input.pointer_over_local_ui,
            view_only: input.view_only,
            requested_mode: input.requested_mode,
            effective_capture_mode: capture_mode,
            remote_cursor_visible: remote_visible,
            has_active_shape,
            remote_position_norm: remote_position,
            native_hide_supported: input.native_hide_supported,
            native_hide_failed: input.native_hide_failed,
            pointer_lock_active: input.pointer_lock_active,
        };
        let native = CursorRenderDecision {
            presentation: CursorPresentation::NativeLocal,
            hide_native: false,
            overlay: None,
        };
        let outside_full_control_canvas =
            !input.view_only && !input.pointer_in_video && !input.pointer_lock_active;
        if !input.is_streaming
            || !input.window_active
            || input.pointer_over_local_ui
            || outside_full_control_canvas
            || input.pointer_lock_active
            || (capture_mode == CursorCaptureMode::Separate && remote_visible == Some(false))
        {
            return resolve_viewer_cursor_decision(decision_input);
        }

        match confirmed_presentation {
            CursorPresentation::Hidden => {
                return CursorRenderDecision {
                    presentation: CursorPresentation::Hidden,
                    hide_native: if input.view_only {
                        false
                    } else {
                        input.native_hide_supported
                    },
                    overlay: None,
                };
            }
            CursorPresentation::RemoteOverlay if capture_mode == CursorCaptureMode::Separate => {
                // The view-only observation overlay is decided uniformly by the domain layer, and
                // the native navigation pointer always stays.
                if input.view_only {
                    return resolve_viewer_cursor_decision(decision_input);
                }
                if has_active_shape
                    && let Some((x_norm, y_norm)) = remote_position
                    && input.native_hide_supported
                    && !input.native_hide_failed
                {
                    return CursorRenderDecision {
                        presentation: CursorPresentation::RemoteOverlay,
                        hide_native: true,
                        overlay: Some(nndesk_domain::CursorOverlayPlacement::RemoteNormalized {
                            x_norm,
                            y_norm,
                        }),
                    };
                }
                return native;
            }
            _ => {}
        }
        resolve_viewer_cursor_decision(decision_input)
    }
}
