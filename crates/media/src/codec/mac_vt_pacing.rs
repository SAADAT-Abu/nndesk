//! macOS high refresh fractional frame rate monotonic phase frame decimator (preventing 144Hz ->
//! 72fps halving), VideoToolbox JIT 2ms second-frame delayed submit estimator,
//! and pure algorithm module for Metal area-average downscaling and cursor coordinate alignment (no
//! platform `cfg` gates, fully testable on all three platforms).
//!
//! @author kongweiguang

use nndesk_application::ports::media::CursorInfo;

/// Jitter tolerance (500 microseconds) at integer vblank multiple boundaries on high refresh
/// displays like 144Hz, avoiding dropping a whole vblank beat under a nominal `0.5~1.7us` margin.
pub const FRACTIONAL_PACER_JITTER_TOLERANCE_US: u64 = 500;

/// VideoToolbox async pipeline second-frame early submit lead (2,000 microseconds = 2ms):
/// the pending frame is taken from the latest single slot into the media engine only 2ms before the
/// first frame is about to finish, bringing queue staleness close to 0ms while keeping the hardware
/// fully loaded.
pub const VT_JIT_SECOND_FRAME_LEAD_US: u64 = 2_000;

/// Cap of a single cancellable wait for the JIT second-frame delayed submit (50,000 microseconds =
/// 50ms), so an abnormally long frame cannot stall the scheduling loop.
pub const VT_JIT_MAX_HOLD_US: u64 = 50_000;

/// Maximum valid sample threshold for the media engine single-frame service time EWMA (50,000
/// microseconds = 50ms), filtering out sleep or system stall outliers.
pub const VT_SVC_SAMPLE_MAX_US: u64 = 50_000;

/// Maximum per-dimension bilinear sampling grid order of the Metal area-average downscale compute
/// shader (`4x4` bilinear taps covering `8x8` source texels).
pub const METAL_AREA_SCALE_MAX_GRID_TAPS: i32 = 4;

/// Decides whether the target capture frame rate at the given physical refresh rate falls into the
/// ScreenCaptureKit fractional frame rate halving blind spot:
///
/// Design: when `display_hz / 2 < target_fps < display_hz` (e.g. a 144Hz display requesting
/// 90/100/120fps),
/// SCK's `minimumFrameInterval = 1 / target_fps` lies between 1 and 2 physical vblanks, so every
/// callback misses the first
/// vblank and slips to the 2nd, halving the frame rate and locking it at `72fps`; in that case SCK
/// should be set to `kCMTimeZero` for native refresh rate capture,
/// leaving `FractionalFramePacer` to decimate frames by exact rational monotonic phase
/// accumulation.
pub const fn needs_fractional_capture_pacing(target_fps: u16, display_hz: u16) -> bool {
    display_hz > 0 && target_fps > (display_hz / 2) && target_fps < display_hz
}

/// Fractional frame rate monotonic phase accumulating decimator with zero floating point error
/// (Bresenham rational remainder accumulation).
///
/// Design constraints and trade-offs:
/// - uses an integer step of `1_000_000 / fps` plus exact remainder carry of `1_000_000 % fps`, so
///   the accumulated phase drift over hours of running is strictly `0us`;
/// - a `500us` jitter tolerance accommodates the 144Hz scan period and microsecond-level GCD queue
///   wakeup jitter;
/// - after the screen stays still longer than one frame interval the phase reference is re-anchored
///   automatically, preventing a burst of backlogged frames the moment it resumes.
#[derive(Clone, Debug)]
pub struct FractionalFramePacer {
    target_fps: u16,
    display_hz: u16,
    force_active: bool,
    next_due_us: u64,
    phase_rem: u64,
    initialized: bool,
}

impl FractionalFramePacer {
    /// Creates a decimator from the target frame rate and display physical refresh rate (phase
    /// filtering activates automatically only inside the fractional halving range).
    pub const fn new(target_fps: u16, display_hz: u16) -> Self {
        Self {
            target_fps: if target_fps == 0 { 60 } else { target_fps },
            display_hz,
            force_active: false,
            next_due_us: 0,
            phase_rem: 0,
            initialized: false,
        }
    }

