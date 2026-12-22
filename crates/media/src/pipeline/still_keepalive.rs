//! Host state machine for 30fps quality convergence on motion-to-still and 1~2fps ultra-small
//! static keepalive pulse P frames,
//! plus the fallback synthesis of an initial desktop snapshot on a first-frame `WAIT_TIMEOUT`.
//!
//! Design and constraints (fixing permanent freezes when idle at the root):
//! 1. when the picture goes from motion to still, the cached texture is first re-encoded at `30fps`
//!    (`33ms`) to complete QP convergence for text sharpness;
//! 2. once the residual converges it automatically switches to `1~2fps` (default `750ms`)
//!    ultra-small static keepalive repeat P frames tagged `FrameFlags::STILL_KEEPALIVE`:
//!    - keeping the hardware codec pipeline, QUIC stream window and NAT mapping warm so they never
//!      starve;
//!    - telling ABR to hold the `IdleHold` frozen state, strictly forbidding blindly pushing the
//!      bitrate up to 45~120 Mbps while idle;
//!    - keepalive beats must never call `request_keyframe()` to send a large IDR, so slow Relay
//!      servers are not overwhelmed;
//! 3. if the first frame returns `Unchanged` (`WAIT_TIMEOUT`) right at startup, a display switch or
//!    an `AccessLost` rebuild, an initial snapshot is synthesized into the still frame cache
//!    immediately
//!    and a first-frame IDR with inline `VPS/SPS/PPS` produced in `0ms`, so a `RequestIdr` received
//!    at any still moment recovers instantly.
//!
//! @author kongweiguang

use std::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Sender, TrySendError};
use nndesk_application::ports::media::{
    CapturedFrame, DisplayInfo, EncodedFrame, EncodedPacketMeta, PixelFormat, ScreenCapturer,
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use tracing::{info, warn};

use crate::{frame_pool::FrameBufferPool, pipeline::cursor_mailbox::CursorModeControl};

/// Maximum number of refinement P frames automatically re-encoded after the picture goes from
/// motion to still.
pub const STILL_FRAME_REFINEMENT_COUNT: u8 = 6;

/// 30fps text clarity QP convergence interval after motion-to-still (33ms).
pub const STILL_FRAME_REFINEMENT_INTERVAL: Duration = Duration::from_millis(33);

/// Early convergence threshold of still frame refinement (bytes): when the refinement P frame
/// payload shrinks to `<= 2 KiB` the encode reference frame residual has converged.
pub const STILL_REFINEMENT_CONVERGED_BYTES: usize = 2_048;

/// Default static keepalive repeat P frame interval (750ms ~ 1.33fps, within the 1~2fps sweet spot
/// and clear of the 300ms refinement drain detection window).
pub const DEFAULT_STILL_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(750);

/// Decision of the action the media loop should take when capture returns `Unchanged`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnchangedEncodeAction {
    /// After startup, a display switch or `AccessLost` there is no still frame cache yet, so the
    /// initial desktop snapshot is grabbed immediately and a first-frame IDR forced.
    BootstrapInitialSnapshotIdr,
    /// A `RequestIdr` was received while still, so the existing still frame cache is reused
    /// immediately to re-encode an IDR keyframe in `0ms`.
    ImmediateIdrFromCache,
    /// Early after motion-to-still, regular refinement P frames are re-encoded at 30fps (washing
    /// out motion blur).
    RefinementPFrame,
    /// After refinement converges, very small repeat P frames tagged `FrameFlags::STILL_KEEPALIVE`
    /// are sent at 1~2fps (never requesting an IDR).
    KeepalivePFrame,
    /// No re-encode needed right now; keep sleeping at low power.
    IdleNoop,
}

