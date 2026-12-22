//! `ViewerMediaRunner` helper submodule for the zero-freeze IDR self-healing state machine,
//! parameter set prewarming on in-place rebuilds and decoded frame publishing.
//!
//! @author kongweiguang

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{DecodedFrame, EncodedFrame, VideoDecoder};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

use crate::{
    codec::annex_b::ParameterSetCache,
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::viewer_runner::{
        SharedViewerCounters, VIEWER_IDR_STALL_RETRY_INTERVAL, ViewerIdrNeededCallback,
    },
};

/// Minimum throttle merge window (150ms) for the decode thread firing the `on_idr_needed` callback,
/// so the same damaged GOP cannot create a storm of duplicate IDRs.
const VIEWER_IDR_CALLBACK_COALESCE: Duration = Duration::from_millis(150);

/// Threshold (2 frames) of consecutive non-keyframes returning `Ok(None)` before any IDR reference
/// frame arrives that triggers an immediate IDR request.
pub(crate) const ORPHAN_NONE_STREAK_THRESHOLD: u32 = 2;
/// Packet count threshold of consecutive valid non-empty video packets always returning `Ok(None)`
/// (zero output frames) that triggers a silent hang rebuild.
pub const DECODER_SILENT_STALL_PACKET_THRESHOLD: u32 = 12;
/// Keyframe threshold of consecutive valid packets carrying IDR keyframes still returning
/// `Ok(None)` that triggers a silent hang rebuild.
pub const DECODER_SILENT_STALL_IDR_THRESHOLD: u32 = 2;

/// Decode side zero-freeze IDR self-healing tracker: uniformly covers errors, inbound packet drops,
/// orphan P frame `Ok(None)`, the `Flush` empty window and `500ms` periodic retries.
#[derive(Default)]
pub(crate) struct ViewerIdrRecoveryState {
    pub(crate) awaiting_idr: bool,
    pub(crate) saw_idr_since_reset: bool,
    pub(crate) orphan_none_streak: u32,
    pub(crate) post_flush_deadline: Option<Instant>,
    pub(crate) last_idr_cb_at: Option<Instant>,
}

impl ViewerIdrRecoveryState {
    /// Handles a display switch or reconnect `Flush`: resets the reference frame flag and mounts
    /// the `500ms` no-frame fallback nudge timer.
    pub(crate) fn on_flush(&mut self, now: Instant) {
        self.awaiting_idr = false;
        self.saw_idr_since_reset = false;
        self.orphan_none_streak = 0;
        self.post_flush_deadline = Some(now + VIEWER_IDR_STALL_RETRY_INTERVAL);
        self.last_idr_cb_at = None;
    }

    /// Records that a real IDR keyframe was decoded successfully, fully clearing the wait flag and
    /// periodic nudge timer.
    pub(crate) fn on_idr_decoded(&mut self, needs_idr: &AtomicBool) {
        self.awaiting_idr = false;
        self.saw_idr_since_reset = true;
        self.orphan_none_streak = 0;
        self.post_flush_deadline = None;
        self.last_idr_cb_at = None;
        needs_idr.store(false, Ordering::Release);
    }

    /// Sets `awaiting_idr` and calls `on_idr_needed` immediately within the `150ms` throttle merge
    /// window.
    pub(crate) fn mark_idr_needed(
        &mut self,
        needs_idr: &AtomicBool,
        on_idr_needed: &Mutex<Option<ViewerIdrNeededCallback>>,
        now: Instant,
    ) {
        self.awaiting_idr = true;
        self.saw_idr_since_reset = false;
        self.post_flush_deadline = None;
        needs_idr.store(true, Ordering::Release);
        if self
            .last_idr_cb_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < VIEWER_IDR_CALLBACK_COALESCE)
        {
            return;
        }
        if let Some(cb) = on_idr_needed.lock().ok().and_then(|g| g.clone()) {
            self.last_idr_cb_at = Some(now);
            cb();
        }
    }

    /// On the `20ms` poll or packet tail, checks whether the `Flush` timeout or the `500ms`
    /// periodic nudge window was hit.
    pub(crate) fn poll_periodic_retry(
        &mut self,
        needs_idr: &AtomicBool,
        on_idr_needed: &Mutex<Option<ViewerIdrNeededCallback>>,
        now: Instant,
    ) {
        if let Some(deadline) = self.post_flush_deadline
            && now >= deadline
        {
            self.post_flush_deadline = None;
            self.mark_idr_needed(needs_idr, on_idr_needed, now);
            return;
        }
        if !self.awaiting_idr {
            return;
        }
        let due = self.last_idr_cb_at.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= VIEWER_IDR_STALL_RETRY_INTERVAL
        });
        if due {
            needs_idr.store(true, Ordering::Release);
            if let Some(cb) = on_idr_needed.lock().ok().and_then(|g| g.clone()) {
                self.last_idr_cb_at = Some(now);
                cb();
            }
        }
    }
}