    /// Creates a decimator with phase pacing forced on (as the software pacing fallback when
    /// `SCStream.updateConfiguration` fails).
    pub const fn new_forced(target_fps: u16) -> Self {
        let mut pacer = Self::new(target_fps, 0);
        pacer.force_active = true;
        pacer
    }

    /// Returns whether upper-layer phase accumulating decimation is currently enabled (when `true`
    /// the underlying `SCStream` should set `minimumFrameInterval = kCMTimeZero`).
    pub const fn is_fractional_active(&self) -> bool {
        self.force_active || needs_fractional_capture_pacing(self.target_fps, self.display_hz)
    }

    /// Updates the target frame rate and display refresh rate dynamically; resets the phase anchor
    /// when the parameters materially change.
    pub fn reconfigure(&mut self, target_fps: u16, display_hz: u16) {
        let clamped_fps = target_fps.max(1);
        if self.target_fps != clamped_fps || self.display_hz != display_hz {
            self.target_fps = clamped_fps;
            self.display_hz = display_hz;
            self.reset_phase();
        }
    }

    /// Explicitly toggles the forced software decimation mode (as fallback pacing control when
    /// dynamically reconfiguring the underlying SCK frame interval fails).
    pub fn set_force_active(&mut self, force: bool) {
        if self.force_active != force {
            self.force_active = force;
            self.reset_phase();
        }
    }

    /// Clears the phase accumulation state, so the next frame is let through immediately and a new
    /// pacing origin is established.
    pub fn reset_phase(&mut self) {
        self.next_due_us = 0;
        self.phase_rem = 0;
        self.initialized = false;
    }

    /// Decides whether a capture frame arriving at monotonic timestamp `arrival_us` should be let
    /// through into the encode pipeline.
    pub fn should_accept(&mut self, arrival_us: u64) -> bool {
        if !self.is_fractional_active() {
            return true;
        }
        let fps = u64::from(self.target_fps.max(1));
        let base_step_us = 1_000_000 / fps;
        let rem_step = 1_000_000 % fps;

        if self.initialized
            && arrival_us.saturating_add(FRACTIONAL_PACER_JITTER_TOLERANCE_US) < self.next_due_us
        {
            return false;
        }

        if !self.initialized || arrival_us > self.next_due_us.saturating_add(base_step_us) {
            self.initialized = true;
            self.phase_rem = rem_step;
            self.next_due_us = arrival_us.saturating_add(base_step_us);
        } else {
            self.phase_rem += rem_step;
            let carry = if self.phase_rem >= fps {
                self.phase_rem -= fps;
                1
            } else {
                0
            };
            self.next_due_us = self.next_due_us.saturating_add(base_step_us + carry);
        }
        true
    }
}

/// Verdict on when the VideoToolbox async encode thread submits the single-slot pending frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitSubmitDecision {
    /// The media engine is idle or already inside the `lead_us` (default 2ms) window before the
    /// previous frame finishes, so the latest frame is taken and encoded immediately.
    SubmitNow,
    /// The previous frame is still being hardware encoded and more than `lead_us` from its expected
    /// completion, so a cancellable wait of `wait_us` microseconds runs on the dedicated encode
    /// thread.
    Hold { wait_us: u64 },
    /// VideoToolbox already has 2 frames in flight (`in_flight >= 2`), so new frames keep
    /// overwriting the external latest single slot in place.
    EngineFull,
}

/// Final submit action of the macOS zero-copy encode thread after combining backpressure and urgent
/// IDRs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacZeroCopySubmitAction {
    /// Takes the latest frame from the single-slot mailbox immediately and submits it for hardware
    /// encoding.
    SubmitNow,
    /// Holds off submitting and waits on the condition variable for the given microseconds (woken
    /// instantly by a new frame/completion callback/forced IDR).
    WaitUs(u64),
}

