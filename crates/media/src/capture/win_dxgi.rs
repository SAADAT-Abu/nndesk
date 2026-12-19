//! Windows 原生 DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1` / `IDXGIOutput1`) 屏幕采集器：
//! 支持多显示器与 IddCx 虚拟屏切换、同 LUID 纯显存零拷贝与跨物理 GPU LUID Staging 快速上传、
//! `WAIT_TIMEOUT` 锁外主动让出 `5ms` 防硬编线程饥饿、首帧静止初始快照保底及 RAII 帧释放防泄漏。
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
            CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
            IDXGIFactory1, IDXGIOutput, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        hdr_policy::should_mark_hdr_tonemap_unavailable,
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
    },
    frame_pool::FrameBufferPool,
};

pub use crate::capture::win_dxgi_enum::enumerate_dxgi_displays;
pub use crate::capture::win_dxgi_gpu::{
    GpuCaptureOutcome as DxgiGpuCaptureOutcome, GpuCapturedFrame as DxgiGpuCapturedFrame,
};

/// `AcquireNextFrame` 返回 `DXGI_ERROR_WAIT_TIMEOUT` 退出复制作用域后主动让出的休眠时间（2ms），
/// 配合媒体线程 1ms 高精度定时器，既消除高频空转抢占 D3D11 锁饿死硬编线程，又把动静切换首帧响应缩短至 ~2ms。
const DXGI_WAIT_TIMEOUT_YIELD: Duration = Duration::from_millis(2);

/// RAII 帧释放守卫：无论抓取过程是否报错或提前返回，均保证调用 `ReleaseFrame` 绝不阻塞 DWM。
struct FrameReleaseGuard<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 该守卫仅在 `AcquireNextFrame` 成功后创建，按 DXGI 契约必须配对释放一次。
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// 内部抓取中间结果，用于统一 CPU 读回与 VRAM 零拷贝/跨 LUID 上传两条采集路径。
enum AcquiredStep<T> {
    Ready(T),
    Unchanged,
    AccessLost,
}

/// 连续 `AccessLost` / 桌面切换期间触发显示器唤醒脉冲的最小冷却间隔，防高频重复注入。
const RUNTIME_WAKE_COOLDOWN: Duration = Duration::from_secs(1);

/// 内部初始化失败包装，携带底层 `HRESULT` 与是否属于可唤醒重试的瞬态错误标志。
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
        // 仅瞬态桌面访问/切换错误允许启动重试；`DXGI_ERROR_UNSUPPORTED` 等确定性错误立即失败交由上层降级 GDI。
        Self {
            error: failure.error,
            hresult: failure.hresult,
            recoverable: failure
                .hresult
                .is_some_and(is_transient_dxgi_capture_hresult),
        }
    }
}

/// 判定 DXGI 启动重试预算耗尽时是否应降级进入延迟恢复态（`duplication: None`）而非直接中止会话：
/// - 仅当最后一次失败属于可恢复瞬态错误（如锁屏 `0x80070005`、`DXGI_ERROR_ACCESS_LOST` 或熄屏期暂无活跃输出）时允许降级，
///   让运行期恢复循环保持连接存活并在解锁/亮屏瞬间自动出画；
/// - 显式不可恢复错误（如指定不存在的显示器 ID）仍立即向上报错。
pub const fn should_defer_dxgi_startup_recovery(recoverable: bool) -> bool {
    recoverable
}

/// 结合启动重试预算耗尽时的最后一次 `HRESULT`，判定是否应进入延迟恢复态：
/// - 若完整唤醒与桌面同步重试后仍稳定返回 `DXGI_ERROR_UNSUPPORTED (0x887A0004)`，说明当前环境
///   （如 RDP 会话、虚拟机、基础显示驱动或双显卡路由受限）确定性不支持 DXGI Desktop Duplication，
///   返回 `false` 立即交还上层透明降级至 Windows GDI 采集，彻底避免永久黑屏空等首帧；
/// - 锁屏 `0x80070005`、`ACCESS_LOST` 或息屏无输出（`None`）继续进入延迟恢复态以保持解锁自动出画。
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

