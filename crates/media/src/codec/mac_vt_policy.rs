//! macOS VideoToolbox codec cross-platform pure policy module (no platform `cfg` gates, fully unit
//! testable on all three platforms):
//! encapsulates the low-latency rate control enable matrix (only H.264 at `<= 2560x1600`, fully
//! removing the ~24ms Apple Silicon 4K HEVC bottleneck),
//! the H.264 Level 5.2 macroblock rate frame rate cap, the `0.5s` window `1.35x` burst margin
//! `DataRateLimits`,
//! SDR BT.709 / HDR10 BT.2020-PQ VUI color mapping and the `-12903` sleep recovery state machine,
//! and re-exports the 144Hz decimation, JIT and cursor scaling pure functions.
//!
//! @author kongweiguang

#[path = "mac_vt_pacing.rs"]
mod mac_vt_pacing;

use std::time::{Duration, Instant};

use nndesk_domain::{ColorDepth, VideoCodecKind};

pub use mac_vt_pacing::{
    FRACTIONAL_PACER_JITTER_TOLERANCE_US, FractionalFramePacer, JitEncodeScheduler,
    JitSubmitDecision, METAL_AREA_SCALE_MAX_GRID_TAPS, MacZeroCopySubmitAction, VT_JIT_MAX_HOLD_US,
    VT_JIT_SECOND_FRAME_LEAD_US, VT_SVC_SAMPLE_MAX_US, compute_metal_area_grid_taps,
    decide_mac_zero_copy_submit, needs_fractional_capture_pacing, resolve_downscale_dimensions,
    resolve_effective_frame_dimensions, scale_cursor_info_for_frame, scale_cursor_position,
    should_use_metal_area_downscaler,
};

/// H.264 Level 5.2 spec maximum macroblock processing rate (ITU-T H.264 Table A-1 `MaxMBPS`).
pub const H264_LEVEL_5_2_MAX_MBPS: u64 = 2_073_600;

/// Maximum total pixel count allowed to enable VideoToolbox `EnableLowLatencyRateControl`
/// (`2560 * 1600 = 4,096,000`).
pub const VT_LOW_LATENCY_MAX_PIXELS: u64 = 2560 * 1600;

/// Sliding time window of `kVTCompressionPropertyKey_DataRateLimits` in standard real-time mode
/// (`0.5` seconds).
pub const VT_DATA_RATE_WINDOW_SECONDS: f64 = 0.5;

/// Burst multiplier percentage of `DataRateLimits` relative to the average bitrate in standard
/// real-time mode (`135%` = `1.35x`).
pub const VT_DATA_RATE_BURST_PERCENT: i64 = 135;

/// Session invalidation error code VideoToolbox returns on macOS sleep/wake or GPU reset
/// (`kVTInvalidSessionErr`).
pub const VT_INVALID_SESSION_ERR: i32 = -12903;

/// Minimum throttle interval for requesting IDRs upstream on decode errors, avoiding IDR storms
/// during packet loss jitter.
pub const VT_IDR_THROTTLE_WINDOW: Duration = Duration::from_millis(250);

/// `VTDecompressionSession` is forcibly rebuilt once consecutive decode failures reach this
/// threshold.
pub const VT_RECREATE_ERROR_THRESHOLD: u32 = 3;

/// Decides whether to try enabling VideoToolbox `EnableLowLatencyRateControl`:
///
/// Root-cause fix (2.4x speedup for Apple Silicon 4K HEVC):
/// - on Apple Silicon, enabling `EnableLowLatencyRateControl` for HEVC (or 4K H.264 `> 2560x1600`)
///   degrades to ~24ms per frame;
/// - low-latency rate control is now enabled **only for H.264 with a positive valid total pixel
///   count `width * height <= 2560 * 1600`**;
/// - full-resolution HEVC uses the standard real-time async pipeline instead (`RealTime = true`,
///   `AllowFrameReordering = false`,
///   `PrioritizeEncodingSpeedOverQuality = true`, `"ThroughputMode" = 5`), cutting 4K HEVC
///   per-frame time to ~10ms.
pub const fn should_try_low_latency(codec: VideoCodecKind, width: u32, height: u32) -> bool {
    if !matches!(codec, VideoCodecKind::H264) || width == 0 || height == 0 {
        return false;
    }
    let pixels = (width as u64).saturating_mul(height as u64);
    pixels <= VT_LOW_LATENCY_MAX_PIXELS
}

