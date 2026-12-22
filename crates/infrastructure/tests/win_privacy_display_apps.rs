//! 隐私防窥模式切换、会前静音精准还原、物理分辨率/DPI 缩放纯逻辑与已安装应用扫描集成测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::ports::system::{
    DisplayModeDescriptor, HostPowerControlPort, InstalledAppDescriptor,
};
use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    DisplayModeCandidate, DisplayRestoreTracker, InfraError, MAX_DISCOVERED_APPS,
    SystemControlAdapter, SystemControlBackend, compute_relative_dpi_scale,
    discover_apps_from_dirs, filter_and_sort_display_modes, infer_app_icon_key,
    linux_host_capabilities, mac_host_capabilities, select_closest_physical_mode,
    validate_launch_path, windows_host_capabilities,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 记录精细 `PrivacyScreenMode` 与宿主机静音状态转换的零副作用模拟后端。
#[derive(Default)]
struct ModeRecordingBackend {
    privacy_modes: Mutex<Vec<PrivacyScreenMode>>,
    mute_calls: Mutex<Vec<bool>>,
    host_muted: AtomicBool,
}

impl ModeRecordingBackend {
    fn privacy_history(&self) -> Result<Vec<PrivacyScreenMode>, Box<dyn Error>> {
        let guard = self.privacy_modes.lock().map_err(|_| "lock poisoned")?;
        Ok(guard.clone())
    }

    fn mute_history(&self) -> Result<Vec<bool>, Box<dyn Error>> {
        let guard = self.mute_calls.lock().map_err(|_| "lock poisoned")?;
        Ok(guard.clone())
    }
}

impl SystemControlBackend for ModeRecordingBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode(mode)
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let mut guard = self
            .privacy_modes
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "mock lock poisoned".to_owned(),
            })?;
        guard.push(mode);
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        let prev = self.host_muted.swap(muted, Ordering::SeqCst);
        let mut guard = self
            .mute_calls
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "mock lock poisoned".to_owned(),
            })?;
        guard.push(muted);
        Ok(prev)
    }
}

/// 验证 `PrivacyScreenMode` 精细切换：`set_privacy_screen(true)` 默认委托 `BlackoutCurtain`，
/// `MonitorPowerOff` 精确透传，且守卫退出时自动归位 `Off`。
#[test]
fn privacy_screen_mode_transitions_and_default_blackout_curtain_delegation() -> TestResult {
    let backend = Arc::new(ModeRecordingBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());
    let port: Arc<dyn HostPowerControlPort> = Arc::new(adapter.clone());

    {
        let _guard = adapter.session_guard();
        assert_eq!(adapter.privacy_screen_mode(), PrivacyScreenMode::Off);

        port.set_privacy_screen(true)?;
        assert_eq!(
            adapter.privacy_screen_mode(),
            PrivacyScreenMode::BlackoutCurtain
        );
        assert!(adapter.is_privacy_screen_enabled());

        port.set_privacy_mode(PrivacyScreenMode::MonitorPowerOff)?;
        assert_eq!(
            adapter.privacy_screen_mode(),
            PrivacyScreenMode::MonitorPowerOff
        );
    }

    assert_eq!(adapter.privacy_screen_mode(), PrivacyScreenMode::Off);
    assert!(!adapter.is_privacy_screen_enabled());
    assert_eq!(
        backend.privacy_history()?,
        vec![
            PrivacyScreenMode::BlackoutCurtain,
            PrivacyScreenMode::MonitorPowerOff,
            PrivacyScreenMode::Off,
        ]
    );
    Ok(())
}

