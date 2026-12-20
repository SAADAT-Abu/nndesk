//! 屏幕采集策略抽象、多显示器枚举工厂与优雅降级入口。
//!
//! @author kongweiguang

pub mod cursor;
pub mod display_identity;
pub mod hdr_policy;
#[cfg(target_os = "linux")]
pub mod linux_pipewire_dl;
pub mod linux_session;
#[cfg(target_os = "linux")]
pub mod linux_wayland;
#[cfg(target_os = "linux")]
pub mod linux_x11;
#[cfg(target_os = "macos")]
pub mod mac_sck;
pub mod rotation;
pub mod sck_cursor_state;
pub mod stub;
pub mod win_desktop_wake;
#[cfg(windows)]
pub mod win_dxgi;
#[cfg(windows)]
pub mod win_dxgi_bridge;
#[cfg(windows)]
pub mod win_dxgi_enum;
#[cfg(windows)]
pub mod win_dxgi_gpu;
#[cfg(windows)]
pub mod win_dxgi_hdr;
#[cfg(windows)]
pub mod win_dxgi_rotate;
#[cfg(windows)]
pub mod win_gdi;
#[cfg(windows)]
pub mod win_wgc;
#[cfg(windows)]
mod win_wgc_d3d;
pub mod win_wgc_popup;

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector, ScreenCapturer},
};
use nndesk_domain::CursorCaptureMode;

use crate::frame_pool::FrameBufferPool;

pub use nndesk_domain::{MS_BASIC_RENDER_DEVICE_ID, MS_BASIC_RENDER_VENDOR_ID};

/// Windows 通用占位显示器名称黑名单（不区分大小写），命中时回退 `None` 交由上层展示规范序号。
const GENERIC_MONITOR_PLACEHOLDERS: &[&str] = &[
    "generic pnp monitor",
    "generic non-pnp monitor",
    "default monitor",
    "通用即插即用监视器",
    "通用非即插即用监视器",
    "默认监视器",
];

/// 判断显示适配器或显示器可读描述字符串是否属于虚拟显示器驱动（不区分大小写）。
///
/// 设计原因与约束：
/// - 彻底废弃过去含 `"idd"`/`"vdd"`/`"sdd"`/`"mtt"` 等宽泛短子串的匹配表，
///   直接委托领域层唯一真值 `nndesk_domain::classify_virtual_driver(device_string, "")`；
/// - 仅传描述字符串（`device_id = ""`），防止调用方误将物理屏硬件 PnP ID 当作描述字符串匹配。
pub fn is_virtual_display_device_string(device_string: &str) -> bool {
    nndesk_domain::classify_virtual_driver(device_string, "").is_some()
}

/// 判断 DXGI 适配器是否为纯 `Microsoft Basic Render Driver` 兜底软件光栅化适配器（而非 IddCx 虚拟屏适配器）。
///
/// 设计原因：委托领域层唯一真值函数，保证 `nndesk-media` 抓屏枚举与 `nndesk-infrastructure` 分辨率切换
/// 对基础软件渲染器的过滤口径严格一致。
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    nndesk_domain::is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
}

/// 判定单个附着桌面的 DXGI 输出是否应纳入可用显示器拓扑列表。
///
/// 设计取舍：直接委托 `nndesk_domain::should_include_dxgi_adapter_output`，确保双遍枚举按小写 `DeviceName` 去重
/// 并在存在其他活跃输出时过滤非虚拟纯 `Microsoft Basic Render Driver`。
pub fn should_include_dxgi_adapter_output(
    vendor_id: u32,
    device_id: u32,
    adapter_flags: u32,
    adapter_desc: &str,
    is_virtual_output: bool,
    already_claimed_device_name: bool,
    has_other_active_outputs: bool,
) -> bool {
    nndesk_domain::should_include_dxgi_adapter_output(
        vendor_id,
        device_id,
        adapter_flags,
        adapter_desc,
        is_virtual_output,
        already_claimed_device_name,
        has_other_active_outputs,
    )
}