/// Decides whether `VTCompressionSessionCompleteFrames` must be called right after a
/// `VTCompressionSessionEncodeFrame` submit to flush frame by frame:
/// - H.264 without `EnableLowLatencyRateControl` (such as 4K H.264 or a low-latency creation
///   fallback) needs a per-frame Complete to remove the internal ~3 frame retention;
/// - HEVC under `RealTime + AllowFrameReordering = false` naturally has no 3-frame buffer, so it
///   keeps the async pipeline (`in_flight <= 2`) for maximum throughput.
pub const fn should_flush_each_frame(codec: VideoCodecKind, low_latency_active: bool) -> bool {
    !low_latency_active && matches!(codec, VideoCodecKind::H264)
}

/// Caps `ExpectedFrameRate` by the H.264 Level 5.2 maximum macroblock rate (`MaxMBPS = 2_073_600`):
/// avoiding the session refusing the config or dropping frames when a frame rate above the Level
/// 5.2 cap is passed to VideoToolbox in 4K120 / 5K60 scenarios;
/// HEVC and illegal sizes (zero width or height) keep the original target frame rate.
pub const fn cap_expected_fps(codec: VideoCodecKind, width: u32, height: u32, fps: u16) -> u16 {
    if !matches!(codec, VideoCodecKind::H264) || width == 0 || height == 0 || fps == 0 {
        return fps;
    }
    let mb_w = (width as u64).div_ceil(16);
    let mb_h = (height as u64).div_ceil(16);
    let mb_per_frame = mb_w.saturating_mul(mb_h);
    if mb_per_frame == 0 {
        return fps;
    }
    let level_limit = H264_LEVEL_5_2_MAX_MBPS / mb_per_frame;
    let clamped_limit = if level_limit == 0 {
        1
    } else if level_limit > u16::MAX as u64 {
        u16::MAX
    } else {
        level_limit as u16
    };
    if fps < clamped_limit {
        fps
    } else {
        clamped_limit
    }
}

/// Decides whether to configure the sliding byte window `kVTCompressionPropertyKey_DataRateLimits`
/// for the encode session:
/// `DataRateLimits` is disabled in low-latency mode; in standard real-time mode a `0.5s` window
/// `1.35x` burst cap is enabled, damping single-frame spikes while preventing dropped frames when
/// scrolling.
pub const fn should_apply_data_rate_limits(low_latency: bool) -> bool {
    !low_latency
}

/// The VideoToolbox `DataRateLimits` pair `[window_bytes, window_seconds]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VtDataRateLimit {
    /// Maximum bytes allowed to be output within the window (at least `1`).
    pub window_bytes: i64,
    /// Seconds of the sliding statistics window (`0.5` seconds in the standard config).
    pub window_seconds: f64,
}

/// Computes the `DataRateLimits` parameters for a `0.5s` window with `1.35x` burst margin:
///
/// Root-cause fix: the old implementation used a hard `1.0s / 1.0x` cap with zero burst margin, so
/// scrolling high-texture code or sudden frames hit the ceiling and were dropped by VT, reporting
/// `kVTEncodeInfo_FrameDropped`; after upgrading to a `0.5s` window at `1.35x`
/// (`kbps * 1000 * 135 / 1600` bytes),
/// local bursts get 35% momentary headroom that eliminates false drops, while single-frame IDR
/// peaks are tightened at the half-second scale.
pub const fn compute_data_rate_limit(bitrate_kbps: u32) -> VtDataRateLimit {
    let window_bytes = ((bitrate_kbps as i64) * 1000 * VT_DATA_RATE_BURST_PERCENT) / 1600;
    VtDataRateLimit {
        window_bytes: if window_bytes <= 0 { 1 } else { window_bytes },
        window_seconds: VT_DATA_RATE_WINDOW_SECONDS,
    }
}

/// Returns the equivalent per-second byte cap including the `1.35x` burst margin (strictly
/// consistent with the `0.5s` window rate of `compute_data_rate_limit`, at least `1`).
pub const fn data_rate_limit_bytes_per_sec(bitrate_kbps: u32) -> i64 {
    let bps = ((bitrate_kbps as i64) * 1000 * VT_DATA_RATE_BURST_PERCENT) / 800;
    if bps <= 0 { 1 } else { bps }
}

/// VideoToolbox VUI color primaries enum (matching `kCVImageBufferColorPrimaries_*`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtColorPrimaries {
    ItuR709,
    SmpteC,
    ItuR2020,
}