/// State machine maintaining motion-to-still refinement, static keepalive cadence and monotonically
/// increasing microsecond timestamps across frames.
#[derive(Clone, Debug)]
pub struct StillPacingTracker {
    has_emitted_initial_frame: bool,
    refinements_left: u8,
    in_keepalive: bool,
    keepalive_interval: Duration,
    last_encoded_at: Instant,
    last_timestamp_us: u64,
}

impl StillPacingTracker {
    /// Creates the still convergence and pulse keepalive state machine with the given keepalive
    /// period.
    pub fn new(keepalive_interval: Duration, now: Instant) -> Self {
        Self {
            has_emitted_initial_frame: false,
            refinements_left: 0,
            in_keepalive: false,
            keepalive_interval,
            last_encoded_at: now,
            last_timestamp_us: 0,
        }
    }

    /// Returns whether it has converged into the 1~2fps static keepalive pulse phase.
    pub const fn is_in_keepalive(&self) -> bool {
        self.in_keepalive
    }

    /// Advances and returns a strictly monotonically increasing frame microsecond timestamp, so
    /// identical PTS on re-encoded still frames cannot make the hardware MFT drop frames or
    /// misbehave in rate control.
    pub fn next_monotonic_timestamp_us(&mut self, candidate_us: u64) -> u64 {
        let base = if candidate_us == 0 {
            now_unix_micros_fallback()
        } else {
            candidate_us
        };
        let next = if base <= self.last_timestamp_us {
            self.last_timestamp_us.saturating_add(1_000)
        } else {
            base
        };
        self.last_timestamp_us = next;
        next
    }

    /// Generates a fresh monotonic microsecond timestamp for re-encoding the cached still frame.
    pub fn fresh_reencode_timestamp_us(&mut self) -> u64 {
        let now_us = now_unix_micros_fallback();
        self.next_monotonic_timestamp_us(now_us)
    }

    /// Records that a real motion desktop frame was encoded successfully, resetting the 30fps
    /// refinement rounds and leaving the static keepalive state.
    pub fn on_motion_frame(&mut self, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
        self.in_keepalive = false;
        self.last_encoded_at = now;
    }

    /// Resets the state on a display switch, device rebuild or `AccessLost`, so if the next beat
    /// hits `WAIT_TIMEOUT` it can trigger the initial snapshot IDR immediately.
    pub fn on_reset(&mut self) {
        self.has_emitted_initial_frame = false;
        self.refinements_left = 0;
        self.in_keepalive = false;
    }

    /// Decides the encode action this round should take when capture returns `Unchanged`.
    pub fn poll_unchanged_action(
        &self,
        pending_idr: bool,
        has_cached_frame: bool,
        now: Instant,
    ) -> UnchangedEncodeAction {
        if !has_cached_frame {
            if !self.has_emitted_initial_frame || pending_idr {
                return UnchangedEncodeAction::BootstrapInitialSnapshotIdr;
            }
            return UnchangedEncodeAction::IdleNoop;
        }
        if pending_idr {
            return UnchangedEncodeAction::ImmediateIdrFromCache;
        }
        let elapsed = now.saturating_duration_since(self.last_encoded_at);
        if self.refinements_left > 0 {
            if elapsed >= STILL_FRAME_REFINEMENT_INTERVAL {
                return UnchangedEncodeAction::RefinementPFrame;
            }
            return UnchangedEncodeAction::IdleNoop;
        }
        if !self.keepalive_interval.is_zero() && elapsed >= self.keepalive_interval {
            return UnchangedEncodeAction::KeepalivePFrame;
        }
        UnchangedEncodeAction::IdleNoop
    }

    /// Records that the initial desktop snapshot IDR or a still period cached IDR re-encode
    /// finished.
    pub fn complete_idr_dispatch(&mut self, start_refinement: bool, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.last_encoded_at = now;
        if start_refinement {
            self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
            self.in_keepalive = false;
        } else if self.refinements_left == 0 {
            self.in_keepalive = true;
        }
    }