/// 综合 DXGI 适配器描述、GDI 适配器 `(device_string, device_id)` 及 `0..16` 子监视器记录，
/// 精确判定 `(is_virtual, fallback_model_name)`。
///
/// 根因修复约束：
/// - 子监视器列表必须经 `nndesk_domain::select_active_gdi_monitor` 过滤出带有 `DISPLAY_DEVICE_ACTIVE`（`0x0000_0001`）
///   的真实活跃条目，彻底屏蔽 `mon_idx = 0` 上的非活跃残留虚拟屏条目；
/// - 适配器与活跃监视器统一使用 `nndesk_domain::classify_virtual_driver(device_string, device_id)` 精确分类。
pub fn evaluate_output_virtual_and_fallback_label(
    adapter_desc: &str,
    gdi_adapter: Option<(&str, &str)>,
    monitors: &[nndesk_domain::GdiMonitorRecord],
) -> (bool, Option<String>) {
    let mut is_virtual = nndesk_domain::classify_virtual_driver(adapter_desc, "").is_some();
    if let Some((gdi_string, gdi_id)) = gdi_adapter
        && nndesk_domain::classify_virtual_driver(gdi_string, gdi_id).is_some()
    {
        is_virtual = true;
    }

    let mut fallback_label = None;
    if let Some(active_monitor) = nndesk_domain::select_active_gdi_monitor(monitors) {
        if nndesk_domain::classify_virtual_driver(
            &active_monitor.device_string,
            &active_monitor.device_id,
        )
        .is_some()
        {
            is_virtual = true;
        }
        fallback_label = normalize_monitor_model_name(&active_monitor.device_string);
    } else if is_virtual && let Some(first_monitor) = monitors.first() {
        fallback_label = normalize_monitor_model_name(&first_monitor.device_string);
    }

    if fallback_label.is_none() && is_virtual {
        fallback_label = normalize_monitor_model_name(adapter_desc);
    }
    (is_virtual, fallback_label)
}

/// 归一化从 EDID / Win32 CCD 提取的显示器友好型号名称（如 `Q27G2G3R4B`），
/// 自动剔除首尾空白、NUL 字符与系统通用占位名（如 `Generic PnP Monitor`）。
pub fn normalize_monitor_model_name(raw_name: &str) -> Option<String> {
    let cleaned = raw_name.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if cleaned.is_empty() {
        return None;
    }
    if GENERIC_MONITOR_PLACEHOLDERS
        .iter()
        .any(|placeholder| cleaned.eq_ignore_ascii_case(placeholder))
    {
        return None;
    }
    Some(cleaned.to_owned())
}

/// 将原始显示器缩放百分比钳位到 `100..=300`，并在距离 Windows 标准档位
///（`100/125/150/175/200/225/250/300`）不超过 3% 时吸附至最近标准档位。
///
/// 取舍说明：允许保留用户显式设置的非标准缩放（例如 110%、135%），仅消除物理/逻辑像素比值
/// 取整带来的 ±1~3% 抖动误差。
pub fn normalize_display_scale_percent(raw_percent: u32) -> u16 {
    const STANDARD_STEPS: [u16; 8] = [100, 125, 150, 175, 200, 225, 250, 300];
    const SNAP_TOLERANCE: u16 = 3;
    let clamped = raw_percent.clamp(100, 300) as u16;
    if let Some(&nearest) = STANDARD_STEPS
        .iter()
        .min_by_key(|&&step| step.abs_diff(clamped))
        && nearest.abs_diff(clamped) <= SNAP_TOLERANCE
    {
        return nearest;
    }
    clamped
}

/// 根据显示模式物理宽度与桌面逻辑宽度估算缩放百分比，并经由标准档位吸附归一化。
///
/// 当任一宽度为 0 或物理宽度不大于逻辑宽度时保守回退至 `100`。
pub fn compute_display_scale_percent(physical_width: u32, logical_width: u32) -> u16 {
    if physical_width == 0 || logical_width == 0 || physical_width <= logical_width {
        return 100;
    }
    let raw = ((u64::from(physical_width) * 100 + u64::from(logical_width / 2))
        / u64::from(logical_width)) as u32;
    normalize_display_scale_percent(raw)
}

/// 交叉核验 DXGI `DesktopCoordinates` 与 GDI `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 几何尺寸，
/// 返回最终权威 `(x, y, width, height)`。
///
/// 根因修复与约束：
/// - Windows DPI 缩放（`>= 100%`）只可能使非 DPI 感知进程的逻辑 `DesktopCoordinates` 小于或等于 `DEVMODEW` 物理尺寸，
///   绝不可能使 `DesktopCoordinates` 大于 `DEVMODEW`；
/// - 因此一旦出现 `dxgi_w == 0 || dxgi_h == 0 || dxgi_w > dm_w || dxgi_h > dm_h`（例如 MttVDD 虚拟屏切换瞬间
///   DXGI 仍残留 `3456x2234` 而 GDI 实际已回落为 `1920x1080`），必须立即采用 `DEVMODEW` 的真实当前模式。
pub const fn resolve_dxgi_output_geometry(
    dxgi_rect: (i32, i32, u32, u32),
    devmode_rect: Option<(i32, i32, u32, u32)>,
) -> (i32, i32, u32, u32) {
    if let Some((dm_x, dm_y, dm_w, dm_h)) = devmode_rect
        && dm_w > 0
        && dm_h > 0
        && (dxgi_rect.2 == 0 || dxgi_rect.3 == 0 || dxgi_rect.2 > dm_w || dxgi_rect.3 > dm_h)
    {
        return (dm_x, dm_y, dm_w, dm_h);
    }
    dxgi_rect
}

