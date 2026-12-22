//! Latest cursor state mailbox: position updates can be merged, while shape and visibility dirty
//! flags must not be lost before the consumer confirms.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

use crossbeam_channel::Sender;
use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, CursorObservation, ScreenCapturer, normalize_cursor_coord},
};
use nndesk_domain::CursorCaptureMode;
use nndesk_protocol::CursorBitmap;
use tokio::sync::{Notify, watch};

use crate::input::CursorStateTracker;

pub use crate::pipeline::cursor_boundary_feed::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary,
};

/// Encodes the domain enum into the confirmation atomic, treating unknown values uniformly as the
/// most conservative `Excluded`.
const fn cursor_capture_mode_from_u8(value: u8) -> CursorCaptureMode {
    match value {
        0 => CursorCaptureMode::Embedded,
        1 => CursorCaptureMode::Separate,
        _ => CursorCaptureMode::Excluded,
    }
}

/// Converts the domain enum into a stable atomic storage value, forbidding reliance on the Rust
/// enum's default discriminants.
const fn cursor_capture_mode_to_u8(mode: CursorCaptureMode) -> u8 {
    match mode {
        CursorCaptureMode::Embedded => 0,
        CursorCaptureMode::Separate => 1,
        CursorCaptureMode::Excluded => 2,
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingCursorBoundary {
    revision: u64,
    capture_mode: CursorCaptureMode,
}

/// Connects the capture generation with the final encode delivery, so a pre-encode estimated frame
/// sequence cannot pose as the migration boundary.
pub(crate) struct CursorBoundaryPublisher {
    sender: watch::Sender<CursorCaptureBoundary>,
    feed_sender: CursorBoundaryFeedSender,
    pending: Mutex<Option<PendingCursorBoundary>>,
}

impl CursorBoundaryPublisher {
    /// The initial boundary is fixed at revision 0 with first runner frame sequence 1; later
    /// boundaries are advanced only by real encode products.
    fn new(initial: CursorCaptureMode) -> Self {
        let initial_boundary = CursorCaptureBoundary {
            revision: 0,
            capture_mode: initial,
            first_runner_frame_seq: 1,
        };
        let (sender, _) = watch::channel(initial_boundary);
        let (feed_sender, _) = CursorBoundaryFeed::new_pair(initial_boundary);
        Self {
            sender,
            feed_sender,
            pending: Mutex::new(None),
        }
    }

    /// The startup handshake only confirms the backend's real mode, without creating a runtime
    /// migration boundary.
    fn initialize(&self, mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let initial = CursorCaptureBoundary {
            revision: 0,
            capture_mode: mode,
            first_runner_frame_seq: 1,
        };
        self.feed_sender.reset_latest(initial);
        self.sender.send_replace(initial);
    }

    /// Records the latest migration; rapid consecutive migrations keep only the latest epoch, and
    /// old epoch products can never publish old boundaries.
    fn expect_transition(&self, revision: u64, capture_mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(PendingCursorBoundary {
            revision,
            capture_mode,
        });
    }

    /// Publishes the real frame sequence before the encoded frame actually enters the output queue;
    /// when the queue is full the caller skips this publish.
    pub(crate) fn publish_encoded(&self, cursor_capture_epoch: u64, frame_seq: u64) {
        let boundary = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            let Some(next) = *pending else {
                return;
            };
            if cursor_capture_epoch != next.revision {
                return;
            }
            *pending = None;
            CursorCaptureBoundary {
                revision: next.revision,
                capture_mode: next.capture_mode,
                first_runner_frame_seq: frame_seq.max(1),
            }
        };
        // Both the FIFO write and the watch-compatible publish happen before encoded_tx.try_send,
        // so the video side can drain synchronously after receiving.
        self.feed_sender.send_boundary(boundary);
        self.sender.send_replace(boundary);
    }

    fn receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.sender.subscribe()
    }

    fn feed(&self) -> CursorBoundaryFeed {
        self.feed_sender.feed()
    }
}

/// The real mode and monotonic `cursor_capture_epoch` shared by the capture thread and the control
/// plane.
pub(crate) struct CursorModeControl {
    effective_mode: AtomicU8,
    /// Pre-encode staging sequence for old host migrations; new boundaries must use the real
    /// delivery sequence in the FIFO feed instead.
    effective_frame_seq: AtomicU64,
    revision: AtomicU64,
    commit_lock: Mutex<()>,
    boundary: CursorBoundaryPublisher,
}