/// Records a successfully decoded frame and its encode+decode time, and pushes it atomically into
/// the latest-frame slot.
pub(crate) fn publish_decoded_frame(
    decoded: DecodedFrame,
    encode_time_us: u32,
    latest_slot: &AtomicLatestFrameSlot<DecodedFrame>,
    recycle_pool: Option<&FrameBufferPool>,
    counters: &SharedViewerCounters,
) {
    counters
        .last_encode_time_us
        .store(encode_time_us, Ordering::Relaxed);
    counters
        .last_decode_time_us
        .store(decoded.decode_time_us, Ordering::Relaxed);
    counters.decoded_frames.fetch_add(1, Ordering::Relaxed);
    if let Some(overwritten) = latest_slot.push(decoded) {
        counters
            .overwritten_decoded_frames
            .fetch_add(1, Ordering::Relaxed);
        if let Some(pool) = recycle_pool {
            pool.recycle(overwritten.data);
        }
    }
}

/// Computes the hardware preference sequence this in-place rebuild should try:
/// - the first hardware decoder rebuild keeps hardware passthrough, quickly self-healing transient
///   TDR / DPB corruption;
/// - if hardware decoders were already rebuilt in place repeatedly and still produced no valid
///   frame, it falls back to the software decoder first to avoid looping forever in a faulty
///   hardware MFT,
///   and if that codec format has no software implementation (such as HEVC) it finally retries a
///   hardware rebuild.
pub(crate) fn rebuild_hardware_preference_order(
    current_is_hardware: bool,
    consecutive_hw_rebuilds: u32,
) -> [bool; 2] {
    if current_is_hardware && consecutive_hw_rebuilds >= 1 {
        [false, true]
    } else if current_is_hardware {
        [true, false]
    } else {
        [false, false]
    }
}

/// Prewarms the decoder just rebuilt in place with the cached `VPS/SPS/PPS`, retrying the decode
/// immediately when the current packet itself is an IDR.
pub(crate) fn prime_rebuilt_decoder(
    decoder: &mut dyn VideoDecoder,
    codec: VideoCodecKind,
    param_cache: &ParameterSetCache,
    current_packet: &EncodedFrame,
    current_has_idr: bool,
) -> Option<DecodedFrame> {
    let param_prefix = param_cache.to_annex_b_parameter_sets(codec);
    if current_has_idr {
        let mut retry_payload = current_packet.payload.clone();
        let summary = ParameterSetCache::new().inspect_and_update(codec, &retry_payload);
        param_cache.ensure_parameter_sets_on_idr(codec, summary, &mut retry_payload);
        let retry_pkt = EncodedFrame {
            header: VideoFrameHeader {
                payload_len: retry_payload.len() as u32,
                ..current_packet.header
            },
            payload: retry_payload,
        };
        return decoder.decode(&retry_pkt).ok().flatten();
    }
    if !param_prefix.is_empty() {
        let ps_pkt = EncodedFrame {
            header: VideoFrameHeader::new(
                0,
                current_packet.header.capture_timestamp_us,
                current_packet.header.display_id,
                WireVideoCodec::from_domain(codec),
                FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
                param_prefix.len() as u32,
            ),
            payload: param_prefix,
        };
        let _ = decoder.decode(&ps_pkt);
    }
    None
}