/// 判定某块显示器的已广播拓扑尺寸与媒体管线实际采集帧尺寸是否发生漂移（忽略奇偶像素 1px 对齐差异）。
pub const fn is_display_resolution_drifted(
    cached_w: u32,
    cached_h: u32,
    captured_w: u32,
    captured_h: u32,
) -> bool {
    if cached_w == 0 || cached_h == 0 || captured_w == 0 || captured_h == 0 {
        return false;
    }
    (cached_w & !1) != (captured_w & !1) || (cached_h & !1) != (captured_h & !1)
}

/// 虚拟显示器轮询几何稳定追踪器：要求连续 `required_streak` 次观测到同一非零几何签名
/// `(id, name, x, y, width, height, refresh_hz)` 后才判定模式已落稳，吸收 MttVDD 驱动
/// 重载/模式切换或 Windows 模式回退期间的瞬态假分辨率（如 `3456x2234` 闪回 `1920x1080`）。
#[derive(Clone, Debug)]
pub struct VirtualDisplaySettleTracker {
    required_streak: usize,
    last_signature: Option<(u16, String, i32, i32, u32, u32, u16)>,
    streak: usize,
}

impl VirtualDisplaySettleTracker {
    /// 构造指定连续稳定次数阈值的虚拟屏轮询追踪器（至少为 1）。
    pub fn new(required_streak: usize) -> Self {
        Self {
            required_streak: required_streak.max(1),
            last_signature: None,
            streak: 0,
        }
    }

    /// 喂入本轮命中的虚拟屏快照；仅当几何尺寸有效且连续稳定达到阈值时返回 `true`。
    pub fn observe(&mut self, found: Option<&DisplayInfo>) -> bool {
        let Some(info) = found.filter(|d| d.width > 0 && d.height > 0) else {
            self.last_signature = None;
            self.streak = 0;
            return false;
        };
        let sig = (
            info.id,
            info.name.to_ascii_lowercase(),
            info.x,
            info.y,
            info.width,
            info.height,
            info.refresh_hz,
        );
        if self.last_signature.as_ref() == Some(&sig) {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.last_signature = Some(sig);
            self.streak = 1;
        }
        self.streak >= self.required_streak
    }
}

/// 屏幕采集后端策略枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CaptureBackendKind {
    DxgiDesktopDuplication,
    WinGdi,
    MacScreenCaptureKit,
    LinuxWaylandPipeWire,
    LinuxX11Shm,
    Stub,
}

impl CaptureBackendKind {
    /// 返回面向协议 `PeerCapabilitiesExt` 与诊断面板的统一采集后端短标签。
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::DxgiDesktopDuplication => "DXGI",
            Self::WinGdi => "GDI",
            Self::MacScreenCaptureKit => "SCK",
            Self::LinuxWaylandPipeWire => "PipeWire",
            Self::LinuxX11Shm => "X11",
            Self::Stub => "Stub",
        }
    }
}

/// 判定错误是否属于 DXGI / D3D11 桌面采集明确不支持（`0x887A0004` / `D3D11CreateDevice` 失败等），
/// 供组合根在首个 VRAM 零拷贝路径遇阻时立即短路跳过后续冗余 DXGI 尝试，避免叠加多轮重试耗时。
pub fn is_dxgi_capture_unsupported_error(err: &AppError) -> bool {
    nndesk_application::is_graphics_capture_unsupported_reason(&err.to_string())
}