    /// Records that one 30fps still refinement P frame finished, switching to the static keepalive
    /// state when the size converges to `<= 2 KiB` or the rounds run out.
    pub fn complete_refinement(&mut self, encoded_bytes: usize, now: Instant) {
        self.last_encoded_at = now;
        if encoded_bytes <= STILL_REFINEMENT_CONVERGED_BYTES || self.refinements_left <= 1 {
            self.refinements_left = 0;
            self.in_keepalive = true;
        } else {
            self.refinements_left = self.refinements_left.saturating_sub(1);
        }
    }

    /// Records that one 1~2fps static keepalive repeat P frame finished.
    pub fn complete_keepalive(&mut self, now: Instant) {
        self.in_keepalive = true;
        self.last_encoded_at = now;
    }
}

/// Synthesizes, for a generic `ScreenCapturer` in the first-frame `Unchanged` case, an initial
/// fallback BGRA8 frame matching the target display size
/// (Windows first tries a real GDI desktop screenshot, while non-Windows or restricted sessions
/// fall back to a neutral dark gray frame).
pub fn synthesize_initial_bgra_snapshot(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
    fallback_width: u32,
    fallback_height: u32,
    pool: Option<&FrameBufferPool>,
) -> CapturedFrame {
    let displays = capturer.displays().unwrap_or_default();
    let matched: Option<&DisplayInfo> = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.iter().find(|d| d.is_primary))
        .or_else(|| displays.first());

    #[cfg(windows)]
    if let Some(info) = matched {
        let temp_pool;
        let active_pool = match pool {
            Some(p) => p,
            None => {
                temp_pool = FrameBufferPool::new(4, 32 * 1024 * 1024);
                &temp_pool
            }
        };
        return crate::capture::win_dxgi_bridge::capture_gdi_desktop_snapshot_bgra(
            info,
            active_pool,
        );
    }

    let raw_w = matched
        .map(|d| d.width)
        .filter(|&w| w > 0)
        .unwrap_or(fallback_width.max(320));
    let raw_h = matched
        .map(|d| d.height)
        .filter(|&h| h > 0)
        .unwrap_or(fallback_height.max(240));
    let width = (raw_w & !1).max(2);
    let height = (raw_h & !1).max(2);
    let stride = width * 4;
    let total_bytes = (stride as usize) * (height as usize);
    let mut data = match pool {
        Some(p) => p.acquire_sized(total_bytes).into_vec(),
        None => vec![0u8; total_bytes],
    };
    for px in data.as_chunks_mut::<4>().0 {
        *px = [24, 26, 30, 255];
    }

    CapturedFrame {
        display_id: matched.map_or(display_id, |d| d.id),
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros_fallback(),
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// Gets the current system UNIX microsecond timestamp.
fn now_unix_micros_fallback() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| (d.as_micros() as u64).max(1))
}

/// Live statistics snapshot of the host media pipeline (shared by the CPU and VRAM pipelines).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostMediaStats {
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub keepalive_frames: u64,
    pub unchanged_polls: u64,
    pub access_lost_events: u64,
    pub dropped_encoded_packets: u64,
    pub last_encode_time_us: u32,
}

pub(crate) struct SharedHostCounters {
    pub(crate) encoded_frames: AtomicU64,
    pub(crate) keyframes: AtomicU64,
    pub(crate) keepalive_frames: AtomicU64,
    pub(crate) unchanged_polls: AtomicU64,
    pub(crate) access_lost_events: AtomicU64,
    pub(crate) dropped_encoded_packets: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) next_frame_seq: AtomicU64,
    pub(crate) in_keepalive: AtomicBool,
    pub(crate) consecutive_access_lost_polls: AtomicU64,
    /// Atomically packs `(display_id: u16 << 48 | width: u24 << 24 | height: u24)` of the most
    /// recent real capture frame, where `0` means nothing captured yet.
    pub(crate) captured_dims_packed: AtomicU64,
}