/// Decides when the macOS zero-copy encode thread submits while a pending frame exists:
/// - urgent IDRs (an explicit `RequestIdr`, a session reset, or the encoder still having an unmet
///   keyframe request) are **never blocked by downstream backpressure**,
///   and are submitted immediately whenever the hardware engine is not full (`in_flight < 2`),
///   preventing deadlock with backpressure when packet loss breaks the chain and asks for an IDR;
/// - only ordinary P frames wait `2_000us` when `is_backpressured == true`, letting the single-slot
///   mailbox keep overwriting the latest frame in place and `CFRelease` old frames immediately.
pub const fn decide_mac_zero_copy_submit(
    is_backpressured: bool,
    urgent_idr: bool,
    jit: JitSubmitDecision,
) -> MacZeroCopySubmitAction {
    if urgent_idr {
        return match jit {
            JitSubmitDecision::EngineFull => MacZeroCopySubmitAction::WaitUs(25_000),
            JitSubmitDecision::SubmitNow | JitSubmitDecision::Hold { .. } => {
                MacZeroCopySubmitAction::SubmitNow
            }
        };
    }
    if is_backpressured {
        return MacZeroCopySubmitAction::WaitUs(2_000);
    }
    match jit {
        JitSubmitDecision::SubmitNow => MacZeroCopySubmitAction::SubmitNow,
        JitSubmitDecision::Hold { wait_us } => MacZeroCopySubmitAction::WaitUs(wait_us),
        JitSubmitDecision::EngineFull => MacZeroCopySubmitAction::WaitUs(25_000),
    }
}

/// VideoToolbox hardware media engine service time EWMA estimator and JIT 2ms second-frame delayed
/// submit scheduler.
///
/// Design: the Apple Silicon media engine encodes one frame at a time serially; if the second frame
/// is pushed into the VT internal queue right as the first frame is submitted,
/// the second frame waits idle inside VT for about one full encode cycle (~10ms for 4K HEVC), and
/// newer captured pictures cannot replace it meanwhile.
/// Keeping the second frame in our overwritable single slot until `2_000us` before the first
/// frame's expected completion keeps the hardware engine fed without gaps,
/// while letting new capture frames arriving in the wait window replace the old one at any time
/// (with the old `IOSurface` `CFRelease`d immediately), cutting end-to-end staleness by ~9ms.
#[derive(Clone, Debug)]
pub struct JitEncodeScheduler {
    in_flight: u8,
    lead_us: u64,
    last_submit_us: u64,
    last_done_us: u64,
    svc_est_us: u64,
}

impl Default for JitEncodeScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl JitEncodeScheduler {
    /// Creates the JIT encode scheduler with the default `2_000us` (2ms) lead.
    pub const fn new() -> Self {
        Self::with_lead_us(VT_JIT_SECOND_FRAME_LEAD_US)
    }

    /// Creates the scheduler with a custom lead (microseconds, `0` disables the delay and submits
    /// the second frame immediately).
    pub const fn with_lead_us(lead_us: u64) -> Self {
        Self {
            in_flight: 0,
            lead_us,
            last_submit_us: 0,
            last_done_us: 0,
            svc_est_us: 0,
        }
    }

    /// Returns the number of frames currently in flight inside VideoToolbox (steady state range
    /// `0..=2`).
    pub const fn in_flight(&self) -> u8 {
        self.in_flight
    }

    /// Returns the current media engine service time EWMA estimate for ordinary P frames
    /// (microseconds).
    pub const fn svc_est_us(&self) -> u64 {
        self.svc_est_us
    }

    /// Evaluates at monotonic microsecond timestamp `now_us` whether the pending frame in the
    /// external latest single slot should be submitted to VideoToolbox immediately.
    pub const fn poll_submission(&self, now_us: u64) -> JitSubmitDecision {
        if self.in_flight >= 2 {
            return JitSubmitDecision::EngineFull;
        }
        if self.in_flight == 1 && self.lead_us > 0 && self.svc_est_us > self.lead_us {
            let engine_start_us = if self.last_submit_us > self.last_done_us {
                self.last_submit_us
            } else {
                self.last_done_us
            };
            let due_us = engine_start_us
                .saturating_add(self.svc_est_us)
                .saturating_sub(self.lead_us);
            if now_us < due_us {
                let wait_us = due_us - now_us;
                let bounded = if wait_us > VT_JIT_MAX_HOLD_US {
                    VT_JIT_MAX_HOLD_US
                } else {
                    wait_us
                };
                return JitSubmitDecision::Hold { wait_us: bounded };
            }
        }
        JitSubmitDecision::SubmitNow
    }

    /// Records that a frame was successfully pushed into the hardware queue through
    /// `VTCompressionSessionEncodeFrame` at `submit_us`.
    pub fn on_submitted(&mut self, submit_us: u64) {
        self.in_flight = self.in_flight.saturating_add(1);
        self.last_submit_us = submit_us;
    }