/// 判定 Windows DXGI 采集器初始化失败时是否应透明降级至原生 GDI (`BitBlt`) 采集后端。
///
/// 设计约束与取舍：
/// - 明确不存在的 `display_id`（`AppError::NotFound`）不降级，保持调用语义诚实；
/// - 锁屏/UAC 安全桌面访问拒绝（`0x80070005` / `E_ACCESSDENIED`）不降级 GDI（GDI 在无权限桌面同样黑屏，
///   应交由既有锁屏提示与系统服务引导处理）；
/// - 其余 D3D11 / DXGI 不支持或创建失败（如 `0x887A0004`、`D3D11CreateDevice` / `DuplicateOutput` 失败）
///   全部透明降级 GDI，确保 RDP、虚拟机、基础显示驱动与双显卡异常路由均能正常出画。
pub fn should_fallback_windows_dxgi_to_gdi(err: &AppError) -> bool {
    if matches!(err, AppError::NotFound(_)) {
        return false;
    }
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    // 与 DXGI 错误分类保持单一真值：锁屏/安全桌面（E_ACCESSDENIED）与桌面切换/会话重连瞬态错误
    // 由延迟恢复机制处理，绝不降级到同样无法访问安全桌面的 GDI；其余兼容/适配器错误一律允许降级。
    let is_transient_desktop_access = lower.contains("0x80070005")
        || lower.contains("0x887a0026")
        || lower.contains("0x887a0028")
        || lower.contains("e_accessdenied")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || lower.contains("access_lost")
        || lower.contains("session_disconnected")
        || raw.contains("拒绝访问")
        || raw.contains("安全桌面");
    if is_transient_desktop_access {
        return false;
    }
    true
}

/// 配对构造的被控端屏幕采集器与键鼠输入注入器组合（在 Linux Wayland 下自动共享同一 Portal 会话）。
pub struct HostCaptureAndInput {
    pub backend: CaptureBackendKind,
    pub capturer: Box<dyn ScreenCapturer>,
    pub injector: Box<dyn InputInjector>,
}

/// 屏幕采集工厂：按平台优先实例化原生零拷贝/硬件桌面采集策略，失败时返回清晰诊断。
pub struct CaptureFactory;

impl CaptureFactory {
    /// 枚举当前主机所有可采集的物理与虚拟显示器。
    pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, AppError> {
        #[cfg(windows)]
        {
            match win_dxgi::enumerate_dxgi_displays() {
                Ok(displays) if !displays.is_empty() => Ok(displays),
                Ok(_) | Err(_) => Ok(win_gdi::enumerate_gdi_displays()),
            }
        }
        #[cfg(target_os = "macos")]
        {
            mac_sck::enumerate_macos_displays()
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend() {
                Ok(linux_session::LinuxDisplayBackend::Wayland) => {
                    if let Some(session) = linux_wayland::active_wayland_portal_session() {
                        return Ok(session
                            .streams
                            .iter()
                            .enumerate()
                            .map(|(idx, s)| s.to_display_info(idx == 0))
                            .collect());
                    }
                    // Wayland 启动期避免提前弹出 Portal 授权框；若 XWayland 导出了 DISPLAY 则尝试只读 XRandR 拓扑。
                    if std::env::var_os("DISPLAY").is_some()
                        && let Ok(displays) = linux_x11::enumerate_x11_displays()
                    {
                        return Ok(displays);
                    }
                    Ok(Vec::new())
                }
                Ok(linux_session::LinuxDisplayBackend::X11) => linux_x11::enumerate_x11_displays(),
                Err(diag) => Err(AppError::Media(diag)),
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Ok(Vec::new())
        }
    }

    /// 创建指定显示器（`None` 表示主屏）的屏幕采集器，默认排除光标以避免双光标。
    pub fn create(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        Self::create_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// 创建采集器并在首帧前应用请求的光标形态；Wayland 在首次 Portal 协商时直接使用该模式。
    /// 返回的采集器应通过 `cursor_capture_mode()` 读取真实降级值，不应假定请求必然原样生效。
    pub fn create_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        mode: CursorCaptureMode,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(target_os = "linux")]
        if matches!(
            linux_session::detect_current_linux_display_backend(),
            Ok(linux_session::LinuxDisplayBackend::Wayland)
        ) {
            let capturer =
                linux_wayland::WaylandPortalCapturer::new_with_cursor_mode(display_id, pool, mode)?;
            return Ok((CaptureBackendKind::LinuxWaylandPipeWire, Box::new(capturer)));
        }
        let (backend, mut capturer) = Self::create_unconfigured(display_id, pool)?;
        capturer.set_cursor_capture_mode(mode)?;
        Ok((backend, capturer))
    }