/// 验证 `HostPowerControlPort::restore_host_audio_state()` 精确按会前原态恢复：
/// 会前本就静音（`original_host_muted == Some(true)`）时保持静音，绝不盲目取消静音；
/// 会前未静音（`Some(false)`）时自动取消静音；未接管时幂等空操作。
#[test]
fn restore_host_audio_state_preserves_pre_session_muted_host() -> TestResult {
    // 场景 A：会前宿主机本就静音（true）
    let premuted_backend = Arc::new(ModeRecordingBackend {
        host_muted: AtomicBool::new(true),
        ..Default::default()
    });
    let premuted_adapter = SystemControlAdapter::with_backend(premuted_backend.clone());
    let premuted_port: Arc<dyn HostPowerControlPort> = Arc::new(premuted_adapter.clone());

    premuted_port.set_host_audio_muted(true)?;
    assert_eq!(premuted_adapter.original_host_audio_muted(), Some(true));
    premuted_port.restore_host_audio_state()?;
    assert!(premuted_backend.host_muted.load(Ordering::SeqCst));
    assert_eq!(premuted_adapter.original_host_audio_muted(), None);
    assert_eq!(premuted_backend.mute_history()?, vec![true, true]);

    // 二次调用保持幂等，不再写入后端。
    premuted_port.restore_host_audio_state()?;
    assert_eq!(premuted_backend.mute_history()?.len(), 2);

    // 场景 B：会前宿主机未静音（false）
    let unmuted_backend = Arc::new(ModeRecordingBackend::default());
    let unmuted_adapter = SystemControlAdapter::with_backend(unmuted_backend.clone());
    let unmuted_port: Arc<dyn HostPowerControlPort> = Arc::new(unmuted_adapter.clone());

    unmuted_port.set_host_audio_muted(true)?;
    assert_eq!(unmuted_adapter.original_host_audio_muted(), Some(false));
    assert!(unmuted_backend.host_muted.load(Ordering::SeqCst));

    unmuted_port.restore_host_audio_state()?;
    assert!(!unmuted_backend.host_muted.load(Ordering::SeqCst));
    assert_eq!(unmuted_adapter.original_host_audio_muted(), None);
    assert_eq!(unmuted_backend.mute_history()?, vec![true, false]);

    // 场景 C：会话从未动过静音，restore_host_audio_state 严格不触碰后端。
    let untouched_backend = Arc::new(ModeRecordingBackend {
        host_muted: AtomicBool::new(true),
        ..Default::default()
    });
    let untouched_port: Arc<dyn HostPowerControlPort> = Arc::new(
        SystemControlAdapter::with_backend(untouched_backend.clone()),
    );
    untouched_port.restore_host_audio_state()?;
    assert!(untouched_backend.mute_history()?.is_empty());
    assert!(untouched_backend.host_muted.load(Ordering::SeqCst));
    Ok(())
}

/// 验证 Windows / macOS / Linux 能力矩阵的新增字段诚实准确，杜绝假开关。
#[test]
fn platform_capabilities_expose_accurate_new_feature_flags() {
    let win_caps = windows_host_capabilities(false, false);
    assert!(win_caps.supports_mic_passthrough);
    assert!(win_caps.supports_display_mode_switch);
    assert!(win_caps.supports_display_scale_switch);
    assert!(win_caps.supports_quick_launch);

    let mac_caps = mac_host_capabilities(Vec::new());
    assert!(!mac_caps.supports_mic_passthrough);
    assert!(!mac_caps.supports_display_mode_switch);
    assert!(!mac_caps.supports_display_scale_switch);
    assert!(mac_caps.supports_quick_launch);

    let linux_caps = linux_host_capabilities(Vec::new());
    assert!(!linux_caps.supports_mic_passthrough);
    assert!(!linux_caps.supports_display_mode_switch);
    assert!(!linux_caps.supports_display_scale_switch);
    assert!(linux_caps.supports_quick_launch);
}

