//! Windows native DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1` / `IDXGIOutput1`)
//! screen capturer:
//! supports multiple displays and IddCx virtual display switching, pure VRAM zero-copy on the same
//! LUID and fast staging upload across physical GPU LUIDs,
//! actively yielding `5ms` outside the lock on `WAIT_TIMEOUT` to prevent starving the hardware
//! encode thread, an initial still snapshot fallback for the first frame, and RAII frame release
//! against leaks.
//!
//! @author kongweiguang

use std::{
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DirtyRect, DisplayInfo, PixelFormat,
        ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use tracing::{debug, info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
            ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            },
            CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
            IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        hdr_policy::should_mark_hdr_tonemap_unavailable,
        rotation::{DisplayRotation, resolve_dxgi_rotation, rotate_bgra_cpu, rotated_dimensions},
        win_desktop_wake::{
            is_current_process_system_privilege, is_deterministic_dxgi_unsupported_hresult,
            is_transient_dxgi_capture_hresult, should_trigger_wake_pulse,
            startup_capture_retry_budget, sync_current_thread_to_input_desktop,
            wake_windows_display,
        },
        win_dxgi_bridge::{
            CrossAdapterTextureBridge, DxgiDuplicateFailure, StagingTextureCache,
            capture_gdi_desktop_snapshot_bgra, duplicate_output_bgra_only,
            duplicate_output_prefer_v5, readback_desktop_via_staging,
            upload_bgra_frame_to_d3d11_texture,
        },
        win_dxgi_enum::utf16_null_terminated,
        win_dxgi_enum::{collect_output_bindings, now_unix_micros},
        win_dxgi_gpu::{
            DxgiMetadataExtractor, GpuCaptureOutcome, GpuCapturedFrame, GpuCopyTextureCache,
            create_adapter_d3d11_device, device_matches_adapter,
        },
        win_dxgi_hdr::{DxgiHdrToSdrConverter, HdrTonemapError, mark_hdr_tonemap_unavailable},
        win_dxgi_rotate::DxgiRotationConverter,
    },
    frame_pool::FrameBufferPool,
};

pub use crate::capture::win_dxgi_enum::enumerate_dxgi_displays;
pub use crate::capture::win_dxgi_gpu::{
    GpuCaptureOutcome as DxgiGpuCaptureOutcome, GpuCapturedFrame as DxgiGpuCapturedFrame,
};

/// Sleep time actively yielded after leaving the duplication scope when `AcquireNextFrame` returns
/// `DXGI_ERROR_WAIT_TIMEOUT` (2ms);
/// together with the media thread's 1ms high-precision timer it removes high-frequency spinning
/// that grabs the D3D11 lock and starves the hardware encode thread, while shortening the first
/// frame response on a still/motion switch to ~2ms.
const DXGI_WAIT_TIMEOUT_YIELD: Duration = Duration::from_millis(2);

/// RAII frame release guard: whether the grab errors or returns early, `ReleaseFrame` is always
/// called so DWM is never blocked.
struct FrameReleaseGuard<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard is only created after `AcquireNextFrame` succeeds, and per the DXGI
        // contract it must be released exactly once.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// Internal intermediate grab result, unifying the two capture paths of CPU readback and VRAM
/// zero-copy/cross-LUID upload.
enum AcquiredStep<T> {
    Ready(T),
    Unchanged,
    AccessLost,
}

/// Minimum cooldown interval for triggering display wakeup pulses during consecutive `AccessLost` /
/// desktop switches, preventing high-frequency repeated injection.
const RUNTIME_WAKE_COOLDOWN: Duration = Duration::from_secs(1);

/// Internal initialization failure wrapper, carrying the underlying `HRESULT` and a flag for
/// whether it is a transient error that a wakeup retry can fix.
struct DuplicationInitError {
    error: AppError,
    hresult: Option<i32>,
    recoverable: bool,
}

impl From<AppError> for DuplicationInitError {
    fn from(error: AppError) -> Self {
        Self {
            error,
            hresult: None,
            recoverable: false,
        }
    }
}

impl From<DxgiDuplicateFailure> for DuplicationInitError {
    fn from(failure: DxgiDuplicateFailure) -> Self {
        // Only transient desktop access/switch errors allow a startup retry; deterministic errors
        // like `DXGI_ERROR_UNSUPPORTED` fail immediately for the upper layer to degrade to GDI.
        Self {
            error: failure.error,
            hresult: failure.hresult,
            recoverable: failure
                .hresult
                .is_some_and(is_transient_dxgi_capture_hresult),
        }
    }
}

/// Decides whether, when the DXGI startup retry budget is exhausted, it should degrade into the
/// delayed recovery state (`duplication: None`) rather than abort the session:
/// - degradation is allowed only when the last failure is a recoverable transient error (such as
///   lock screen `0x80070005`, `DXGI_ERROR_ACCESS_LOST` or no active output while dark),
///   letting the runtime recovery loop keep the connection alive and display automatically the
///   moment it unlocks/lights up;
/// - explicitly unrecoverable errors (such as a nonexistent display ID) are still reported upward
///   immediately.
pub const fn should_defer_dxgi_startup_recovery(recoverable: bool) -> bool {
    recoverable
}

