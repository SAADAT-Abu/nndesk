//! Windows D3D11 设备分级降级策略、DXGI → GDI 透明降级判定、真实后端短标签透传与 GDI 采集器回归测试。
//!
//! 永久锁死 Issue #2 根因（`D3D11CreateDevice` 强制 `VIDEO_SUPPORT` 且仅限 FL 11_x 引发 `0x887A0004`）
//! 及同类 RDP / 虚拟机 / 基础显示驱动场景下的采集降级闭环。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{thread, time::Duration};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CaptureBackendKind, HostMediaConfig, HostMediaRunner, is_dxgi_capture_unsupported_error,
    should_fallback_windows_dxgi_to_gdi,
};

struct LabeledMockCapturer(&'static str);

impl ScreenCapturer for LabeledMockCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        thread::sleep(Duration::from_millis(5));
        Ok(CaptureOutcome::Unchanged)
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some(self.0)
    }
}

struct DummyEncoder;

impl VideoEncoder for DummyEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 100,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 验证全平台 `CaptureBackendKind::short_label` 映射唯一且包含 Windows GDI 降级标签。
#[test]
fn capture_backend_kind_short_labels_include_win_gdi() {
    assert_eq!(
        CaptureBackendKind::DxgiDesktopDuplication.short_label(),
        "DXGI"
    );
    assert_eq!(CaptureBackendKind::WinGdi.short_label(), "GDI");
    assert_eq!(CaptureBackendKind::MacScreenCaptureKit.short_label(), "SCK");
    assert_eq!(
        CaptureBackendKind::LinuxWaylandPipeWire.short_label(),
        "PipeWire"
    );
    assert_eq!(CaptureBackendKind::LinuxX11Shm.short_label(), "X11");
    assert_eq!(CaptureBackendKind::Stub.short_label(), "Stub");
}

/// 验证 DXGI → GDI 透明降级判定：对 `0x887A0004` / `D3D11CreateDevice` 放行降级，
/// 对锁屏/安全桌面权限拒绝（`0x80070005`）与不存在的显示器 ID 严禁误降级。
#[test]
fn windows_dxgi_to_gdi_fallback_policy_protects_access_denied_and_not_found() {
    let unsupported = AppError::Media(
        "D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)".to_owned(),
    );
    assert!(should_fallback_windows_dxgi_to_gdi(&unsupported));
    assert!(is_dxgi_capture_unsupported_error(&unsupported));

    let dup_unsupported = AppError::Media("DuplicateOutput 失败：0x887A0004".to_owned());
    assert!(should_fallback_windows_dxgi_to_gdi(&dup_unsupported));
    assert!(is_dxgi_capture_unsupported_error(&dup_unsupported));

    let access_denied =
        AppError::Media("DuplicateOutput 失败：Access is denied. (0x80070005)".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&access_denied));
    assert!(!is_dxgi_capture_unsupported_error(&access_denied));

    let not_found = AppError::NotFound("未找到 DXGI 显示器 #9".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&not_found));
}

/// 验证 `HostMediaRunner::spawn_with_capturer_builder` 同步透传采集器真实后端短标签（如 `"GDI"`），
/// 杜绝组合根在发生降级后仍虚假上报 `"DXGI"`。
#[test]
fn host_media_runner_propagates_honest_capture_backend_label() {
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        || Ok(Box::new(LabeledMockCapturer("GDI"))),
        Box::new(DummyEncoder),
        HostMediaConfig::default(),
        None,
    )
    .expect("应成功拉起带真实后端标签的媒体运行器");
    assert_eq!(runner.capture_backend_label(), Some("GDI"));
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("优雅停止成功");
}