/// 验证物理显示器模式过滤排序（剔除 <800x600、按面积与刷新率降序）、近似匹配（保宽高比）与 DPI 相对索引换算。
#[test]
fn display_mode_filtering_closest_match_and_dpi_scale_mapping() -> TestResult {
    let raw = vec![
        DisplayModeCandidate {
            width: 640,
            height: 480,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 16,
        },
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 144,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1600,
            height: 1200,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
    ];

    let listed = filter_and_sort_display_modes(&raw);
    assert_eq!(
        listed,
        vec![
            DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 120
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1080,
                refresh_hz: 144
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1080,
                refresh_hz: 60
            },
            DisplayModeDescriptor {
                width: 1600,
                height: 1200,
                refresh_hz: 60
            },
        ]
    );

    // 自适应窗口（未指定刷新率 target_hz=0 且非标准 16:9 尺寸）应贴合 16:9 高刷模式而非 4:3。
    let snapped = select_closest_physical_mode(&raw, 1850, 1040, 0).ok_or("应命中近似模式")?;
    assert_eq!(snapped.width, 1920);
    assert_eq!(snapped.height, 1080);
    assert_eq!(snapped.refresh_hz, 144);

    // 假设屏幕推荐缩放为 150%（min_scale_rel = -2, max_scale_rel = 2 -> 允许 100%..=200%）
    assert_eq!(compute_relative_dpi_scale(100, -2, 2)?, -2);
    assert_eq!(compute_relative_dpi_scale(125, -2, 2)?, -1);
    assert_eq!(compute_relative_dpi_scale(150, -2, 2)?, 0);
    assert_eq!(compute_relative_dpi_scale(175, -2, 2)?, 1);
    assert_eq!(compute_relative_dpi_scale(200, -2, 2)?, 2);
    assert!(compute_relative_dpi_scale(250, -2, 2).is_err());
    assert!(compute_relative_dpi_scale(133, -2, 2).is_err());
    Ok(())
}

/// 验证扩大容量后仍过滤噪声、去重并限制扫描结果规模。
#[test]
fn installed_app_discovery_filters_noise_dedupes_and_caps_at_500() -> TestResult {
    let temp = tempfile::tempdir()?;
    let menu_dir = temp.path().join("Programs");
    let sub_dir = menu_dir.join("DevTools");
    fs::create_dir_all(&sub_dir)?;

    // 噪声快捷方式必须被自动过滤
    fs::write(menu_dir.join("Uninstall MyTool.lnk"), b"")?;
    fs::write(menu_dir.join("卸载助手.lnk"), b"")?;
    fs::write(menu_dir.join("Readme.lnk"), b"")?;
    fs::write(menu_dir.join("not_a_shortcut.txt"), b"")?;

    // 正常快捷方式与重复大小写条目
    fs::write(menu_dir.join("Google Chrome.lnk"), b"")?;
    fs::write(sub_dir.join("google chrome.lnk"), b"")?;
    fs::write(sub_dir.join("Visual Studio Code.lnk"), b"")?;

    assert_eq!(MAX_DISCOVERED_APPS, 500);
    for idx in 0..MAX_DISCOVERED_APPS + 15 {
        fs::write(sub_dir.join(format!("SampleApp-{idx:03}.lnk")), b"")?;
    }

    let builtins = vec![InstalledAppDescriptor {
        name: "Notepad".to_owned(),
        executable_path: r"C:\Windows\System32\notepad.exe".to_owned(),
        icon_key: infer_app_icon_key("Notepad", r"C:\Windows\System32\notepad.exe"),
    }];
    let discovered = discover_apps_from_dirs(&[menu_dir], builtins);
    assert_eq!(discovered.len(), MAX_DISCOVERED_APPS);
    assert!(discovered.iter().any(|app| app.name == "Notepad"));
    assert!(
        discovered
            .iter()
            .all(|app| !app.name.to_ascii_lowercase().contains("uninstall")
                && !app.name.contains("卸载")
                && !app.name.to_ascii_lowercase().contains("readme"))
    );
    let chrome_count = discovered
        .iter()
        .filter(|app| app.name.eq_ignore_ascii_case("google chrome"))
        .count();
    assert_eq!(chrome_count, 1);

    assert!(validate_launch_path("   ").is_err());
    assert!(validate_launch_path("bad\0path.exe").is_err());
    assert_eq!(
        validate_launch_path("  C:\\Windows\\notepad.exe  ")?,
        "C:\\Windows\\notepad.exe"
    );
    Ok(())
}