impl SharedHostCounters {
    /// Creates the initialized set of atomic counters, recording the starting frame sequence so hot
    /// rebuilds can continue it.
    pub(crate) fn new(initial_frame_seq: u64) -> Self {
        Self {
            encoded_frames: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            keepalive_frames: AtomicU64::new(0),
            unchanged_polls: AtomicU64::new(0),
            access_lost_events: AtomicU64::new(0),
            dropped_encoded_packets: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            next_frame_seq: AtomicU64::new(initial_frame_seq.max(1)),
            in_keepalive: AtomicBool::new(false),
            consecutive_access_lost_polls: AtomicU64::new(0),
            captured_dims_packed: AtomicU64::new(0),
        }
    }

    /// Records one capture access loss (lock screen/secure desktop/display sleep transition) and
    /// prints a structured warning on a throttle period,
    /// so operations and tests can clearly tell "delayed recovery wait" apart from "capture
    /// pipeline hung".
    pub(crate) fn record_capture_access_lost(&self) -> u64 {
        self.access_lost_events.fetch_add(1, Ordering::Relaxed);
        let streak = self
            .consecutive_access_lost_polls
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if streak == 1 || streak.is_multiple_of(25) {
            warn!(
                consecutive_access_lost_polls = streak,
                "被控端屏幕采集处于 AccessLost 延迟恢复等待（可能处于锁屏/安全桌面或显示器休眠），将持续重试直至桌面恢复"
            );
        }
        streak
    }

    /// Records one normal capture poll (a real frame or a static Unchanged); if it was previously
    /// in the delayed recovery state, it clears it and prints a recovery log.
    pub(crate) fn record_capture_healthy(&self) {
        let previous = self.consecutive_access_lost_polls.swap(0, Ordering::AcqRel);
        if previous > 0 {
            info!(
                previous_lost_polls = previous,
                "被控端屏幕采集已从 AccessLost 延迟恢复等待中恢复"
            );
        }
    }

    /// Atomically writes `(display_id, width, height)` of the most recent real capture frame, for
    /// the host control plane to detect silent resolution fallbacks.
    pub(crate) fn set_captured_dimensions(&self, display_id: u16, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let packed = (u64::from(display_id) << 48)
            | (u64::from(width & 0x00FF_FFFF) << 24)
            | u64::from(height & 0x00FF_FFFF);
        self.captured_dims_packed.store(packed, Ordering::Release);
    }

    /// Clears the most recent capture size record on a display switch or `AccessLost`, so the old
    /// display size does not interfere with the new display topology check.
    pub(crate) fn clear_captured_dimensions(&self) {
        self.captured_dims_packed.store(0, Ordering::Release);
    }

    /// Lock-free read of `(display_id, width, height)` of the most recent real capture frame;
    /// returns `None` when nothing has been captured yet.
    pub(crate) fn captured_dimensions(&self) -> Option<(u16, u32, u32)> {
        let packed = self.captured_dims_packed.load(Ordering::Acquire);
        if packed == 0 {
            return None;
        }
        let display_id = (packed >> 48) as u16;
        let width = ((packed >> 24) & 0x00FF_FFFF) as u32;
        let height = (packed & 0x00FF_FFFF) as u32;
        (width > 0 && height > 0).then_some((display_id, width, height))
    }