impl CursorModeControl {
    /// Initializes the shared state with the requested value; the capturer's real value is
    /// confirmed once more before the startup handshake completes.
    pub(crate) fn new(initial: CursorCaptureMode) -> Self {
        Self {
            effective_mode: AtomicU8::new(cursor_capture_mode_to_u8(initial)),
            effective_frame_seq: AtomicU64::new(1),
            revision: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            boundary: CursorBoundaryPublisher::new(initial),
        }
    }

    /// Lock-free read of the most recently confirmed real capture mode.
    pub(crate) fn mode(&self) -> CursorCaptureMode {
        cursor_capture_mode_from_u8(self.effective_mode.load(Ordering::Acquire))
    }

    /// The current epoch also serves as the public boundary revision; failed and no-change commands
    /// do not advance it.
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Completes the startup handshake, correcting the compatible watch and the FIFO latest to the
    /// backend's real mode while keeping revision 0.
    pub(crate) fn initialize(&self, mode: CursorCaptureMode, effective_frame_seq: u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        self.revision.store(0, Ordering::Release);
        self.boundary.initialize(mode);
    }

    /// Commits the real fallback value of a control command; an actual mode change or the backend
    /// falling back from the request both increment the epoch.
    /// In the latter case, even if the old and new enums are both `Excluded`, it means the capture
    /// representation went through a backend migration.
    pub(crate) fn commit_command(
        &self,
        requested: CursorCaptureMode,
        actual: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> (CursorCaptureMode, u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        let previous = self.mode();
        let representation_changed = previous != actual || requested != actual;
        self.effective_mode
            .store(cursor_capture_mode_to_u8(actual), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = if representation_changed {
            self.revision
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1)
        } else {
            self.revision()
        };
        if representation_changed {
            self.boundary.expect_transition(revision, actual);
        }
        (previous, revision)
    }

    /// A backend fallback or SCK recovery must increment the epoch even when the target enum is the
    /// same, because the capture representation was reconfirmed.
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn commit_forced_transition(
        &self,
        mode: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> u64 {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = self
            .revision
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.boundary.expect_transition(revision, mode);
        revision
    }

    /// Locks the final encode delivery critical section and confirms the sample still belongs to
    /// the current epoch.
    /// Shares the same short lock with mode commits, so a macOS async callback cannot be overtaken
    /// by a new migration between the check and the send.
    pub(crate) fn lock_epoch(&self, cursor_capture_epoch: u64) -> Option<MutexGuard<'_, ()>> {
        let guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.revision() == cursor_capture_epoch {
            Some(guard)
        } else {
            None
        }
    }

    pub(crate) fn boundary(&self) -> &CursorBoundaryPublisher {
        &self.boundary
    }

    pub(crate) fn boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.boundary.receiver()
    }

    pub(crate) fn boundary_feed(&self) -> CursorBoundaryFeed {
        self.boundary.feed()
    }

    /// Reads the platform-applied `(revision, mode)` inside the commit short lock, avoiding torn
    /// state from rapid reversals.
    pub(crate) fn applied_state(&self) -> (u64, CursorCaptureMode) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        (self.revision(), self.mode())
    }

    /// Pre-encode staging sequence compatible with old hosts; presentation migrations must not use
    /// it in place of `CursorCaptureBoundary`.
    pub(crate) fn effective_frame_seq(&self) -> u64 {
        self.effective_frame_seq.load(Ordering::Acquire)
    }
}

/// Applies the mode on the capture thread; failure returns a structured error directly, without
/// polluting the confirmation state of other commands.
/// Returns `(old real mode, new real mode, new epoch)`, from which the caller clears caches and
/// waits for real frames of the new epoch.
pub(crate) fn apply_cursor_capture_mode(
    capturer: &mut dyn ScreenCapturer,
    tracker: &mut CursorStateTracker,
    mailbox: &CursorMailbox,
    control: &CursorModeControl,
    requested: CursorCaptureMode,
    effective_frame_seq: u64,
) -> Result<(CursorCaptureMode, CursorCaptureMode, u64), AppError> {
    let actual = capturer.set_cursor_capture_mode(requested)?;
    let (previous, revision) = control.commit_command(requested, actual, effective_frame_seq);
    if actual != previous || requested != actual {
        tracker.reset();
        mailbox.reset();
    }
    Ok((previous, actual, revision))
}