    /// Rolls back the in-flight count when `VTCompressionSessionEncodeFrame` returns an error
    /// synchronously without queuing.
    pub fn on_submit_failed(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    /// Updates the in-flight count and engine service time EWMA (4/5 history weight + 1/5 new
    /// sample) when the VideoToolbox output callback fires.
    ///
    /// Constraint: explicitly requested IDR keyframes are much larger and slower than steady state
    /// P frames, so they are not folded into `svc_est_us` to avoid overestimating ordinary frame
    /// service time.
    pub fn on_completed(
        &mut self,
        submit_us: u64,
        done_us: u64,
        valid_output: bool,
        was_keyframe_request: bool,
    ) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let start_us = submit_us.max(self.last_done_us);
        let svc_us = done_us.saturating_sub(start_us);
        if valid_output && !was_keyframe_request && svc_us > 0 && svc_us < VT_SVC_SAMPLE_MAX_US {
            self.svc_est_us = if self.svc_est_us == 0 {
                svc_us
            } else {
                (self.svc_est_us.saturating_mul(4).saturating_add(svc_us)) / 5
            };
        }
        self.last_done_us = done_us;
    }

    /// Clears the in-flight count and historical timestamps when the session is rebuilt or stopped.
    pub fn reset(&mut self) {
        self.in_flight = 0;
        self.last_submit_us = 0;
        self.last_done_us = 0;
        self.svc_est_us = 0;
    }
}

/// Resolves the proportional downscale target size from the source screen's physical pixel size
/// `(src_width, src_height)` and the requested output cap `(limit_width, limit_height)`:
/// - returns `None` when the cap is `0`, the source size is `< 2`, or the cap aligned to a positive
///   even number already covers the source size, taking native 1:1 capture so the screen can later
///   raise its physical resolution dynamically;
/// - when any dimension needs shrinking, it is inscribed strictly by the source screen's physical
///   aspect ratio and aligned to positive even numbers, fixing the non-proportional
///   `3456x2234 -> 3456x2160` squashing at the root.
pub const fn resolve_downscale_dimensions(
    src_width: u32,
    src_height: u32,
    limit_width: u32,
    limit_height: u32,
) -> Option<(u32, u32)> {
    let even_src_w = src_width & !1;
    let even_src_h = src_height & !1;
    let even_lim_w = limit_width & !1;
    let even_lim_h = limit_height & !1;
    if even_src_w < 2 || even_src_h < 2 || even_lim_w < 2 || even_lim_h < 2 {
        return None;
    }
    if even_lim_w >= even_src_w && even_lim_h >= even_src_h {
        return None;
    }
    let sw = src_width as u128;
    let sh = src_height as u128;
    let lw = even_lim_w as u128;
    let lh = even_lim_h as u128;
    let (raw_w, raw_h) = if lw * sh <= lh * sw {
        let h = ((sh * lw + sw / 2) / sw) as u32;
        (even_lim_w, h)
    } else {
        let w = ((sw * lh + sh / 2) / sh) as u32;
        (w, even_lim_h)
    };
    let out_w = clamp_even_dim(raw_w, even_lim_w);
    let out_h = clamp_even_dim(raw_h, even_lim_h);
    if out_w >= even_src_w && out_h >= even_src_h {
        None
    } else {
        Some((out_w, out_h))
    }
}

/// Clamps a size to `[2, max_even]` in a `const fn` and aligns it down to a positive even number.
const fn clamp_even_dim(raw: u32, max_even: u32) -> u32 {
    let capped = (if raw > max_even { max_even } else { raw }) & !1;
    if capped < 2 { 2 } else { capped }
}

