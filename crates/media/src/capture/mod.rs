//! Screen capture strategy abstraction, multi-display enumeration factory and graceful degradation
//! entry.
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

/// Blacklist of generic Windows placeholder display names (case-insensitive); on a match it falls
/// back to `None` and lets the upper layer show the normalized index.
const GENERIC_MONITOR_PLACEHOLDERS: &[&str] = &[
    "generic pnp monitor",
    "generic non-pnp monitor",
    "default monitor",
    "通用即插即用监视器",
    "通用非即插即用监视器",
    "默认监视器",
];

/// Returns whether a display adapter or display's readable description string belongs to a virtual
/// display driver (case-insensitive).
///
/// Design and constraints:
/// - fully retires the old match table of broad short substrings like
///   `"idd"`/`"vdd"`/`"sdd"`/`"mtt"`,
///   delegating directly to the domain layer's single source of truth
///   `nndesk_domain::classify_virtual_driver(device_string, "")`;
/// - only the description string is passed (`device_id = ""`), so callers cannot mistakenly match a
///   physical display's hardware PnP ID as a description string.
pub fn is_virtual_display_device_string(device_string: &str) -> bool {
    nndesk_domain::classify_virtual_driver(device_string, "").is_some()
}

/// Returns whether a DXGI adapter is the plain `Microsoft Basic Render Driver` fallback software
/// rasterizer adapter (rather than an IddCx virtual display adapter).
///
/// Design: delegates to the domain layer's single source of truth function, keeping the basic
/// software renderer filtering of `nndesk-media` capture enumeration and `nndesk-infrastructure`
/// resolution switching
/// strictly identical.
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    nndesk_domain::is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
}

/// Decides whether a single DXGI output attached to the desktop should be included in the usable
/// display topology list.
///
/// Trade-off: delegates directly to `nndesk_domain::should_include_dxgi_adapter_output`, ensuring
/// the two-pass enumeration dedups by lowercase `DeviceName`
/// and filters out a non-virtual plain `Microsoft Basic Render Driver` when other active outputs
/// exist.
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

/// Combines the DXGI adapter description, the GDI adapter `(device_string, device_id)` and the
/// `0..16` child monitor records
/// to decide `(is_virtual, fallback_model_name)` precisely.
///
/// Root-cause fix constraints:
/// - the child monitor list must be filtered through `nndesk_domain::select_active_gdi_monitor` to
///   real active entries with `DISPLAY_DEVICE_ACTIVE` (`0x0000_0001`),
///   fully masking inactive leftover virtual display entries at `mon_idx = 0`;
/// - adapters and active monitors are classified precisely and uniformly with
///   `nndesk_domain::classify_virtual_driver(device_string, device_id)`.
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

/// Normalizes display friendly model names extracted from EDID / Win32 CCD (such as `Q27G2G3R4B`),
/// automatically removing leading/trailing whitespace, NUL characters and generic system
/// placeholder names (such as `Generic PnP Monitor`).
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

/// Clamps the raw display scale percentage to `100..=300`, snapping to the nearest standard Windows
/// step
/// (`100/125/150/175/200/225/250/300`) when within 3% of it.
///
/// Trade-off: non-standard scales the user set explicitly (such as 110%, 135%) are kept, only
/// removing the +/-1~3% jitter from rounding
/// the physical/logical pixel ratio.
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

/// Estimates the scale percentage from the display mode's physical width and the desktop logical
/// width, normalized by snapping to standard steps.
///
/// Falls back conservatively to `100` when either width is 0 or the physical width is not larger
/// than the logical width.
pub fn compute_display_scale_percent(physical_width: u32, logical_width: u32) -> u16 {
    if physical_width == 0 || logical_width == 0 || physical_width <= logical_width {
        return 100;
    }
    let raw = ((u64::from(physical_width) * 100 + u64::from(logical_width / 2))
        / u64::from(logical_width)) as u32;
    normalize_display_scale_percent(raw)
}

/// Cross-checks the geometry of DXGI `DesktopCoordinates` against GDI
/// `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)`,
/// returning the final authoritative `(x, y, width, height)`.
///
/// Root-cause fix and constraints:
/// - Windows DPI scaling (`>= 100%`) can only make the logical `DesktopCoordinates` of a
///   non-DPI-aware process smaller than or equal to the `DEVMODEW` physical size,
///   never larger than `DEVMODEW`;
/// - so whenever `dxgi_w == 0 || dxgi_h == 0 || dxgi_w > dm_w || dxgi_h > dm_h` appears (for
///   example at the moment of an MttVDD virtual display switch
///   DXGI still holds a stale `3456x2234` while GDI has actually fallen back to `1920x1080`), the
///   real current mode from `DEVMODEW` must be used immediately.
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

/// Decides whether a display's broadcast topology size has drifted from the frame size actually
/// captured by the media pipeline (ignoring 1px odd/even alignment differences).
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

/// Virtual display polling geometry stability tracker: requires the same non-zero geometry
/// signature
/// `(id, name, x, y, width, height, refresh_hz)` to be observed `required_streak` times in a row
/// before judging the mode settled, absorbing transient fake resolutions during MttVDD driver
/// reloads/mode switches or Windows mode fallbacks (such as `3456x2234` flashing back to
/// `1920x1080`).
#[derive(Clone, Debug)]
pub struct VirtualDisplaySettleTracker {
    required_streak: usize,
    last_signature: Option<(u16, String, i32, i32, u32, u32, u16)>,
    streak: usize,
}