    /// 按平台默认能力创建未配置光标形态的采集器，仅供上述统一入口在首帧前完成配置。
    fn create_unconfigured(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(windows)]
        {
            if win_desktop_wake::is_windows_remote_session() {
                tracing::info!(
                    "检测到 Windows 远程桌面（RDP）会话，跳过不支持的 DXGI 桌面复制并直接启用 GDI 屏幕采集"
                );
                let gdi_capturer = win_gdi::WinGdiScreenCapturer::new(display_id, pool)?;
                return Ok((CaptureBackendKind::WinGdi, Box::new(gdi_capturer)));
            }
            match win_dxgi::DxgiScreenCapturer::new(display_id, pool.clone()) {
                Ok(capturer) => Ok((
                    CaptureBackendKind::DxgiDesktopDuplication,
                    Box::new(capturer),
                )),
                Err(dxgi_err) if should_fallback_windows_dxgi_to_gdi(&dxgi_err) => {
                    tracing::warn!(
                        error = %dxgi_err,
                        "DXGI 桌面复制初始化不支持或失败，自动透明降级至 Windows GDI 屏幕采集"
                    );
                    match win_gdi::WinGdiScreenCapturer::new(display_id, pool) {
                        Ok(gdi_capturer) => {
                            Ok((CaptureBackendKind::WinGdi, Box::new(gdi_capturer)))
                        }
                        Err(gdi_err) => {
                            tracing::warn!(error = %gdi_err, "Windows GDI 降级采集初始化同样失败");
                            Err(dxgi_err)
                        }
                    }
                }
                Err(dxgi_err) => Err(dxgi_err),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let capturer = mac_sck::MacSckScreenCapturer::new(display_id, pool)?;
            Ok((CaptureBackendKind::MacScreenCaptureKit, Box::new(capturer)))
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxWaylandPipeWire, Box::new(capturer)))
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxX11Shm, Box::new(capturer)))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = (display_id, pool);
            Ok((
                CaptureBackendKind::Stub,
                Box::new(stub::StubScreenCapturer::new(
                    "当前平台尚未实现原生屏幕采集器",
                )),
            ))
        }
    }

    /// 一次性配对创建被控端屏幕采集器与键鼠输入注入器：
    /// 在 Linux Wayland 会话中显式共享同一 `WaylandPortalSharedSession`（优先零弹窗 `/dev/uinput`，
    /// 否则复用同一 Portal `RemoteDesktop` 会话），彻底消除二次弹窗授权；其余平台自动同步最新显示器拓扑。
    pub fn create_host_capture_and_input(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<HostCaptureAndInput, AppError> {
        Self::create_host_capture_and_input_with_cursor_mode(
            display_id,
            pool,
            CursorCaptureMode::Excluded,
        )
    }

    /// 创建采集器与输入注入器，并确保 Wayland 二者共享同一份已协商光标形态的 Portal 会话。
    /// 运行期如需跨模式迁移，应整组销毁后调用此入口重建，不应只替换其中一侧。
    pub fn create_host_capture_and_input_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        mode: CursorCaptureMode,
    ) -> Result<HostCaptureAndInput, AppError> {
        #[cfg(target_os = "linux")]
        if matches!(
            linux_session::detect_current_linux_display_backend(),
            Ok(linux_session::LinuxDisplayBackend::Wayland)
        ) {
            let capturer =
                linux_wayland::WaylandPortalCapturer::new_with_cursor_mode(display_id, pool, mode)?;
            let shared_session = capturer.shared_session();
            let displays = capturer.displays().unwrap_or_default();
            let injector = crate::input::InputInjectorFactory::create_for_wayland_session(
                shared_session,
                displays,
            )?;
            return Ok(HostCaptureAndInput {
                backend: CaptureBackendKind::LinuxWaylandPipeWire,
                capturer: Box::new(capturer),
                injector,
            });
        }
        let mut paired = Self::create_host_capture_and_input_unconfigured(display_id, pool)?;
        paired.capturer.set_cursor_capture_mode(mode)?;
        Ok(paired)
    }

    /// 创建尚未统一光标形态的采集输入对，仅由上述入口在返回前完成配置。
    fn create_host_capture_and_input_unconfigured(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<HostCaptureAndInput, AppError> {
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    let shared_session = capturer.shared_session();
                    let displays = capturer.displays().unwrap_or_default();
                    let injector = crate::input::InputInjectorFactory::create_for_wayland_session(
                        shared_session,
                        displays,
                    )?;
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxWaylandPipeWire,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    let displays = capturer.displays().unwrap_or_default();
                    let injector =
                        Box::new(crate::input::linux_xtest::X11XTestInjector::new(displays)?);
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxX11Shm,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (backend, capturer) = Self::create_unconfigured(display_id, pool)?;
            let displays = capturer
                .displays()
                .unwrap_or_else(|_| Self::enumerate_displays().unwrap_or_default());
            let injector = crate::input::InputInjectorFactory::create(displays)?;
            Ok(HostCaptureAndInput {
                backend,
                capturer,
                injector,
            })
        }
    }
}