/// Computes the real effective output size of the current frame after optional Metal area-average
/// downscaling, keeping the 144Hz decimation skipped-beat `pending_cursor` and the output frame
/// `aligned_cursor` in the same coordinate system.
pub const fn resolve_effective_frame_dimensions(
    frame_width: u32,
    frame_height: u32,
    desired_limit: Option<(u32, u32)>,
    can_metal_downscale: bool,
) -> (u32, u32) {
    if !can_metal_downscale {
        return (frame_width, frame_height);
    }
    match desired_limit {
        Some((lim_w, lim_h)) => {
            match resolve_downscale_dimensions(frame_width, frame_height, lim_w, lim_h) {
                Some((dst_w, dst_h))
                    if should_use_metal_area_downscaler(
                        frame_width,
                        frame_height,
                        dst_w,
                        dst_h,
                    ) =>
                {
                    (dst_w, dst_h)
                }
                _ => (frame_width, frame_height),
            }
        }
        None => (frame_width, frame_height),
    }
}

/// Decides whether to enable the Metal GPU two-plane area-average downscaler:
/// enabled only when the target size is a legal positive even size and some dimension is strictly
/// smaller than the source physical capture size, avoiding SCK's built-in bilinear scaling blurring
/// and aliasing Retina text.
pub const fn should_use_metal_area_downscaler(
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> bool {
    src_width > 0
        && src_height > 0
        && dst_width >= 2
        && dst_height >= 2
        && dst_width.is_multiple_of(2)
        && dst_height.is_multiple_of(2)
        && dst_width <= src_width
        && dst_height <= src_height
        && (dst_width < src_width || dst_height < src_height)
}

/// Computes the per-dimension bilinear sampling grid order of the Metal area-average compute shader
/// `n = clamp(ceil(ratio / 2), 1, 4)`:
/// each hardware bilinear sample naturally mixes `2x2` adjacent source texels, so an `n x n` grid
/// fully covers a `(2n) x (2n)` source area.
pub const fn compute_metal_area_grid_taps(src_width: u32, dst_width: u32) -> i32 {
    if src_width == 0 || dst_width == 0 {
        return 1;
    }
    let denom = (dst_width as u64).saturating_mul(2);
    let raw = (src_width as u64).div_ceil(denom);
    if raw <= 1 {
        1
    } else if raw >= METAL_AREA_SCALE_MAX_GRID_TAPS as u64 {
        METAL_AREA_SCALE_MAX_GRID_TAPS
    } else {
        raw as i32
    }
}

/// Converts cursor coordinates synchronously by the ratio from the source capture frame size
/// `(src_width, src_height)` to the scaled output frame size `(dst_width, dst_height)`:
///
/// Constraint: when the source coordinate falls within the on-screen legal range
/// `[0, src_dim - 1]`, the rounded result is clamped strictly to `[0, dst_dim - 1]`,
/// preventing the rightmost/bottom edge pixels from rounding half up past `dst_dim` and making the
/// controller's local overlay cursor misplaced or flicker.
pub const fn scale_cursor_position(
    x: i32,
    y: i32,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> (i32, i32) {
    if src_width == 0
        || src_height == 0
        || dst_width == 0
        || dst_height == 0
        || (src_width == dst_width && src_height == dst_height)
    {
        return (x, y);
    }
    (
        scale_single_axis(x, src_width, dst_width),
        scale_single_axis(y, src_height, dst_height),
    )
}

/// Single-axis integer rounding ratio conversion that keeps the on-screen right/bottom bounds from
/// overflowing.
const fn scale_single_axis(coord: i32, src_extent: u32, dst_extent: u32) -> i32 {
    let src = src_extent as i64;
    let dst = dst_extent as i64;
    let c = coord as i64;
    let half = src / 2;
    let scaled = if c >= 0 {
        (c * dst + half) / src
    } else {
        (c * dst - half) / src
    };
    if coord >= 0 && (coord as u32) < src_extent {
        let max_valid = dst - 1;
        if scaled > max_valid {
            max_valid as i32
        } else {
            scaled as i32
        }
    } else if scaled < i32::MIN as i64 {
        i32::MIN
    } else if scaled > i32::MAX as i64 {
        i32::MAX
    } else {
        scaled as i32
    }
}

/// When Metal area-average downscaling is enabled, aligns `CursorInfo` coordinates proportionally
/// to the output resolution, keeping the visibility and cursor shape payload unchanged.
pub fn scale_cursor_info_for_frame(
    mut cursor: CursorInfo,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> CursorInfo {
    let (sx, sy) = scale_cursor_position(
        cursor.x, cursor.y, src_width, src_height, dst_width, dst_height,
    );
    cursor.x = sx;
    cursor.y = sy;
    cursor
}