/// Uses the last `HRESULT` when the startup retry budget is exhausted to decide whether to enter
/// the delayed recovery state:
/// - if it still returns `DXGI_ERROR_UNSUPPORTED (0x887A0004)` steadily after full wakeup and
///   desktop sync retries, the current environment
///   (such as an RDP session, virtual machine, basic display driver or restricted dual GPU routing)
///   deterministically does not support DXGI Desktop Duplication,
///   so it returns `false` to hand back to the upper layer immediately for a transparent
///   degradation to Windows GDI capture, fully avoiding a permanent black screen waiting for the
///   first frame;
/// - lock screen `0x80070005`, `ACCESS_LOST` or no output while dark (`None`) continue into the
///   delayed recovery state, keeping automatic display after unlock.
pub const fn should_defer_dxgi_startup_recovery_for_hresult(
    recoverable: bool,
    last_hresult: Option<i32>,
) -> bool {
    if !recoverable {
        return false;
    }
    match last_hresult {
        Some(code) => is_transient_dxgi_capture_hresult(code),
        None => true,
    }
}

/// Resolves the target output index by the unified identity priority:
/// 1. when a recorded `output_device_name` exists it resolves by name only, failing if the name is
///    gone, so the same output stays locked after `ACCESS_LOST`/PnP;
/// 2. when no name has been recorded yet, the explicit `display_id` is used;
/// 3. only without an explicit `display_id` (initializing the default primary) is the primary or
///    first output chosen.
///
/// An explicitly stale `display_id` also does not fall back to the primary/first display, avoiding
/// silently capturing another display.
fn select_output_index_by_identity<T>(
    items: &[T],
    name_of: impl Fn(&T) -> &str,
    id_of: impl Fn(&T) -> u16,
    is_primary_of: impl Fn(&T) -> bool,
    stored_device_name: Option<&str>,
    explicit_display_id: Option<u16>,
) -> Option<usize> {
    if let Some(stored) = stored_device_name.map(str::trim).filter(|s| !s.is_empty()) {
        return items
            .iter()
            .position(|item| name_of(item).eq_ignore_ascii_case(stored));
    }
    if let Some(display_id) = explicit_display_id {
        return items.iter().position(|item| id_of(item) == display_id);
    }
    items
        .iter()
        .position(is_primary_of)
        .or_else(|| (!items.is_empty()).then_some(0))
}

/// Pure function: locates the DXGI display index by output device name first and explicit number
/// second, for unit tests to pin down identity matching.
pub fn select_dxgi_output_index(
    displays: &[DisplayInfo],
    stored_device_name: Option<&str>,
    explicit_display_id: Option<u16>,
) -> Option<usize> {
    select_output_index_by_identity(
        displays,
        |display| display.name.as_str(),
        |display| display.id,
        |display| display.is_primary,
        stored_device_name,
        explicit_display_id,
    )
}

/// Reads the authoritative rotation of the duplication and diagnoses output disagreements; unknown
/// enums must make the upper layer degrade rather than rotate wrongly in silence.
fn query_display_rotation(
    duplication: &IDXGIOutputDuplication,
    output_desc: &DXGI_OUTPUT_DESC,
) -> Result<DisplayRotation, AppError> {
    // SAFETY: duplication and output_desc come from the same successful initialization, and GetDesc
    // keeps no frame resources.
    let dupl_raw = unsafe { duplication.GetDesc() }.Rotation.0;
    let output_raw = output_desc.Rotation.0;
    let (rotation, mismatched) = resolve_dxgi_rotation(dupl_raw, output_raw).map_err(|unknown| {
        AppError::Media(format!(
            "Unknown DXGI display rotation enum {unknown} (duplication={dupl_raw}, output={output_raw}); downgrading to GDI to avoid a wrong orientation"
        ))
    })?;
    if mismatched {
        warn!(
            dupl_raw,
            output_raw,
            rotation = ?rotation,
            "DXGI duplication/output 旋转描述不一致，按 duplication 权威值恢复方向"
        );
    }
    Ok(rotation)
}

/// Windows DXGI Desktop Duplication screen capturer.
pub struct DxgiScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    selected_display_info: DisplayInfo,
    shared_device: Option<ID3D11Device>,
    uses_shared_device: bool,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    output: Option<IDXGIOutput>,
    output_device_name: [u16; 32],
    duplication: Option<IDXGIOutputDuplication>,
    hdr_converter: Option<DxgiHdrToSdrConverter>,
    rotation: DisplayRotation,
    rotation_converter: Option<DxgiRotationConverter>,
    rotation_gpu_unavailable: bool,
    staging_cache: StagingTextureCache,
    gpu_copy_cache: GpuCopyTextureCache,
    cross_adapter_bridge: CrossAdapterTextureBridge,
    metadata: DxgiMetadataExtractor,
    cursor_capture_mode: CursorCaptureMode,
    has_presented_initial_frame: bool,
    last_wake_at: Option<Instant>,
}

// SAFETY: `DxgiScreenCapturer` is held exclusively by a single dedicated capture OS thread, and the
// underlying D3D11 device has multithread protection on.
unsafe impl Send for DxgiScreenCapturer {}