/// Latest state protected by the mailbox mutex; the bitmap is only attached to a delta while not
/// yet delivered, so position updates do not retransmit pixels.
#[derive(Debug, Default)]
struct CursorMailboxState {
    latest: Option<CursorObservation>,
    cached_shape: Option<(u64, Arc<CursorBitmap>)>,
    delivered_shape_id: Option<u64>,
    delivered_visibility: Option<bool>,
    pending_shape_change: bool,
    pending_visibility_change: bool,
    publish_seq: u64,
    delivered_seq: u64,
}

/// Lock-safe latest cursor state mailbox shared across the capture thread and the async host pump.
///
/// Position updates keep only the latest slot; shape and visibility each keep their dirty flag, so
/// even a full old bounded channel does not affect this mailbox.
#[derive(Debug)]
pub struct CursorMailbox {
    state: Mutex<CursorMailboxState>,
    notify: Arc<Notify>,
}

impl Default for CursorMailbox {
    /// Creates an empty mailbox with an async waker.
    fn default() -> Self {
        Self::new()
    }
}

impl CursorMailbox {
    /// Creates an empty mailbox; `Notify` stores wakeups with a single permit, so notifications are
    /// not lost before the consumer awaits.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CursorMailboxState::default()),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Recovers from mutex poisoning, so the media hot path does not refuse service forever because
    /// a caller panicked.
    fn lock_state(&self) -> MutexGuard<'_, CursorMailboxState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Publishes the latest observation and returns a monotonic publish sequence; shape and
    /// visibility dirty flags persist until `take_pending`.
    pub fn publish(&self, observation: CursorObservation) -> u64 {
        let seq = {
            let mut state = self.lock_state();
            state.publish_seq = state.publish_seq.saturating_add(1);
            let seq = state.publish_seq;
            let previous = state.latest.take();
            let previous_shape_id = previous.as_ref().map_or(0, |obs| obs.shape_id);
            let mut merged = observation;
            let has_explicit_shape = merged.shape.is_some();
            let has_shape_identity = has_explicit_shape || merged.shape_id != 0;

            if has_explicit_shape {
                let shape_id = merged.shape_id;
                if let Some(shape) = &merged.shape {
                    state.cached_shape = Some((shape_id, Arc::clone(shape)));
                }
            } else if merged.shape_id == 0 {
                // A pure position update of the old `CursorInfo` has no shape_id, so 0 here only
                // means "keep the current identity".
                merged.shape_id = previous_shape_id;
            }

            if has_shape_identity && state.delivered_shape_id != Some(merged.shape_id) {
                state.pending_shape_change = true;
            }
            if state.delivered_visibility != Some(merged.visible) {
                state.pending_visibility_change = true;
            }

            // The cached bitmap is not attached to the latest slot early; only a pending shape or
            // the handshake snapshot expands pixels.
            if !has_explicit_shape {
                merged.shape = None;
            }
            state.latest = Some(merged);
            seq
        };
        self.notify.notify_one();
        seq
    }

    /// Normalizes and publishes an old `CursorInfo`, as the unified entry for the three host
    /// pipelines.
    pub fn publish_cursor_info(
        &self,
        info: CursorInfo,
        frame_width: u32,
        frame_height: u32,
        capture_mode: CursorCaptureMode,
    ) -> u64 {
        self.publish(cursor_observation_from_info(
            info,
            frame_width,
            frame_height,
            Some(capture_mode),
        ))
    }

    /// Takes and confirms the latest dirty state; an undelivered latest shape comes with the full
    /// bitmap, while position frames do not repeat an already delivered shape.
    pub fn take_pending(&self) -> Option<CursorObservation> {
        let mut state = self.lock_state();
        // A bitmap not yet ready only affects shape attachment, and must not let the same
        // publish_seq be consumed twice.
        if state.publish_seq <= state.delivered_seq {
            return None;
        }
        let mut observation = state.latest.clone()?;
        let shape_undelivered = state.delivered_shape_id != Some(observation.shape_id)
            && (observation.shape.is_some() || observation.shape_id != 0);
        if state.pending_shape_change || shape_undelivered {
            if observation.shape.is_none()
                && let Some((shape_id, shape)) = &state.cached_shape
                && *shape_id == observation.shape_id
            {
                observation.shape = Some(Arc::clone(shape));
            }
            if observation.shape.is_some() {
                // Without a bitmap only the identity change is delivered and the dirty flag stays,
                // so an undelivered shape is not wrongly recorded as confirmed.
                state.delivered_shape_id = Some(observation.shape_id);
                state.pending_shape_change = false;
            }
        } else {
            observation.shape = None;
        }
        state.delivered_visibility = Some(observation.visible);
        state.pending_visibility_change = false;
        state.delivered_seq = state.publish_seq;
        if let Some(latest) = &mut state.latest {
            latest.shape = None;
        }
        Some(observation)
    }