/// VideoToolbox VUI transfer function enum (matching `kCVImageBufferTransferFunction_*`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtTransferFunction {
    ItuR709,
    SmpteSt2084Pq,
}

/// VideoToolbox VUI YCbCr conversion matrix enum (matching `kCVImageBufferYCbCrMatrix_*`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtYCbCrMatrix {
    ItuR709,
    ItuR601,
    ItuR2020,
}

/// The complete color config triple the encoder writes into the bitstream VUI.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VtColorimetry {
    pub primaries: VtColorPrimaries,
    pub transfer: VtTransferFunction,
    pub matrix: VtYCbCrMatrix,
    pub is_hdr10: bool,
}

impl VtColorimetry {
    /// Standard desktop SDR BT.709 config (Rec.709 primaries / transfer function / matrix).
    pub const fn sdr_bt709() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR709,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR709,
            is_hdr10: false,
        }
    }

    /// 10-bit HDR10 BT.2020-PQ config (Rec.2020 primaries and matrix + SMPTE ST.2084 PQ).
    pub const fn hdr10_bt2020_pq() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::SmpteSt2084Pq,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: true,
        }
    }

    /// Legacy compatible BT.601 SDR config.
    pub const fn sdr_bt601() -> Self {
        Self {
            primaries: VtColorPrimaries::SmpteC,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR601,
            is_hdr10: false,
        }
    }

    /// Wide gamut BT.2020 SDR config (BT.2020 primaries and matrix + BT.709 gamma transfer).
    pub const fn sdr_bt2020() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: false,
        }
    }
}

/// Chooses the VideoToolbox VUI color config by codec and bit depth:
/// only HEVC 10-bit outputs HDR10 BT.2020-PQ (H.264 does not support 10-bit in VideoToolbox);
/// everything else uses SDR BT.709.
pub const fn select_vt_colorimetry(
    codec: VideoCodecKind,
    color_depth: ColorDepth,
) -> VtColorimetry {
    match (codec, color_depth) {
        (VideoCodecKind::Hevc, ColorDepth::Bit10) => VtColorimetry::hdr10_bt2020_pq(),
        _ => VtColorimetry::sdr_bt709(),
    }
}

/// Decode error recovery action instruction, for `MacVtDecoder` to rebuild the session and request
/// keyframes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtDecodeRecoveryAction {
    /// Whether `VTDecompressionSession` must be destroyed and rebuilt immediately (on `-12903` or
    /// consecutive errors over the threshold).
    pub should_recreate_session: bool,
    /// Whether this time passed the 250ms throttle window, allowing a new IDR request upstream.
    pub should_request_idr: bool,
}

/// Decoder state machine for `kVTInvalidSessionErr (-12903)` sleep recovery, consecutive error
/// rebuilds and 250ms IDR throttling.
#[derive(Clone, Debug)]
pub struct VtDecodeRecoveryState {
    awaiting_idr: bool,
    consecutive_errors: u32,
    last_idr_request: Option<Instant>,
    idr_throttle: Duration,
    recreate_threshold: u32,
    session_recreate_count: u64,
}

impl Default for VtDecodeRecoveryState {
    fn default() -> Self {
        Self::new()
    }
}

impl VtDecodeRecoveryState {
    /// Creates the state machine with default production parameters (250ms IDR throttle, rebuild
    /// after 3 consecutive decode failures).
    pub fn new() -> Self {
        Self::with_policy(VT_IDR_THROTTLE_WINDOW, VT_RECREATE_ERROR_THRESHOLD)
    }

    /// Creates the state machine with a custom throttle window and rebuild threshold (for
    /// deterministic boundary unit tests).
    pub fn with_policy(idr_throttle: Duration, recreate_threshold: u32) -> Self {
        Self {
            awaiting_idr: false,
            consecutive_errors: 0,
            last_idr_request: None,
            idr_throttle,
            recreate_threshold: recreate_threshold.max(1),
            session_recreate_count: 0,
        }
    }

    /// Returns whether it is currently dropping non-keyframes and waiting for the next IDR to
    /// recover.
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Returns the current consecutive decode error count.
    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    /// Returns the total number of session rebuilds triggered since creation/reset.
    pub fn session_recreate_count(&self) -> u64 {
        self.session_recreate_count
    }