/// 验证 `DisplayRestoreTracker` 核心不变量：
/// 1. 底层系统修改失败时绝不污染恢复表；
/// 2. 同一设备多次修改仅保留首次修改前的原始快照；
/// 3. `restore_with` 仅移除成功恢复的条目并保留失败条目，重试成功后清空恢复表。
#[test]
fn display_restore_tracker_records_only_after_success_and_retains_failed_entries() {
    let mut tracker: DisplayRestoreTracker<(u32, u32), i32> = DisplayRestoreTracker::new();
    assert!(tracker.is_empty());

    // Win32 切换失败时，不得将原始快照写入恢复表。
    let fail_res: Result<(), &str> =
        tracker.apply_and_record_resolution("\\\\.\\DISPLAY1", (2560, 1440), || Err("bad mode"));
    assert!(fail_res.is_err());
    assert!(tracker.is_empty());

    let fail_dpi: Result<(), &str> =
        tracker.apply_and_record_dpi_scale("\\\\.\\DISPLAY1", 0, || Err("ccd failed"));
    assert!(fail_dpi.is_err());
    assert!(tracker.is_empty());

    // 首次修改成功记录原始快照；二次修改成功不得覆盖首次快照。
    assert!(
        tracker
            .apply_and_record_resolution("\\\\.\\DISPLAY1", (2560, 1440), || Ok::<(), &str>(()))
            .is_ok()
    );
    assert!(
        tracker
            .apply_and_record_resolution("\\\\.\\DISPLAY1", (1920, 1080), || Ok::<(), &str>(()))
            .is_ok()
    );
    assert!(
        tracker
            .apply_and_record_resolution("\\\\.\\DISPLAY2", (3840, 2160), || Ok::<(), &str>(()))
            .is_ok()
    );
    assert!(
        tracker
            .apply_and_record_dpi_scale("\\\\.\\DISPLAY1", -2, || Ok::<(), &str>(()))
            .is_ok()
    );
    assert!(
        tracker
            .apply_and_record_dpi_scale("\\\\.\\DISPLAY1", 1, || Ok::<(), &str>(()))
            .is_ok()
    );
    assert_eq!(tracker.resolution("\\\\.\\DISPLAY1"), Some(&(2560, 1440)));
    assert_eq!(tracker.resolution("\\\\.\\DISPLAY2"), Some(&(3840, 2160)));
    assert_eq!(tracker.dpi_scale("\\\\.\\DISPLAY1"), Some(&-2));

    // 首轮恢复：DISPLAY2 分辨率成功移除，DISPLAY1 分辨率与 DPI 失败必须保留供重试。
    let failures = tracker.restore_with(
        |dev, _| {
            if dev == "\\\\.\\DISPLAY2" {
                Ok(())
            } else {
                Err(format!("transient failure on {dev}"))
            }
        },
        |dev, _| Err(format!("dpi retry needed on {dev}")),
    );
    assert_eq!(failures.len(), 2);
    assert_eq!(tracker.resolution("\\\\.\\DISPLAY2"), None);
    assert_eq!(tracker.resolution("\\\\.\\DISPLAY1"), Some(&(2560, 1440)));
    assert_eq!(tracker.dpi_scale("\\\\.\\DISPLAY1"), Some(&-2));
    assert!(!tracker.is_empty());

    // 二次重试全部成功后，恢复表彻底清空且后续恢复幂等。
    let retry_failures = tracker.restore_with(|_, _| Ok(()), |_, _| Ok(()));
    assert!(retry_failures.is_empty());
    assert!(tracker.is_empty());
    assert!(
        tracker
            .restore_with(|_, _| Ok(()), |_, _| Ok(()))
            .is_empty()
    );
}