    /// Exports the current read-only statistics snapshot.
    pub(crate) fn snapshot(&self) -> HostMediaStats {
        HostMediaStats {
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            keepalive_frames: self.keepalive_frames.load(Ordering::Relaxed),
            unchanged_polls: self.unchanged_polls.load(Ordering::Relaxed),
            access_lost_events: self.access_lost_events.load(Ordering::Relaxed),
            dropped_encoded_packets: self.dropped_encoded_packets.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// Encode product delivery input context (removing the duplicated frame header tagging and channel
/// delivery logic of the CPU and VRAM host pipelines).
pub(crate) struct PacketDispatchInput<'a> {
    pub(crate) codec: VideoCodecKind,
    pub(crate) display_id: u16,
    pub(crate) capture_timestamp_us: u64,
    pub(crate) meta: EncodedPacketMeta,
    pub(crate) is_keepalive: bool,
    pub(crate) payload: Vec<u8>,
    /// Media layer sidecar epoch, avoiding changes to the public capture and encoded frame types of
    /// application/domain.
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) cursor_mode: Option<&'a CursorModeControl>,
    pub(crate) encoded_tx: &'a Sender<EncodedFrame>,
    pub(crate) counters: &'a SharedHostCounters,
}

/// Encode product delivery result.
pub(crate) enum PacketDispatchOutcome {
    Sent,
    StaleEpochNeedsIdr,
    ChannelFullNeedsIdr,
    Disconnected,
}

/// Builds the 28-byte `VideoFrameHeader` uniformly (writing `encode_time_us` and
/// `STILL_KEEPALIVE`), updates counters and delivers to the output queue.
pub(crate) fn dispatch_encoded_packet(
    frame_seq: &mut u64,
    pending_idr_reencode: &mut bool,
    non_kf_attempts: &mut u8,
    input: PacketDispatchInput<'_>,
) -> PacketDispatchOutcome {
    // The short lock covers the final epoch check, sequence allocation, boundary publishing and
    // try_send; stale async products exit before counting.
    let _epoch_guard = input
        .cursor_mode
        .and_then(|control| control.lock_epoch(input.cursor_capture_epoch));
    if input.cursor_mode.is_some() && _epoch_guard.is_none() {
        return PacketDispatchOutcome::StaleEpochNeedsIdr;
    }

    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if input.meta.is_keyframe {
        flags = flags.with(FrameFlags::KEY_FRAME);
        input.counters.keyframes.fetch_add(1, Ordering::Relaxed);
    } else if input.is_keepalive {
        flags = flags.with(FrameFlags::STILL_KEEPALIVE);
        input
            .counters
            .keepalive_frames
            .fetch_add(1, Ordering::Relaxed);
    }
    if input.meta.is_hdr10 {
        flags = flags.with(FrameFlags::HDR10);
    }
    if input.meta.is_chroma_444 {
        flags = flags.with(FrameFlags::CHROMA_444);
    }
    let encoded_frame_seq = *frame_seq;
    let header = VideoFrameHeader::new(
        encoded_frame_seq,
        input.capture_timestamp_us,
        input.display_id,
        WireVideoCodec::from_domain(input.codec),
        flags,
        input.payload.len() as u32,
    )
    .with_encode_time_us(input.meta.encode_time_us);

    *frame_seq = frame_seq.saturating_add(1);
    input
        .counters
        .next_frame_seq
        .store(*frame_seq, Ordering::Release);
    input
        .counters
        .last_encode_time_us
        .store(input.meta.encode_time_us, Ordering::Relaxed);
    input
        .counters
        .encoded_frames
        .fetch_add(1, Ordering::Relaxed);

    // Each pipeline has only one encode producer and consumers only free slots; capacity is
    // confirmed first and the boundary published right next to try_send,
    // so a not yet delivered frame sequence is never wrongly published as a migration boundary when
    // the queue is full.
    let queue_has_capacity = input
        .encoded_tx
        .capacity()
        .is_none_or(|capacity| input.encoded_tx.len() < capacity);
    if queue_has_capacity && let Some(control) = input.cursor_mode {
        control
            .boundary()
            .publish_encoded(input.cursor_capture_epoch, encoded_frame_seq);
    }

    match input.encoded_tx.try_send(EncodedFrame {
        header,
        payload: input.payload,
    }) {
        Ok(()) => {
            if input.meta.is_keyframe {
                *pending_idr_reencode = false;
                *non_kf_attempts = 0;
            } else if *pending_idr_reencode {
                *non_kf_attempts = non_kf_attempts.saturating_add(1);
                if *non_kf_attempts >= 3 {
                    *pending_idr_reencode = false;
                    *non_kf_attempts = 0;
                }
            }
            PacketDispatchOutcome::Sent
        }
        Err(TrySendError::Full(_)) => {
            input
                .counters
                .dropped_encoded_packets
                .fetch_add(1, Ordering::Relaxed);
            *pending_idr_reencode = true;
            *non_kf_attempts = 0;
            PacketDispatchOutcome::ChannelFullNeedsIdr
        }
        Err(TrySendError::Disconnected(_)) => PacketDispatchOutcome::Disconnected,
    }
}

/// Encode pipeline shape signature (resolution/chroma/bit depth): a hot reconfiguration only needs
/// an IDR refresh when this signature changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderPipelineShape {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chroma: nndesk_domain::ChromaSubsampling,
    pub(crate) color_depth: nndesk_domain::ColorDepth,
}