/// 按统一身份优先级解析目标输出索引：
/// 1. 已记录的 `output_device_name` 存在时只按名称解析，名称失效即失败，确保 `ACCESS_LOST`/PnP 后锁定同一输出；
/// 2. 尚未记录名称时使用显式 `display_id`；
/// 3. 仅当没有显式 `display_id`（初始化默认主屏）时才选择主输出或首个输出。
///
/// 明确的陈旧 `display_id` 同样不回落主屏/首屏，避免静默串采另一块显示器。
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

/// 纯函数：按输出设备名优先、显式编号次之的规则定位 DXGI 显示器索引，供单元测试锁死身份匹配。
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

/// Windows DXGI Desktop Duplication 屏幕采集器。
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
    staging_cache: StagingTextureCache,
    gpu_copy_cache: GpuCopyTextureCache,
    cross_adapter_bridge: CrossAdapterTextureBridge,
    metadata: DxgiMetadataExtractor,
    cursor_capture_mode: CursorCaptureMode,
    has_presented_initial_frame: bool,
    last_wake_at: Option<Instant>,
}

// SAFETY: `DxgiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，且底层 D3D11 设备已开启多线程保护。
unsafe impl Send for DxgiScreenCapturer {}

impl DxgiScreenCapturer {
    /// 创建并初始化 DXGI 桌面复制采集器；`display_id` 为 `None` 时自动绑定主显示器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_device(display_id, pool, None)
    }

    /// 创建 DXGI 桌面复制采集器并尝试复用外部（如硬件编码器）的 `ID3D11Device`：
    /// - 启动前先将当前采集 OS 线程附着至活动输入桌面（含 `Winlogon` 锁屏安全桌面）；
    /// - 遇显示器熄屏或桌面切换瞬态错误（如 `0x80070005` / 暂无活跃输出）时，主动唤醒显示器并在有界预算内重试，
    ///   避免息屏首连瞬间秒断；
    /// - 同物理 GPU LUID 时直接共享设备实现真 VRAM 零拷贝采集；跨适配器 LUID 时自动建桥安全上传至编码 GPU。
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
            "DXGI 桌面复制初始化超出最大唤醒重试次数".to_owned(),
        ))
    }

    /// 构造延迟恢复态 DXGI 采集器（`duplication: None`）：
    /// 由运行期 `acquire_and_process` 周期性切桌面、触发唤醒并重试 `init_duplication_for`，
    /// 确保锁屏/息屏时连接不断并在解锁瞬间自动恢复画面。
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
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            cursor_capture_mode: CursorCaptureMode::Separate,
            has_presented_initial_frame: false,
            last_wake_at,
        }
    }

    /// 执行单次 DXGI 输出枚举与桌面复制会话初始化，区分可重试瞬态错误与明确不可恢复错误。
    fn try_init_once(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
        last_wake_at: Option<Instant>,
    ) -> Result<Self, DuplicationInitError> {
        let bindings = collect_output_bindings().map_err(DuplicationInitError::from)?;
        if bindings.is_empty() {
            return Err(DuplicationInitError {
                error: AppError::Media("未检测到任何活跃的桌面 DXGI 显示器".to_owned()),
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
                "未找到 DXGI 显示器 #{}",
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

    /// 返回当前真实光标形态；DXGI 视频不烘焙光标，因此只可能为 `Separate` 或 `Excluded`。
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// 热切换光标元数据；`Embedded` 请求诚实降级为 `Separate`，`Excluded` 立即清空待发观察。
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

    /// 返回当前采集器绑定的 `ID3D11Device`，供外部核验是否与编码器同设备。
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.device.as_ref()
    }

    /// 返回当前是否成功复用了外部传入的共享 `ID3D11Device`（同 GPU LUID 零拷贝就绪）。
    pub fn is_sharing_encoder_device(&self) -> bool {
        self.uses_shared_device
    }

    /// 返回当前选中显示器的最新拓扑描述。
    pub fn selected_display_info(&self) -> &DisplayInfo {
        &self.selected_display_info
    }

    /// 更换外部共享 `ID3D11Device` 并安全重建桌面复制会话（内部先释放旧 `IDXGIOutputDuplication` 再重建）。
    pub fn rebind_shared_device(
        &mut self,
        shared_device: Option<ID3D11Device>,
    ) -> Result<(), AppError> {
        self.shared_device = shared_device;
        self.init_duplication_for(self.selected_display_id)
    }

    /// 抓取下一帧供硬件编码器消费的 GPU 纹理：
    /// - 当采集适配器与编码器适配器 **LUID 相同**（或未绑定外部编码设备）时，执行同设备 VRAM `CopyResource` 零拷贝；
    /// - 当 **跨物理 GPU LUID**（如虚拟屏落在核显/IddCx 而硬编在独显）时，自动经采集侧持久化 Staging Texture
    ///   CPU 映射并 `UpdateSubresource` 快速上传至编码侧 GPU 纹理，彻底杜绝跨设备裸传 `ID3D11Texture2D` 黑屏或崩溃。
    pub fn capture_gpu_frame(&mut self, timeout_ms: u32) -> Result<GpuCaptureOutcome, AppError> {
        let step =
            self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
                let gpu_tex = match (&this.shared_device, this.uses_shared_device) {
                    (Some(enc_dev), false) => {
                        let enc_dev = enc_dev.clone();
                        let staging = this.ensure_staging_texture(desc)?;
                        let capture_ctx = this
                            .context
                            .as_ref()
                            .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?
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
                                AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned())
                            })?
                            .clone();
                        let dst_tex = this.gpu_copy_cache.ensure(&device, desc)?;
                        let context = this
                            .context
                            .as_ref()
                            .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                        // SAFETY: 同物理 GPU 设备显存内 `CopyResource`，无 CPU `Map` 停顿。
                        unsafe {
                            let dst_res: ID3D11Resource = dst_tex.cast().map_err(|err| {
                                AppError::Media(format!("dst_tex 转换 ID3D11Resource 失败：{err}"))
                            })?;
                            let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                                AppError::Media(format!(
                                    "desktop_tex 转换 ID3D11Resource 失败：{err}"
                                ))
                            })?;
                            context.CopyResource(&dst_res, &src_res);
                        }
                        dst_tex
                    }
                };

                Ok(GpuCapturedFrame {
                    display_id: this.selected_display_id,
                    width: desc.Width,
                    height: desc.Height,
                    texture: gpu_tex,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    cursor: this.metadata.take_pending_cursor(),
                })
            })?;

        Ok(match step {
            AcquiredStep::Ready(frame) => GpuCaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => GpuCaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => GpuCaptureOutcome::AccessLost,
        })
    }

    /// 在启动、切屏或 `AccessLost` 重建后首帧即遭遇 `WAIT_TIMEOUT` 时，立即合成桌面初始快照并上传至编码侧 GPU 纹理，
    /// 确保被控端在绝对静止桌面上也能 `0ms` 立即产出带内联 `VPS/SPS/PPS` 的首帧或恢复 IDR。
    pub fn capture_initial_gpu_snapshot(&mut self) -> Result<GpuCapturedFrame, AppError> {
        let cpu_frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        let target_device = self
            .shared_device
            .as_ref()
            .or(self.device.as_ref())
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未持有可用 D3D11 设备".to_owned()))?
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

    /// 抓取当前选中显示器的 CPU 内存桌面初始快照（供非 VRAM 通用管线首帧 `WAIT_TIMEOUT` 保底使用）。
    pub fn capture_initial_cpu_snapshot(&mut self) -> CapturedFrame {
        let mut frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        self.metadata
            .poll_os_cursor_on_timeout(&self.selected_display_info);
        frame.cursor = self.metadata.take_pending_cursor();
        frame
    }

    /// 主动释放全部 D3D11 / DXGI 句柄，为切换显示器或 `ACCESS_LOST` 重建做好准备。
    fn reset_duplication(&mut self) {
        self.hdr_converter = None;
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

    /// 显式切换目标显示器前清空旧输出名身份，确保后续初始化优先采用调用方给定 `display_id`。
    fn clear_output_identity(&mut self) {
        self.output_device_name = [0; 32];
    }

    /// 按目标 `display_id` 重新创建或复用共享 D3D11 设备与 `IDXGIOutputDuplication`（优先 `DuplicateOutput1`）。
    fn init_duplication_for(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for_detailed(display_id)
            .map_err(|err| err.error)
    }

    /// 同步当前采集线程至最新活动输入桌面并重建 `IDXGIOutputDuplication`，保留底层可恢复错误判定。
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
                error: AppError::Media("无可用活跃 DXGI 显示输出".to_owned()),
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
            error: AppError::NotFound(format!("未找到 DXGI 显示器 #{display_id}")),
            hresult: None,
            recoverable: false,
        })?;
        let binding = &bindings[binding_index];

        // SAFETY: 标准 Win32 DXGI 工厂枚举与 D3D11 设备初始化，全部返回值显式校验。
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|err| {
                DuplicationInitError::from(AppError::Media(format!(
                    "CreateDXGIFactory1 失败：{err}"
                )))
            })?;
            let adapter: IDXGIAdapter1 =
                factory
                    .EnumAdapters1(binding.adapter_index)
                    .map_err(|err| {
                        DuplicationInitError::from(AppError::Media(format!(
                            "EnumAdapters1 失败：{err}"
                        )))
                    })?;
            let output: IDXGIOutput = adapter.EnumOutputs(binding.output_index).map_err(|err| {
                DuplicationInitError::from(AppError::Media(format!("EnumOutputs 失败：{err}")))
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
                    // `create_adapter_d3d11_device` 已完整遍历三级标志与 11_1..9_1 全部特性级别；
                    // 全部梯队均失败属于适配器/驱动确定性不支持，绝不触发息屏鼠标唤醒休眠循环，立即交由上层降级 GDI。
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

            let output_device_name = output.GetDesc().map_or([0u16; 32], |d| d.DeviceName);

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
            self.uses_shared_device = shared_flag;
            debug!(
                display_id = binding.info.id,
                model_name = ?binding.info.model_name,
                width = binding.info.width,
                height = binding.info.height,
                is_virtual = binding.info.is_virtual,
                shared_device = shared_flag,
                desktop = ?active_desktop,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }

    /// 公共抓取调度：获取下一桌面帧、提取光标与脏区、校验 BGRA8 格式并执行回调；
    /// 当遇到 `DXGI_ERROR_WAIT_TIMEOUT` 时先退出 `duplication` 作用域再主动让出 `5ms`，防止饿死同设备硬编线程。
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
        ) -> Result<T, AppError>,
    {
        if self.duplication.is_none()
            && let Err(err) = self.init_duplication_for_detailed(self.selected_display_id)
        {
            // 只有瞬态桌面访问/切换错误才退避重试；其余任何初始化错误都必须向上抛出，
            // 避免 `E_INVALIDARG` 等致命失败被伪装成 `AccessLost` 无限空转。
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
        // SAFETY: `AcquireNextFrame` 成功返回后立即由 `FrameReleaseGuard` 托管释放。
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
                    "DXGI AcquireNextFrame 不支持当前桌面复制：{err}"
                )));
            }
            warn!(
                error = ?code,
                "DXGI AcquireNextFrame 返回不可恢复错误，停止恢复循环并交由上层处理"
            );
            return Err(AppError::Media(format!(
                "DXGI AcquireNextFrame 失败：{err}"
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
            AppError::Media(format!("DXGI 桌面资源转换 ID3D11Texture2D 失败：{err}"))
        })?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` 有效。
        unsafe { desktop_tex.GetDesc(&mut desc) };
        if !self.has_presented_initial_frame {
            info!(
                format = ?desc.Format,
                width = desc.Width,
                height = desc.Height,
                "DXGI 首帧桌面纹理格式已确认"
            );
        }

        let effective_tex = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            match self.tonemap_hdr_frame(&desktop_tex, &desc) {
                Ok((converted_tex, converted_desc)) => {
                    desc = converted_desc;
                    converted_tex
                }
                Err(hdr_err) => {
                    // 必须先释放当前已获取帧与 duplication 克隆，再重建 BGRA8 桌面复制会话。
                    drop(desktop_tex);
                    drop(_release_guard);
                    drop(duplication);
                    return Ok(self.abandon_hdr_tonemap(hdr_err));
                }
            }
        } else {
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            {
                return Err(AppError::Media(format!(
                    "DXGI 桌面纹理格式 {:?} 非 BGRA8/FP16，拒绝误解析",
                    desc.Format
                )));
            }
            // 若输出已切回普通 BGRA8 桌面，及时释放闲置的 HDR 渲染目标纹理，避免无谓显存驻留。
            self.hdr_converter = None;
            desktop_tex
        };

        let dirty_rects =
            self.metadata
                .extract_dirty_rects(&duplication, &frame_info, desc.Width, desc.Height);
        let value = on_frame(self, &effective_tex, &desc, dirty_rects)?;
        self.has_presented_initial_frame = true;
        Ok(AcquiredStep::Ready(value))
    }

    /// 惰性初始化并将 `R16G16B16A16_FLOAT`（HDR / WCG scRGB）桌面纹理归一化渲染为 `B8G8R8A8_UNORM`。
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
                    error: AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()),
                })?
                .clone();
            let context = self
                .context
                .as_ref()
                .ok_or_else(|| HdrTonemapError {
                    kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                    error: AppError::Media("DXGI 采集上下文缺失".to_owned()),
                })?
                .clone();
            let output = self.output.as_ref().ok_or_else(|| HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media("DXGI 输出句柄缺失，无法初始化 HDR 归一化".to_owned()),
            })?;
            let converter =
                DxgiHdrToSdrConverter::new(device, context, output, self.output_device_name)?;
            self.hdr_converter = Some(converter);
        }
        match self.hdr_converter.as_mut() {
            Some(converter) => converter.convert(source, desc),
            None => Err(HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media("HDR 归一化转换器未就绪".to_owned()),
            }),
        }
    }

    /// 当 HDR 着色器初始化或渲染失败时安全丢弃转换器并原地重建纯 BGRA8 桌面复制会话：
    /// - 永久性故障（如缺少 `d3dcompiler_47.dll`）同步置位进程级禁用标记，避免后续采集器重复踩坑；
    /// - 重建成功返回 `Unchanged` 让下一帧无缝切入 BGRA8，重建失败则重置会话交由上层 `AccessLost` 恢复。
    fn abandon_hdr_tonemap<T>(&mut self, err: HdrTonemapError) -> AcquiredStep<T> {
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
            // SAFETY: 当前已先释放旧 `duplication`，可在同设备与输出上重建纯 BGRA8 桌面复制。
            match unsafe { duplicate_output_bgra_only(&output, &device) } {
                Ok(new_dup) => {
                    self.duplication = Some(new_dup);
                    // 重建 BGRA8 桌面复制会话后需重置首帧门控与光标形状指纹，避免静止桌面新会话首帧被跳过。
                    self.has_presented_initial_frame = false;
                    self.metadata.reset_for_display_change();
                    return AcquiredStep::Unchanged;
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
        AcquiredStep::AccessLost
    }

    /// 确保采集设备侧的 CPU 可读 staging 纹理与当前桌面纹理尺寸及像素格式完全一致。
    fn ensure_staging_texture(
        &mut self,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let device = self
            .device
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?;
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

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let step =
            self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
                let staging = this.ensure_staging_texture(desc)?;
                let context = this
                    .context
                    .as_ref()
                    .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                // SAFETY: 同设备 GPU -> staging 拷贝并在读取后立即 Unmap，快速归还 DWM 帧。
                let (stride, data) = unsafe {
                    readback_desktop_via_staging(context, desktop_tex, &staging, desc, &this.pool)?
                };

                Ok(CapturedFrame {
                    display_id: this.selected_display_id,
                    width: desc.Width,
                    height: desc.Height,
                    stride,
                    pixel_format: PixelFormat::Bgra8,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    data,
                    cursor: this.metadata.take_pending_cursor(),
                })
            })?;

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

    /// 返回 DXGI 实际光标元数据形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        DxgiScreenCapturer::cursor_capture_mode(self)
    }

    /// 应用光标形态并返回真实值，不假装支持视频内嵌光标。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        DxgiScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}