    /// Returns the full current state including the cached bitmap, for the first handshake,
    /// reconnects or runner replacement, without changing the confirmation cursor.
    pub fn snapshot(&self) -> Option<CursorObservation> {
        let state = self.lock_state();
        let mut observation = state.latest.clone()?;
        if let Some((shape_id, shape)) = &state.cached_shape
            && *shape_id == observation.shape_id
        {
            observation.shape = Some(Arc::clone(shape));
        }
        Some(observation)
    }

    /// Clears old display or old backend state; the sequence stays monotonic and advances once,
    /// waking waiters to rebuild the snapshot.
    pub fn reset(&self) {
        {
            let mut state = self.lock_state();
            state.latest = None;
            state.cached_shape = None;
            state.delivered_shape_id = None;
            state.delivered_visibility = None;
            state.pending_shape_change = false;
            state.pending_visibility_change = false;
            state.publish_seq = state.publish_seq.saturating_add(1);
            state.delivered_seq = state.publish_seq;
        }
        self.notify.notify_one();
    }

    /// Returns the latest publish sequence, for async consumers to use as the wait cursor.
    pub fn publish_seq(&self) -> u64 {
        self.lock_state().publish_seq
    }

    /// Returns the most recently consumed publish sequence; a bitmap not yet ready does not block
    /// later new publishes.
    pub fn delivered_seq(&self) -> u64 {
        self.lock_state().delivered_seq
    }

    /// Confirmation sequence alias for old callers, with exactly the same semantics as
    /// `delivered_seq`.
    pub fn acked_seq(&self) -> u64 {
        self.delivered_seq()
    }

    /// Queries whether an undelivered shape change exists.
    pub fn has_pending_shape_change(&self) -> bool {
        self.lock_state().pending_shape_change
    }

    /// Queries whether an undelivered visibility change exists.
    pub fn has_pending_visibility_change(&self) -> bool {
        self.lock_state().pending_visibility_change
    }

    /// Clones the async waker, for host pumps that need a custom select.
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// Waits for the publish sequence to leave `observed_seq`; after each wakeup it rereads the
    /// sequence under the lock, so coalesced wakeups cause no lost state.
    pub async fn wait_for_update(&self, observed_seq: u64) {
        loop {
            let notified = self.notify.notified();
            if self.publish_seq() != observed_seq {
                return;
            }
            notified.await;
        }
    }
}

/// Converts old pixel coordinates and an optional shape into a protocol layer normalized
/// observation; empty-size hide updates keep the shape_id but build no bitmap.
pub fn cursor_observation_from_info(
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: Option<CursorCaptureMode>,
) -> CursorObservation {
    let (shape_id, shape) = match info.shape_update {
        Some(update) if update.width > 0 && update.height > 0 => {
            let shape_id = update.shape_id;
            let shape = Arc::new(CursorBitmap {
                width: update.width,
                height: update.height,
                hotspot_x: update.hotspot_x,
                hotspot_y: update.hotspot_y,
                rgba_pixels: update.rgba_pixels,
            });
            (shape_id, Some(shape))
        }
        Some(update) => (update.shape_id, None),
        None => (0, None),
    };
    CursorObservation {
        x_norm: normalize_cursor_coord(info.x, frame_width),
        y_norm: normalize_cursor_coord(info.y, frame_height),
        visible: info.visible,
        shape_id,
        shape,
        capture_mode,
    }
}

/// Writes the lossless latest state mailbox first, then tries the old bounded channel, so
/// backpressure only affects the compatibility channel without losing shape or visibility dirty
/// flags.
pub(crate) fn dispatch_cursor_observation(
    mailbox: &CursorMailbox,
    tracker: &mut CursorStateTracker,
    legacy_tx: &Sender<CursorInfo>,
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: CursorCaptureMode,
) {
    mailbox.publish_cursor_info(info.clone(), frame_width, frame_height, capture_mode);
    if let Some(delta) = tracker.filter_delta(info) {
        let _ = legacy_tx.try_send(delta);
    }
}