impl EncoderPipelineShape {
    pub(crate) fn from_config(cfg: &nndesk_application::ports::media::EncoderConfig) -> Self {
        Self {
            width: cfg.width,
            height: cfg.height,
            chroma: cfg.chroma,
            color_depth: cfg.color_depth,
        }
    }
}

/// Aligns the measured capture frame size to positive even numbers and compares it with the current
/// active capture size:
/// - returns `true` when an actual mid-stream resolution/DPI jump happened (the still frame cache
///   must be cleared and an IDR with new parameter sets forced on the first frame);
/// - refreshes the width and height in `last_pipeline_shape` in sync, so later ABR `Reconfigure`
///   calls carrying the old initial size cannot trigger repeated encoder rebuild jitter.
pub(crate) fn track_captured_dimensions(
    captured_dimensions: &mut Option<(u32, u32)>,
    last_pipeline_shape: &mut Option<EncoderPipelineShape>,
    raw_width: u32,
    raw_height: u32,
) -> bool {
    let aligned = ((raw_width & !1).max(2), (raw_height & !1).max(2));
    let mid_stream_changed = captured_dimensions.is_some_and(|prev| prev != aligned);
    *captured_dimensions = Some(aligned);
    if let Some(shape) = last_pipeline_shape {
        shape.width = aligned.0;
        shape.height = aligned.1;
    }
    mid_stream_changed
}

/// Overrides the old negotiated width and height in external `Reconfigure` instructions with the
/// current active capture size, so periodic ABR bitrate changes cannot push the new resolution back
/// to the initial size.
pub(crate) fn pin_reconfigure_to_captured_dimensions(
    cfg: &mut nndesk_application::ports::media::EncoderConfig,
    captured_dimensions: Option<(u32, u32)>,
) {
    if let Some((cap_w, cap_h)) = captured_dimensions {
        cfg.width = cap_w;
        cfg.height = cap_h;
    }
}

/// Rate limits by sleeping in slices of the target frame interval, looping in 4ms short slices
/// while watching both `stop_flag` and the control instruction channel.
pub(crate) fn sleep_for_frame_pacing<C>(
    tick_start: Instant,
    frame_interval: Duration,
    stop_flag: &AtomicBool,
    cmd_rx: &crossbeam_channel::Receiver<C>,
) {
    while !stop_flag.load(Ordering::Acquire) && cmd_rx.is_empty() {
        let elapsed = tick_start.elapsed();
        if elapsed >= frame_interval {
            break;
        }
        let step = (frame_interval - elapsed).min(Duration::from_millis(4));
        std::thread::sleep(step);
    }
}

/// Computes the expected frame interval from the target frame rate (limited to the legal range
/// 1..=240 Hz).
pub(crate) fn target_frame_interval(target_fps: u16) -> Duration {
    let fps = u64::from(target_fps.clamp(1, 240));
    Duration::from_micros(1_000_000 / fps)
}