    /// Decides under the 250ms throttle window whether an IDR request may be sent this time.
    pub fn try_request_idr(&mut self, now: Instant) -> bool {
        let allowed = match self.last_idr_request {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.idr_throttle,
        };
        if allowed {
            self.last_idr_request = Some(now);
        }
        allowed
    }

    /// Checks whether a frame should be accepted before sending it into the decoder:
    /// in the waiting-for-IDR recovery state only an IDR is let through, leaving the waiting state;
    /// non-IDR frames are skipped and an IDR requested under the 250ms throttle.
    /// Returns `(accept_frame, should_request_idr)`.
    pub fn gate_incoming_frame(&mut self, is_idr: bool, now: Instant) -> (bool, bool) {
        if !self.awaiting_idr {
            return (true, false);
        }
        if is_idr {
            self.awaiting_idr = false;
            self.consecutive_errors = 0;
            return (true, false);
        }
        (false, self.try_request_idr(now))
    }

    /// Records one VideoToolbox decode returning a non-zero `OSStatus`:
    /// - enters the `awaiting_idr` state immediately so later P frames do not corrupt the picture;
    /// - if the error code is `kVTInvalidSessionErr (-12903)` or consecutive errors reach the
    ///   threshold, it instructs an immediate decode session rebuild and clears the error count;
    /// - it also decides under the 250ms throttle window whether to request an IDR upstream.
    pub fn on_decode_error(&mut self, os_status: i32, now: Instant) -> VtDecodeRecoveryAction {
        self.awaiting_idr = true;
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);

        let should_recreate_session = os_status == VT_INVALID_SESSION_ERR
            || self.consecutive_errors >= self.recreate_threshold;
        if should_recreate_session {
            self.consecutive_errors = 0;
            self.session_recreate_count = self.session_recreate_count.saturating_add(1);
        }

        let should_request_idr = self.try_request_idr(now);
        VtDecodeRecoveryAction {
            should_recreate_session,
            should_request_idr,
        }
    }

    /// Records one successful decode, clearing the consecutive error count.
    pub fn on_decode_success(&mut self) {
        self.consecutive_errors = 0;
    }

    /// Clears the recovery state machine (for `flush()`, display switches or reconnects).
    pub fn reset(&mut self) {
        self.awaiting_idr = false;
        self.consecutive_errors = 0;
        self.last_idr_request = None;
    }
}

/// VideoToolbox single-frame in-flight encode sequence gate and timeout rebuild state machine:
/// assigns a monotonic non-zero `encode_seq` to each submit, and after a 1s callback timeout
/// immediately clears the in-flight expectation and sets the rebuild flag,
/// fully preventing late old frame callbacks from polluting state or wrongly waking the next
/// frame's `encode()`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtEncodeSeqGate {
    next_seq: usize,
    in_flight_seq: Option<usize>,
    needs_session_rebuild: bool,
}

impl VtEncodeSeqGate {
    /// Creates the initial encode sequence gate.
    pub const fn new() -> Self {
        Self {
            next_seq: 0,
            in_flight_seq: None,
            needs_session_rebuild: false,
        }
    }

    /// Assigns a monotonic non-zero `encode_seq` to a newly submitted frame and registers it as the
    /// only expected in-flight sequence.
    pub fn begin_frame(&mut self) -> usize {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        self.in_flight_seq = Some(self.next_seq);
        self.next_seq
    }

    /// Checks whether the `callback_seq` carried by the output callback exactly matches the current
    /// in-flight frame:
    /// on a match it consumes that in-flight state and returns `true`; late old frames or no
    /// in-flight frame return `false` and are silently dropped.
    pub fn accept_callback(&mut self, callback_seq: usize) -> bool {
        if callback_seq == 0 || self.in_flight_seq != Some(callback_seq) {
            return false;
        }
        self.in_flight_seq = None;
        true
    }

    /// Called on an encode wait timeout: voids the current expected in-flight sequence and marks
    /// that the encode session must be rebuilt.
    pub fn on_timeout(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = true;
    }

    /// Queries whether the session became invalid on timeout and must be rebuilt before the next
    /// encode.
    pub const fn needs_session_rebuild(&self) -> bool {
        self.needs_session_rebuild
    }

    /// Called after the session rebuild finishes: clears the in-flight expectation and resets the
    /// rebuild flag, while keeping `next_seq` monotonically increasing without rolling back.
    pub fn mark_session_rebuilt(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = false;
    }
}