impl VirtualDisplaySettleTracker {
    /// Builds a virtual display polling tracker with the given consecutive stability threshold (at
    /// least 1).
    pub fn new(required_streak: usize) -> Self {
        Self {
            required_streak: required_streak.max(1),
            last_signature: None,
            streak: 0,
        }
    }

    /// Feeds this round's matched virtual display snapshot; returns `true` only when the geometry
    /// is valid and stable consecutively up to the threshold.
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

/// Screen capture backend strategy enum.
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
    /// Returns the unified capture backend short label for the protocol `PeerCapabilitiesExt` and
    /// the diagnostics panel.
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

/// Decides whether an error means DXGI / D3D11 desktop capture is explicitly unsupported
/// (`0x887A0004` / `D3D11CreateDevice` failure and so on),
/// so the composition root can short-circuit immediately past later redundant DXGI attempts when
/// the first VRAM zero-copy path is blocked, avoiding stacking several rounds of retry time.
pub fn is_dxgi_capture_unsupported_error(err: &AppError) -> bool {
    nndesk_application::is_graphics_capture_unsupported_reason(&err.to_string())
}

/// Decides whether a Windows DXGI capturer initialization failure should degrade transparently to
/// the native GDI (`BitBlt`) capture backend.
///
/// Design constraints and trade-offs:
/// - a `display_id` that clearly does not exist (`AppError::NotFound`) does not degrade, keeping
///   the call semantics honest;
/// - lock screen/UAC secure desktop access denial (`0x80070005` / `E_ACCESSDENIED`) does not
///   degrade to GDI (GDI is equally black on a desktop without permission,
///   so it is left to the existing lock screen hint and system service guidance);
/// - every other D3D11 / DXGI unsupported or creation failure (such as `0x887A0004`, or
///   `D3D11CreateDevice` / `DuplicateOutput` failing)
///   degrades transparently to GDI, so RDP, virtual machines, basic display drivers and abnormal
///   dual GPU routing all still display.
pub fn should_fallback_windows_dxgi_to_gdi(err: &AppError) -> bool {
    if matches!(err, AppError::NotFound(_)) {
        return false;
    }
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    // Stays a single source of truth with the DXGI error classification: lock screen/secure desktop
    // (E_ACCESSDENIED) and transient desktop switch/session reconnect errors
    // are handled by the delayed recovery mechanism, never degrading to GDI that equally cannot
    // reach the secure desktop; all other compatibility/adapter errors are allowed to degrade.
    let is_transient_desktop_access = lower.contains("0x80070005")
        || lower.contains("0x887a0026")
        || lower.contains("0x887a0028")
        || lower.contains("e_accessdenied")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || lower.contains("access_lost")
        || lower.contains("session_disconnected")
        || lower.contains("secure desktop")
        || raw.contains("拒绝访问")
        || raw.contains("安全桌面");
    if is_transient_desktop_access {
        return false;
    }
    true
}

/// A paired combination of the host's screen capturer and keyboard/mouse input injector (sharing
/// the same Portal session automatically under Linux Wayland).
pub struct HostCaptureAndInput {
    pub backend: CaptureBackendKind,
    pub capturer: Box<dyn ScreenCapturer>,
    pub injector: Box<dyn InputInjector>,
}

/// Screen capture factory: instantiates the platform's native zero-copy/hardware desktop capture
/// strategy first, returning a clear diagnosis on failure.
pub struct CaptureFactory;

impl CaptureFactory {
    /// Enumerates every capturable physical and virtual display on the current host.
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
                    // Avoids popping up the Portal authorization prompt early during Wayland
                    // startup; if XWayland exported DISPLAY it tries a read-only XRandR topology.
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

    /// Creates a screen capturer for the given display (`None` means the primary), excluding the
    /// cursor by default to avoid double cursors.
    pub fn create(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        Self::create_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// Creates the capturer and applies the requested cursor mode before the first frame; Wayland
    /// uses that mode directly in its first Portal negotiation.
    /// The returned capturer's real degraded value should be read through `cursor_capture_mode()`,
    /// never assuming the request took effect as-is.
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

    /// Creates a capturer with the platform's default capability and no cursor mode configured,
    /// only for the unified entry above to configure before the first frame.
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
                    "This platform has no native screen capturer yet",
                )),
            ))
        }
    }

    /// Creates the host's screen capturer and keyboard/mouse input injector as a pair in one go:
    /// in a Linux Wayland session they explicitly share the same `WaylandPortalSharedSession`
    /// (preferring the prompt-free `/dev/uinput`,
    /// otherwise reusing the same Portal `RemoteDesktop` session), fully removing a second
    /// authorization prompt; on other platforms the latest display topology is synced
    /// automatically.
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

    /// Creates the capturer and input injector, ensuring that under Wayland both share the same
    /// Portal session with the negotiated cursor mode.
    /// If a cross-mode migration is needed at runtime, the whole set should be destroyed and
    /// rebuilt through this entry, never replacing just one side.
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

    /// Creates a capture/input pair whose cursor mode is not yet unified, configured only by the
    /// entry above before returning.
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