impl DxgiScreenCapturer {
    /// Creates and initializes the DXGI desktop duplication capturer; with `display_id` `None` it
    /// binds the primary display automatically.
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_device(display_id, pool, None)
    }

    /// Creates the DXGI desktop duplication capturer and tries to reuse an external `ID3D11Device`
    /// (such as the hardware encoder's):
    /// - before starting it first attaches the current capture OS thread to the active input
    ///   desktop (including the `Winlogon` lock screen secure desktop);
    /// - on transient errors from the display going dark or a desktop switch (such as `0x80070005`
    ///   / no active output yet), it actively wakes the display and retries within a bounded
    ///   budget,
    ///   so the first connection to a dark screen does not drop instantly;
    /// - on the same physical GPU LUID it shares the device directly for real VRAM zero-copy
    ///   capture; across adapter LUIDs it builds a bridge automatically to upload safely to the
    ///   encode GPU.
    pub fn new_with_device(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
    ) -> Result<Self, AppError> {
        let budget = startup_capture_retry_budget(is_current_process_system_privilege());
        let mut last_wake: Option<Instant> = None;

        for attempt in 1..=budget.max_attempts {
            let _ = sync_current_thread_to_input_desktop();
            match Self::try_init_once(display_id, pool.clone(), shared_device.clone(), last_wake) {
                Ok(capturer) => return Ok(capturer),
                Err(init_err) => {
                    if !init_err.recoverable {
                        return Err(init_err.error);
                    }
                    if attempt >= budget.max_attempts {
                        if should_defer_dxgi_startup_recovery_for_hresult(
                            init_err.recoverable,
                            init_err.hresult,
                        ) {
                            warn!(
                                attempts = budget.max_attempts,
                                error = %init_err.error,
                                "DXGI 启动期重试预算耗尽但错误可恢复（锁屏/熄屏过渡态），以延迟恢复态启动采集器保持会话存活"
                            );
                            return Ok(Self::new_deferred_recovery(
                                display_id,
                                pool,
                                shared_device,
                                last_wake,
                            ));
                        }
                        return Err(init_err.error);
                    }
                    let now = Instant::now();
                    if should_trigger_wake_pulse(last_wake, now, budget.wake_cooldown) {
                        let _ = wake_windows_display();
                        last_wake = Some(now);
                    }
                    debug!(
                        attempt,
                        max_attempts = budget.max_attempts,
                        error = %init_err.error,
                        "DXGI 启动期遭遇熄屏或桌面过渡态，已触发唤醒并等待重试"
                    );
                    thread::sleep(budget.retry_interval);
                }
            }
        }

        Err(AppError::Media(
            "DXGI desktop duplication initialization exceeded the maximum wake retries".to_owned(),
        ))
    }

    /// Builds a DXGI capturer in the delayed recovery state (`duplication: None`):
    /// runtime `acquire_and_process` periodically switches desktops, triggers wakeups and retries
    /// `init_duplication_for`,
    /// so the connection stays up during lock/dark screen and the picture recovers automatically
    /// the moment it unlocks.
    fn new_deferred_recovery(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
        last_wake_at: Option<Instant>,
    ) -> Self {
        let bindings = collect_output_bindings().unwrap_or_default();
        let matched = match display_id {
            Some(id) => bindings.iter().find(|b| b.info.id == id),
            None => bindings
                .iter()
                .find(|b| b.info.is_primary)
                .or_else(|| bindings.first()),
        };
        let (selected_display_id, selected_display_info) = match matched {
            Some(binding) => (binding.info.id, binding.info.clone()),
            None => (display_id.unwrap_or(0), DisplayInfo::default()),
        };
        Self {
            pool,
            selected_display_id,
            selected_display_info,
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            output: None,
            output_device_name: [0; 32],
            duplication: None,
            hdr_converter: None,
            rotation: DisplayRotation::Identity,
            rotation_converter: None,
            rotation_gpu_unavailable: false,
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            cursor_capture_mode: CursorCaptureMode::Separate,
            has_presented_initial_frame: false,
            last_wake_at,
        }
    }

    /// Runs one DXGI output enumeration and desktop duplication session initialization,
    /// distinguishing retryable transient errors from explicitly unrecoverable ones.
    fn try_init_once(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
        last_wake_at: Option<Instant>,
    ) -> Result<Self, DuplicationInitError> {
        let bindings = collect_output_bindings().map_err(DuplicationInitError::from)?;
        if bindings.is_empty() {
            return Err(DuplicationInitError {
                error: AppError::Media("No active desktop DXGI display detected".to_owned()),
                hresult: None,
                recoverable: true,
            });
        }
        let target_index = select_output_index_by_identity(
            &bindings,
            |binding| binding.info.name.as_str(),
            |binding| binding.info.id,
            |binding| binding.info.is_primary,
            None,
            display_id,
        )
        .ok_or_else(|| DuplicationInitError {
            error: AppError::NotFound(format!(
                "DXGI display #{} not found",
                display_id.unwrap_or_default()
            )),
            hresult: None,
            recoverable: false,
        })?;
        let target = &bindings[target_index];
        let target_id = target.info.id;
        let mut capturer = Self {
            pool,
            selected_display_id: target_id,
            selected_display_info: target.info.clone(),
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            output: None,
            output_device_name: [0; 32],
            duplication: None,
            hdr_converter: None,
            rotation: DisplayRotation::Identity,
            rotation_converter: None,
            rotation_gpu_unavailable: false,
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            cursor_capture_mode: CursorCaptureMode::Separate,
            has_presented_initial_frame: false,
            last_wake_at,
        };
        capturer.init_duplication_for_detailed(target_id)?;
        Ok(capturer)
    }

    /// Returns the current real cursor mode; DXGI video does not bake in the cursor, so it can only
    /// be `Separate` or `Excluded`.
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// Hot switches cursor metadata; an `Embedded` request honestly degrades to `Separate`, and
    /// `Excluded` clears pending observations immediately.
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let actual = if mode == CursorCaptureMode::Excluded {
            CursorCaptureMode::Excluded
        } else {
            CursorCaptureMode::Separate
        };
        self.cursor_capture_mode = actual;
        self.metadata
            .set_cursor_capture_enabled(actual == CursorCaptureMode::Separate);
        Ok(actual)
    }

    /// Returns the `ID3D11Device` bound to the current capturer, for external checks of whether it
    /// is the encoder's device.
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.device.as_ref()
    }

    /// Returns whether the externally supplied shared `ID3D11Device` was reused successfully (same
    /// GPU LUID zero-copy ready).
    pub fn is_sharing_encoder_device(&self) -> bool {
        self.uses_shared_device
    }

    /// Returns the latest topology description of the currently selected display.
    pub fn selected_display_info(&self) -> &DisplayInfo {
        &self.selected_display_info
    }

    /// Replaces the external shared `ID3D11Device` and safely rebuilds the desktop duplication
    /// session (internally releasing the old `IDXGIOutputDuplication` before rebuilding).
    pub fn rebind_shared_device(
        &mut self,
        shared_device: Option<ID3D11Device>,
    ) -> Result<(), AppError> {
        self.shared_device = shared_device;
        self.init_duplication_for(self.selected_display_id)
    }

    /// Grabs the next GPU texture frame for the hardware encoder to consume:
    /// - when the capture adapter and encoder adapter have the **same LUID** (or no external encode
    ///   device is bound), it does a same-device VRAM `CopyResource` zero-copy;
    /// - across **physical GPU LUIDs** (e.g. a virtual display on the iGPU/IddCx while hardware
    ///   encoding is on the dGPU), it automatically maps a persistent capture-side staging texture
    ///   to the CPU and uploads quickly with `UpdateSubresource` into an encode-side GPU texture,
    ///   fully preventing black screens or crashes from passing a raw `ID3D11Texture2D` across
    ///   devices;
    /// - rotated frames are first restored to upright orientation, with readback and CPU rotation
    ///   when the GPU fails; both paths end in the four-slot ring, never handing the converter's
    ///   single target directly to the async encoder.
    pub fn capture_gpu_frame(&mut self, timeout_ms: u32) -> Result<GpuCaptureOutcome, AppError> {
        let step = self.acquire_and_process(
            timeout_ms,
            |this, desktop_tex, desc, dirty_rects, needs_cpu_rotation| {
                let mut output_desc = *desc;
                let gpu_tex = if needs_cpu_rotation {
                    let (width, height, stride, data) =
                        this.readback_rotated_cpu(desktop_tex, desc)?;
                    output_desc.Width = width;
                    output_desc.Height = height;
                    // Keeps the source UNORM/UNORM_SRGB format like the GPU converter, and the ring
                    // pool is also isolated by format, so the format does not change midway on
                    // fallback.
                    let uploaded = match (&this.shared_device, this.uses_shared_device) {
                        (Some(enc_dev), false) => {
                            let enc_dev = enc_dev.clone();
                            this.cross_adapter_bridge.upload_rotated_bgra(
                                &enc_dev,
                                &output_desc,
                                &data,
                                stride,
                            )
                        }
                        _ => (|| {
                            let device = this
                                .device
                                .as_ref()
                                .ok_or_else(|| {
                                    AppError::Media("The DXGI capturer has not initialized the D3D11 device yet".to_owned())
                                })?
                                .clone();
                            let context = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("The DXGI capture context is missing".to_owned()))?
                                .clone();
                            this.gpu_copy_cache.upload_bgra(
                                &device,
                                &context,
                                &output_desc,
                                &data,
                                stride,
                            )
                        })(),
                    };
                    // Whether the upload succeeds or fails, the pooled bytes must be returned once
                    // the synchronous call ends.
                    this.pool.recycle(data);
                    uploaded?
                } else {
                    match (&this.shared_device, this.uses_shared_device) {
                        (Some(enc_dev), false) => {
                            let enc_dev = enc_dev.clone();
                            let staging = this.ensure_staging_texture(desc)?;
                            let capture_ctx = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("The DXGI capture context is missing".to_owned()))?
                                .clone();
                            this.cross_adapter_bridge.transfer_via_staging(
                                &capture_ctx,
                                desktop_tex,
                                &staging,
                                desc,
                                &enc_dev,
                            )?
                        }
                        _ => {
                            let device = this
                                .device
                                .as_ref()
                                .ok_or_else(|| {
                                    AppError::Media("The DXGI capturer has not initialized the D3D11 device yet".to_owned())
                                })?
                                .clone();
                            let dst_tex = this.gpu_copy_cache.ensure(&device, desc)?;
                            let context = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("The DXGI capture context is missing".to_owned()))?;
                            // SAFETY: `CopyResource` within the same physical GPU device's VRAM,
                            // with no CPU `Map` stall.
                            unsafe {
                                let dst_res: ID3D11Resource = dst_tex.cast().map_err(|err| {
                                    AppError::Media(format!(
                                        "Converting dst_tex to ID3D11Resource failed: {err}"
                                    ))
                                })?;
                                let src_res: ID3D11Resource =
                                    desktop_tex.cast().map_err(|err| {
                                        AppError::Media(format!(
                                            "Converting desktop_tex to ID3D11Resource failed: {err}"
                                        ))
                                    })?;
                                context.CopyResource(&dst_res, &src_res);
                            }
                            dst_tex
                        }
                    }
                };

                Ok(GpuCapturedFrame {
                    display_id: this.selected_display_id,
                    width: output_desc.Width,
                    height: output_desc.Height,
                    texture: gpu_tex,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    cursor: this.metadata.take_pending_cursor(),
                })
            },
        )?;

        Ok(match step {
            AcquiredStep::Ready(frame) => GpuCaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => GpuCaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => GpuCaptureOutcome::AccessLost,
        })
    }

    /// When the first frame after startup, a display switch or an `AccessLost` rebuild hits
    /// `WAIT_TIMEOUT`, an initial desktop snapshot is synthesized immediately and uploaded to an
    /// encode-side GPU texture,
    /// so the host can produce a first frame or recovery IDR with inline `VPS/SPS/PPS` in `0ms`
    /// even on a completely still desktop.
    pub fn capture_initial_gpu_snapshot(&mut self) -> Result<GpuCapturedFrame, AppError> {
        let cpu_frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        let target_device = self
            .shared_device
            .as_ref()
            .or(self.device.as_ref())
            .ok_or_else(|| {
                AppError::Media(
                    "The DXGI capturer does not hold a usable D3D11 device yet".to_owned(),
                )
            })?
            .clone();
        let tex = upload_bgra_frame_to_d3d11_texture(&target_device, &cpu_frame);
        let capture_timestamp_us = cpu_frame.capture_timestamp_us;
        let width = cpu_frame.width;
        let height = cpu_frame.height;
        self.pool.recycle(cpu_frame.data);
        let texture = tex?;
        self.metadata
            .poll_os_cursor_on_timeout(&self.selected_display_info);
        Ok(GpuCapturedFrame {
            display_id: self.selected_display_id,
            width,
            height,
            texture,
            capture_timestamp_us,
            dirty_rects: Vec::new(),
            cursor: self.metadata.take_pending_cursor(),
        })
    }

    /// Grabs an initial CPU memory desktop snapshot of the currently selected display (for the
    /// first frame `WAIT_TIMEOUT` fallback of the non-VRAM generic pipeline).
    pub fn capture_initial_cpu_snapshot(&mut self) -> CapturedFrame {
        let mut frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        self.metadata
            .poll_os_cursor_on_timeout(&self.selected_display_info);
        frame.cursor = self.metadata.take_pending_cursor();
        frame
    }

    /// Actively releases every D3D11 / DXGI handle and resets the rotation state, preparing for a
    /// display switch or `ACCESS_LOST` rebuild.
    fn reset_duplication(&mut self) {
        self.hdr_converter = None;
        self.rotation = DisplayRotation::Identity;
        self.rotation_converter = None;
        self.rotation_gpu_unavailable = false;
        self.staging_cache.reset();
        self.gpu_copy_cache.reset();
        self.cross_adapter_bridge.reset();
        self.duplication = None;
        self.output = None;
        self.context = None;
        self.device = None;
        self.uses_shared_device = false;
        self.has_presented_initial_frame = false;
    }

    /// Clears the old output name identity before explicitly switching the target display, so later
    /// initialization prefers the `display_id` the caller gave.
    fn clear_output_identity(&mut self) {
        self.output_device_name = [0; 32];
    }

    /// Recreates or reuses the shared D3D11 device and `IDXGIOutputDuplication` for the target
    /// `display_id` (preferring `DuplicateOutput1`).
    fn init_duplication_for(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for_detailed(display_id)
            .map_err(|err| err.error)
    }

    /// Syncs the current capture thread to the latest active input desktop and rebuilds
    /// `IDXGIOutputDuplication`, keeping the underlying recoverable error classification.
    fn init_duplication_for_detailed(
        &mut self,
        display_id: u16,
    ) -> Result<(), DuplicationInitError> {
        let stored_device_name = (self.output_device_name[0] != 0)
            .then(|| utf16_null_terminated(&self.output_device_name));
        self.reset_duplication();
        let active_desktop = sync_current_thread_to_input_desktop();
        let bindings = collect_output_bindings().map_err(DuplicationInitError::from)?;
        if bindings.is_empty() {
            return Err(DuplicationInitError {
                error: AppError::Media("No active DXGI display output available".to_owned()),
                hresult: None,
                recoverable: true,
            });
        }
        let binding_index = select_output_index_by_identity(
            &bindings,
            |binding| binding.info.name.as_str(),
            |binding| binding.info.id,
            |binding| binding.info.is_primary,
            stored_device_name.as_deref(),
            Some(display_id),
        )
        .ok_or_else(|| DuplicationInitError {
            error: AppError::NotFound(format!("DXGI display #{display_id} not found")),
            hresult: None,
            recoverable: false,
        })?;
        let binding = &bindings[binding_index];

        // SAFETY: standard Win32 DXGI factory enumeration and D3D11 device initialization, with
        // every return value checked explicitly.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|err| {
                DuplicationInitError::from(AppError::Media(format!(
                    "CreateDXGIFactory1 failed: {err}"
                )))
            })?;
            let adapter: IDXGIAdapter1 =
                factory
                    .EnumAdapters1(binding.adapter_index)
                    .map_err(|err| {
                        DuplicationInitError::from(AppError::Media(format!(
                            "EnumAdapters1 failed: {err}"
                        )))
                    })?;
            let output: IDXGIOutput = adapter.EnumOutputs(binding.output_index).map_err(|err| {
                DuplicationInitError::from(AppError::Media(format!("EnumOutputs failed: {err}")))
            })?;

            let mut bound = None;
            if let Some(shared) = &self.shared_device
                && device_matches_adapter(shared, &adapter)
                && let Ok(ctx) = shared.GetImmediateContext()
                && let Ok(dup) = duplicate_output_prefer_v5(&output, shared)
            {
                bound = Some((shared.clone(), ctx, dup, true));
            }

            let (device, context, duplication, shared_flag) = match bound {
                Some(tuple) => tuple,
                None => {
                    // `create_adapter_d3d11_device` has already walked all three flag tiers and
                    // every feature level from 11_1 to 9_1;
                    // failing every tier means deterministic adapter/driver lack of support, which
                    // never triggers the dark screen mouse wakeup sleep loop, handing over to the
                    // upper layer to degrade to GDI immediately.
                    let (dev, ctx) = create_adapter_d3d11_device(&adapter).map_err(|failure| {
                        DuplicationInitError {
                            error: failure.error,
                            hresult: failure.hresult,
                            recoverable: false,
                        }
                    })?;
                    let dup = duplicate_output_prefer_v5(&output, &dev)?;
                    (dev, ctx, dup, false)
                }
            };

            let output_desc = output.GetDesc().map_err(|err| {
                DuplicationInitError::from(AppError::Media(format!(
                    "IDXGIOutput::GetDesc failed: {err}"
                )))
            })?;
            let rotation = query_display_rotation(&duplication, &output_desc)
                .map_err(DuplicationInitError::from)?;
            let output_device_name = output_desc.DeviceName;

            if self.selected_display_id != binding.info.id {
                self.metadata.reset_for_display_change();
            }
            self.selected_display_id = binding.info.id;
            self.selected_display_info = binding.info.clone();
            self.device = Some(device);
            self.context = Some(context);
            self.output = Some(output);
            self.output_device_name = output_device_name;
            self.duplication = Some(duplication);
            self.rotation = rotation;
            self.rotation_converter = None;
            self.rotation_gpu_unavailable = false;
            self.uses_shared_device = shared_flag;
            debug!(
                display_id = binding.info.id,
                model_name = ?binding.info.model_name,
                width = binding.info.width,
                height = binding.info.height,
                rotation = ?rotation,
                is_virtual = binding.info.is_virtual,
                shared_device = shared_flag,
                desktop = ?active_desktop,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }

    /// Common grab dispatch: acquires the desktop frame, extracts the cursor and upright dirty
    /// rects, and runs GPU rotation when needed.
    ///
    /// The final boolean only marks the CPU fallback when the GPU is unavailable; Identity frames
    /// keep the original fast path with zero extra transforms.
    fn acquire_and_process<T, F>(
        &mut self,
        timeout_ms: u32,
        on_frame: F,
    ) -> Result<AcquiredStep<T>, AppError>
    where
        F: FnOnce(
            &mut Self,
            &ID3D11Texture2D,
            &D3D11_TEXTURE2D_DESC,
            Vec<DirtyRect>,
            bool,
        ) -> Result<T, AppError>,
    {
        if self.duplication.is_none()
            && let Err(err) = self.init_duplication_for_detailed(self.selected_display_id)
        {
            // Only transient desktop access/switch errors back off and retry; any other
            // initialization error must be raised upward,
            // so fatal failures like `E_INVALIDARG` cannot pose as `AccessLost` and spin forever.
            let transient = err
                .hresult
                .map_or(err.recoverable, is_transient_dxgi_capture_hresult);
            if !transient {
                warn!(
                    error = %err.error,
                    "DXGI 重建遇到不可恢复错误，停止延迟恢复循环并交由上层降级或终止"
                );
                return Err(err.error);
            }
            let now = Instant::now();
            if should_trigger_wake_pulse(self.last_wake_at, now, RUNTIME_WAKE_COOLDOWN) {
                let _ = wake_windows_display();
                self.last_wake_at = Some(now);
            }
            debug!(
                "DXGI 重建尚未就绪，退避 50ms 等待桌面过渡完成：{}",
                err.error
            );
            thread::sleep(Duration::from_millis(50));
            return Ok(AcquiredStep::AccessLost);
        }
        let duplication = match &self.duplication {
            Some(dup) => dup.clone(),
            None => return Ok(AcquiredStep::AccessLost),
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource = None;
        // SAFETY: once `AcquireNextFrame` returns successfully its release is managed immediately
        // by `FrameReleaseGuard`.
        let acquire_res = unsafe {
            duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource)
        };

        if let Err(err) = acquire_res {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                drop(duplication);
                self.metadata
                    .poll_os_cursor_on_timeout(&self.selected_display_info);
                thread::sleep(DXGI_WAIT_TIMEOUT_YIELD);
                return Ok(AcquiredStep::Unchanged);
            }
            if is_transient_dxgi_capture_hresult(code.0) {
                drop(duplication);
                warn!("DXGI 桌面复制句柄失效或桌面切换 ({code:?})，准备切桌面并安全重建");
                self.reset_duplication();
                let now = Instant::now();
                if should_trigger_wake_pulse(self.last_wake_at, now, RUNTIME_WAKE_COOLDOWN) {
                    let _ = wake_windows_display();
                    self.last_wake_at = Some(now);
                }
                if let Err(init_err) = self.init_duplication_for_detailed(self.selected_display_id)
                {
                    let transient_init = init_err
                        .hresult
                        .map_or(init_err.recoverable, is_transient_dxgi_capture_hresult);
                    if !transient_init {
                        warn!(
                            error = %init_err.error,
                            "DXGI 重建遇到不可恢复错误，停止恢复循环并交由上层降级或终止"
                        );
                        return Err(init_err.error);
                    }
                }
                return Ok(AcquiredStep::AccessLost);
            }
            drop(duplication);
            self.reset_duplication();
            if is_deterministic_dxgi_unsupported_hresult(code.0) {
                warn!(
                    error = ?code,
                    "DXGI AcquireNextFrame 返回确定性不支持错误，停止恢复循环并交由上层降级 GDI"
                );
                return Err(AppError::Media(format!(
                    "DXGI AcquireNextFrame does not support the current desktop duplication: {err}"
                )));
            }
            warn!(
                error = ?code,
                "DXGI AcquireNextFrame 返回不可恢复错误，停止恢复循环并交由上层处理"
            );
            return Err(AppError::Media(format!(
                "DXGI AcquireNextFrame failed: {err}"
            )));
        }

        let _release_guard = FrameReleaseGuard {
            duplication: &duplication,
        };
        let disp_snapshot = self.selected_display_info.clone();
        self.metadata
            .update_cursor(&duplication, &frame_info, &disp_snapshot);

        if self.has_presented_initial_frame
            && frame_info.LastPresentTime == 0
            && frame_info.AccumulatedFrames == 0
        {
            return Ok(AcquiredStep::Unchanged);
        }

        let Some(resource) = desktop_resource else {
            return Ok(AcquiredStep::Unchanged);
        };
        let desktop_tex: ID3D11Texture2D = resource.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the DXGI desktop resource to ID3D11Texture2D failed: {err}"
            ))
        })?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` is valid.
        unsafe { desktop_tex.GetDesc(&mut desc) };
        if !self.has_presented_initial_frame {
            info!(
                format = ?desc.Format,
                width = desc.Width,
                height = desc.Height,
                "DXGI 首帧桌面纹理格式已确认"
            );
        }

        let mut effective_tex = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            match self.tonemap_hdr_frame(&desktop_tex, &desc) {
                Ok((converted_tex, converted_desc)) => {
                    desc = converted_desc;
                    converted_tex
                }
                Err(hdr_err) => {
                    // The currently acquired frame and duplication clone must be released first
                    // before rebuilding the BGRA8 desktop duplication session.
                    drop(desktop_tex);
                    drop(_release_guard);
                    drop(duplication);
                    return self.abandon_hdr_tonemap(hdr_err);
                }
            }
        } else {
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            {
                return Err(AppError::Media(format!(
                    "The DXGI desktop texture format {:?} is not BGRA8/FP16; refusing to misparse it",
                    desc.Format
                )));
            }
            // If the output has switched back to an ordinary BGRA8 desktop, the idle HDR render
            // target texture is released promptly, avoiding needless VRAM residency.
            self.hdr_converter = None;
            desktop_tex
        };

        // Dirty rects must be clipped by the original width and height before texture rotation,
        // then transformed uniformly into upright coordinates.
        let dirty_rects = self.metadata.extract_dirty_rects(
            &duplication,
            &frame_info,
            desc.Width,
            desc.Height,
            self.rotation,
        );
        let mut needs_cpu_rotation =
            self.rotation != DisplayRotation::Identity && self.rotation_gpu_unavailable;
        if self.rotation != DisplayRotation::Identity && !self.rotation_gpu_unavailable {
            match self.rotate_gpu_frame(&effective_tex, &desc) {
                Ok((rotated_tex, rotated_desc)) => {
                    effective_tex = rotated_tex;
                    desc = rotated_desc;
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        rotation = ?self.rotation,
                        "DXGI GPU 旋转不可用，本帧及后续帧透明改用 CPU 保序旋转"
                    );
                    self.rotation_gpu_unavailable = true;
                    self.rotation_converter = None;
                    needs_cpu_rotation = true;
                }
            }
        }
        let value = on_frame(self, &effective_tex, &desc, dirty_rects, needs_cpu_rotation)?;
        self.has_presented_initial_frame = true;
        Ok(AcquiredStep::Ready(value))
    }

    /// Lazily creates the GPU rotator; initialization or draw errors are marked by the unified
    /// dispatch layer and switch to the CPU fallback.
    fn rotate_gpu_frame(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), AppError> {
        if self.rotation_converter.is_none() {
            let device = self
                .device
                .as_ref()
                .ok_or_else(|| {
                    AppError::Media(
                        "The DXGI capturer has not initialized the D3D11 device yet".to_owned(),
                    )
                })?
                .clone();
            let context = self
                .context
                .as_ref()
                .ok_or_else(|| AppError::Media("The DXGI capture context is missing".to_owned()))?
                .clone();
            self.rotation_converter = Some(DxgiRotationConverter::new(device, context)?);
        }
        let rotation = self.rotation;
        self.rotation_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("The DXGI rotation converter is not ready".to_owned()))?
            .rotate(source, desc, rotation)
    }

    /// When the GPU fails, reads back the original desktop and rotates it into a pooled buffer,
    /// returning the upright width and height, compact stride and bytes.
    ///
    /// All size computations finish before the readback; the original Vec is returned to the pool
    /// once the rotation result is out whether or not it succeeded, and the target PooledBuffer is
    /// reclaimed by RAII.
    fn readback_rotated_cpu(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(u32, u32, u32, Vec<u8>), AppError> {
        let (width, height) = rotated_dimensions(desc.Width, desc.Height, self.rotation);
        let dst_stride = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("CPU rotation target stride overflowed".to_owned()))?;
        let dst_len = (dst_stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| {
                AppError::Media("CPU rotation target buffer length overflowed".to_owned())
            })?;
        let staging = self.ensure_staging_texture(desc)?;
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| AppError::Media("The DXGI capture context is missing".to_owned()))?
            .clone();
        // SAFETY: the original texture and staging are on the same device, and the readback
        // function handles Map/Unmap and row stride.
        let (src_stride, src_data) =
            unsafe { readback_desktop_via_staging(&context, source, &staging, desc, &self.pool)? };
        let mut pooled = self.pool.acquire_sized(dst_len);
        let result = rotate_bgra_cpu(
            &src_data,
            src_stride as usize,
            desc.Width,
            desc.Height,
            self.rotation,
            pooled.as_vec_mut(),
            dst_stride as usize,
        );
        self.pool.recycle(src_data);
        result?;
        Ok((width, height, dst_stride, pooled.into_vec()))
    }

    /// Lazily initializes normalized rendering of `R16G16B16A16_FLOAT` (HDR / WCG scRGB) desktop
    /// textures into `B8G8R8A8_UNORM`.
    fn tonemap_hdr_frame(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), HdrTonemapError> {
        if self.hdr_converter.is_none() {
            let device = self
                .device
                .as_ref()
                .ok_or_else(|| HdrTonemapError {
                    kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                    error: AppError::Media(
                        "The DXGI capturer has not initialized the D3D11 device yet".to_owned(),
                    ),
                })?
                .clone();
            let context = self
                .context
                .as_ref()
                .ok_or_else(|| HdrTonemapError {
                    kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                    error: AppError::Media("The DXGI capture context is missing".to_owned()),
                })?
                .clone();
            let output = self.output.as_ref().ok_or_else(|| HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media(
                    "The DXGI output handle is missing, so HDR normalization cannot be initialized"
                        .to_owned(),
                ),
            })?;
            let converter =
                DxgiHdrToSdrConverter::new(device, context, output, self.output_device_name)?;
            self.hdr_converter = Some(converter);
        }
        match self.hdr_converter.as_mut() {
            Some(converter) => converter.convert(source, desc),
            None => Err(HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media("The HDR normalization converter is not ready".to_owned()),
            }),
        }
    }

    /// When the HDR shader fails to initialize or render, the converter is dropped safely and a
    /// plain BGRA8 desktop duplication session rebuilt in place:
    /// - permanent failures (such as a missing `d3dcompiler_47.dll`) set the process-wide disable
    ///   flag synchronously, so later capturers do not hit the same pitfall;
    /// - a successful rebuild returns `Unchanged` so the next frame switches seamlessly to BGRA8,
    ///   while a failed rebuild resets the session for the upper layer's `AccessLost` recovery.
    fn abandon_hdr_tonemap<T>(
        &mut self,
        err: HdrTonemapError,
    ) -> Result<AcquiredStep<T>, AppError> {
        let permanent = should_mark_hdr_tonemap_unavailable(err.kind);
        if permanent {
            mark_hdr_tonemap_unavailable();
        }
        warn!(
            permanent,
            error = %err.error,
            "DXGI HDR 归一化失败，降级重建纯 BGRA8 桌面复制会话"
        );
        self.hdr_converter = None;
        self.duplication = None;

        if let (Some(output), Some(device)) = (self.output.clone(), self.device.clone()) {
            // SAFETY: the old `duplication` has been released, so a plain BGRA8 desktop duplication
            // can be rebuilt on the same device and output.
            match unsafe { duplicate_output_bgra_only(&output, &device) } {
                Ok(new_dup) => {
                    let rotation = unsafe { output.GetDesc() }
                        .map_err(|err| {
                            AppError::Media(format!("Reading the output description after the HDR downgrade failed: {err}"))
                        })
                        .and_then(|desc| query_display_rotation(&new_dup, &desc));
                    match rotation {
                        Ok(rotation) => {
                            self.rotation = rotation;
                            self.rotation_converter = None;
                            self.duplication = Some(new_dup);
                            // After the rebuild the first frame gate and cursor shape fingerprint
                            // are reset, so the first frame of a new session on a still desktop is
                            // not skipped.
                            self.has_presented_initial_frame = false;
                            self.metadata.reset_for_display_change();
                            return Ok(AcquiredStep::Unchanged);
                        }
                        Err(rotation_err) => {
                            warn!(
                                error = %rotation_err,
                                "HDR 降级后旋转描述无效，交由上层降级 GDI"
                            );
                            self.reset_duplication();
                            return Err(rotation_err);
                        }
                    }
                }
                Err(redup_err) => {
                    warn!(
                        error = %redup_err.error,
                        "降级重建 BGRA8 桌面复制失败，转入 AccessLost 完整恢复流程"
                    );
                }
            }
        }
        self.reset_duplication();
        Ok(AcquiredStep::AccessLost)
    }

    /// Ensures the CPU-readable staging texture on the capture device matches the current desktop
    /// texture's size and pixel format exactly.
    fn ensure_staging_texture(
        &mut self,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let device = self.device.as_ref().ok_or_else(|| {
            AppError::Media("The DXGI capturer has not initialized the D3D11 device yet".to_owned())
        })?;
        self.staging_cache.ensure(device, desc)
    }
}

impl ScreenCapturer for DxgiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_dxgi_displays()
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.clear_output_identity();
        self.init_duplication_for(display_id)
    }

    /// Returns the upright width and height, dirty rects and BGRA bytes; pooled CPU rotation runs
    /// additionally only when GPU rotation is unavailable.
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let step = self.acquire_and_process(
            timeout_ms,
            |this, desktop_tex, desc, dirty_rects, needs_cpu_rotation| {
                let (width, height, stride, data) = if needs_cpu_rotation {
                    this.readback_rotated_cpu(desktop_tex, desc)?
                } else {
                    let staging = this.ensure_staging_texture(desc)?;
                    let context = this.context.as_ref().ok_or_else(|| {
                        AppError::Media("The DXGI capture context is missing".to_owned())
                    })?;
                    // SAFETY: a same-device GPU -> staging copy, unmapped immediately after reading
                    // so the DWM frame is returned quickly.
                    let (stride, data) = unsafe {
                        readback_desktop_via_staging(
                            context,
                            desktop_tex,
                            &staging,
                            desc,
                            &this.pool,
                        )?
                    };
                    (desc.Width, desc.Height, stride, data)
                };

                Ok(CapturedFrame {
                    display_id: this.selected_display_id,
                    width,
                    height,
                    stride,
                    pixel_format: PixelFormat::Bgra8,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    data,
                    cursor: this.metadata.take_pending_cursor(),
                })
            },
        )?;

        Ok(match step {
            AcquiredStep::Ready(frame) => CaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => CaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => CaptureOutcome::AccessLost,
        })
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.metadata.take_pending_cursor()
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("DXGI")
    }

    /// Returns the actual cursor metadata mode of DXGI.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        DxgiScreenCapturer::cursor_capture_mode(self)
    }

    /// Applies the cursor mode and returns the real value, without pretending to support cursors
    /// embedded in the video.
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        DxgiScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}