/// Windows 回归测试：锁定 `D3D11CreateDevice` 三级标志降级梯队（含无 `VIDEO_SUPPORT` 与无特殊标志兜底）
/// 及 `11_1..9_1` 全特性级别覆盖，防止再次退化为强制 `VIDEO_SUPPORT` + 仅 `11_x`。
#[cfg(windows)]
#[test]
fn d3d11_capture_device_tiers_include_no_video_and_legacy_feature_levels() {
    use nndesk_media::{d3d11_capture_device_creation_tiers, d3d11_capture_feature_level_values};

    let tiers = d3d11_capture_device_creation_tiers();
    assert!(tiers.len() >= 3, "必须提供至少三级 D3D11 设备创建降级梯队");
    assert!(tiers[0].requires_video_support && tiers[0].requires_bgra_support);
    assert!(
        !tiers[1].requires_video_support && tiers[1].requires_bgra_support,
        "第二梯队必须剥离 VIDEO_SUPPORT 以兼容虚拟机与基础显示驱动"
    );
    assert_eq!(tiers[2].flags_bits, 0, "最终梯队必须支持零标志兜底");

    let levels = d3d11_capture_feature_level_values();
    assert!(levels.contains(&0xb100), "应包含 D3D_FEATURE_LEVEL_11_1");
    assert!(levels.contains(&0xb000), "应包含 D3D_FEATURE_LEVEL_11_0");
    assert!(levels.contains(&0xa100), "应包含 D3D_FEATURE_LEVEL_10_1");
    assert!(levels.contains(&0xa000), "应包含 D3D_FEATURE_LEVEL_10_0");
    assert!(levels.contains(&0x9300), "应包含 D3D_FEATURE_LEVEL_9_3");
    assert!(levels.contains(&0x9100), "应包含 D3D_FEATURE_LEVEL_9_1");
}

/// Windows 回归测试：启动重试预算耗尽后，持续 `DXGI_ERROR_UNSUPPORTED (0x887A0004)` 必须交还上层降级 GDI，
/// 而锁屏 `0x80070005`、`ACCESS_LOST` 与息屏无输出（`None`）继续进入延迟恢复态。
#[cfg(windows)]
#[test]
fn dxgi_startup_recovery_policy_releases_persistent_unsupported_for_gdi_fallback() {
    use nndesk_media::{
        HRESULT_DXGI_ERROR_ACCESS_LOST, HRESULT_DXGI_ERROR_UNSUPPORTED, HRESULT_E_ACCESSDENIED,
        should_defer_dxgi_startup_recovery_for_hresult,
    };

    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_DXGI_ERROR_UNSUPPORTED)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_E_ACCESSDENIED)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_DXGI_ERROR_ACCESS_LOST)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(true, None));
    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        false,
        Some(HRESULT_E_ACCESSDENIED)
    ));
}

/// Windows 实机回归测试：验证 GDI 降级采集器可枚举显示器、诚实上报 `"GDI"` 标签并安全抓取或回报桌面过渡态。
#[cfg(windows)]
#[test]
fn win_gdi_capturer_smoke_enumerates_and_captures_safely() {
    use nndesk_media::{FrameBufferPool, WinGdiScreenCapturer, enumerate_gdi_displays};

    let gdi_displays = enumerate_gdi_displays();
    if gdi_displays.is_empty() {
        // 无头 CI 沙箱无桌面度量时跳过抓帧，仅保证枚举不崩溃。
        return;
    }
    let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
    let mut capturer =
        WinGdiScreenCapturer::new(None, pool).expect("应成功构造 Windows GDI 采集器");
    assert_eq!(capturer.backend_label(), Some("GDI"));
    let outcome = capturer
        .capture_next(16)
        .expect("GDI 首帧抓取或安全桌面降级均不得返回硬错");
    match outcome {
        CaptureOutcome::Frame(frame) => {
            assert!(frame.width >= 2 && frame.height >= 2);
            assert_eq!(
                frame.data.len(),
                (frame.stride as usize) * (frame.height as usize)
            );
            assert!(
                frame.data.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
                "单遍 BGRA 复制后全部像素 Alpha 通道应为 0xFF"
            );
        }
        CaptureOutcome::Unchanged | CaptureOutcome::AccessLost => {}
    }
}
