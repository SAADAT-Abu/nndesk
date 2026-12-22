//! macOS 与 Linux 跨平台基础设施纯逻辑及解耦双层防休眠集成测试：
//! 覆盖 macOS LaunchAgent `.plist` 渲染与文件往返、TCC 三态防重弹状态机、系统设置 URL 与能力上报；
//! Linux XDG Autostart `.desktop`、`systemd --user` 单元与环境导入诊断、Portal 权限评估、
//! 解耦双层防休眠状态机与 PipeWire/PulseAudio 静音输出解析。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, HostPowerControlPort, PermissionStatus, RemotePowerAction, SleepInhibitPort,
    },
};
use nndesk_infrastructure::{
    DualLayerInhibitStatus, InfraError, LINUX_AUTOSTART_DESKTOP_FILENAME,
    LINUX_SYSTEMD_IMPORT_ENV_COMMAND, LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionProbeSnapshot,
    LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor, MAC_LAUNCH_AGENT_FILENAME,
    MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL, MAC_SETTINGS_AUDIO_CAPTURE_URL,
    MAC_SETTINGS_AUDIO_URL, MAC_SETTINGS_PRIVACY_ROOT_URL, MAC_SETTINGS_SCREEN_CAPTURE_URL,
    MacAutoStart, MacPowerControl, SessionInhibitProvider, TccPromptState, TccPromptTracker,
    diagnose_linux_systemd_user_env, escape_desktop_exec_arg, escape_plist_xml,
    escape_systemd_exec_arg, evaluate_linux_permissions, launch_agent_plist_path,
    linux_host_capabilities, mac_host_capabilities, mac_permission_settings_url,
    parse_pactl_muted_output, parse_wpctl_muted_output, render_launch_agent_plist,
    render_systemd_user_unit, render_xdg_autostart_desktop, sanitize_linux_inhibit_reason,
    sanitize_mac_assertion_reason, systemd_user_unit_path, xdg_autostart_desktop_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证 macOS LaunchAgent 路径拼装、XML 实体转义、`.plist` 渲染与临时目录读写/移除闭环。
#[test]
fn mac_launch_agent_plist_generation_and_autostart_roundtrip() -> TestResult {
    let home = Path::new("/Users/kong");
    assert_eq!(
        launch_agent_plist_path(home),
        PathBuf::from("/Users/kong/Library/LaunchAgents").join(MAC_LAUNCH_AGENT_FILENAME)
    );

    assert_eq!(
        escape_plist_xml(r#"A & B <C> "D" 'E'"#),
        "A &amp; B &lt;C&gt; &quot;D&quot; &apos;E&apos;"
    );

    let xml = render_launch_agent_plist(
        MAC_LAUNCH_AGENT_LABEL,
        Path::new("/Applications/NNDesk & Co.app/Contents/MacOS/nndesk-desktop"),
        &["--minimized".to_owned(), "--tag=<dev>".to_owned()],
    )?;
    assert!(xml.contains("<string>com.kongweiguang.nndesk.desktop</string>"));
    assert!(xml.contains(
        "<string>/Applications/NNDesk &amp; Co.app/Contents/MacOS/nndesk-desktop</string>"
    ));
    assert!(xml.contains("<string>--minimized</string>"));
    assert!(xml.contains("<string>--tag=&lt;dev&gt;</string>"));
    assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));

    assert!(render_launch_agent_plist("   ", Path::new("/bin/nndesk"), &[]).is_err());
    assert!(render_launch_agent_plist(MAC_LAUNCH_AGENT_LABEL, Path::new(""), &[]).is_err());

    let temp = tempfile::tempdir()?;
    let plist_path = temp
        .path()
        .join("Library")
        .join("LaunchAgents")
        .join(MAC_LAUNCH_AGENT_FILENAME);
    let autostart = MacAutoStart::with_paths(
        &plist_path,
        "/Applications/NNDesk.app/Contents/MacOS/nndesk-desktop",
        vec!["--autostart".to_owned()],
    );

    assert!(!autostart.is_enabled()?);
    autostart.set_enabled(true)?;
    assert!(autostart.is_enabled()?);
    let content = fs::read_to_string(&plist_path)?;
    assert!(content.contains(MAC_LAUNCH_AGENT_LABEL));
    assert!(content.contains("--autostart"));

    autostart.set_enabled(false)?;
    assert!(!autostart.is_enabled()?);
    autostart.set_enabled(false)?;
    Ok(())
}

/// 验证 macOS TCC 三态防重弹状态机与系统设置深链接映射：防止重复弹窗且在撤销权限后不刷屏弹窗。
#[test]
fn mac_tcc_three_state_machine_prevents_reprompt_spam_and_maps_settings_urls() {
    let mut tracker = TccPromptTracker::new();
    assert_eq!(tracker.screen_capture_state(), TccPromptState::NotPrompted);
    assert_eq!(tracker.accessibility_state(), TccPromptState::NotPrompted);
    assert!(tracker.should_prompt_screen_capture());
    assert!(tracker.should_prompt_accessibility());

    let initial = tracker.to_permission_state();
    assert_eq!(initial.screen_capture, PermissionStatus::NotDetermined);
    assert_eq!(initial.input_injection, PermissionStatus::NotDetermined);
    assert_eq!(
        initial.missing_permissions,
        vec!["screen_capture".to_owned(), "input_injection".to_owned()]
    );
    assert!(!initial.is_ready_for_host());
    let initial_guidance = initial.guidance.as_deref().expect("both missing guidance");
    assert!(initial_guidance.contains("remove the old nnDesk entry"));
    assert!(initial_guidance.contains("add the current version again"));
    assert!(initial_guidance.contains("restart the app"));

    tracker.mark_screen_capture_prompted(false);
    tracker.mark_accessibility_prompted(false);
    assert_eq!(
        tracker.screen_capture_state(),
        TccPromptState::PromptedAwaitingUser
    );
    assert!(!tracker.should_prompt_screen_capture());
    assert!(!tracker.should_prompt_accessibility());
    let awaiting = tracker.to_permission_state();
    assert_eq!(awaiting.screen_capture, PermissionStatus::Denied);
    assert_eq!(awaiting.input_injection, PermissionStatus::Denied);

    tracker.reconcile(true, false);
    assert_eq!(tracker.screen_capture_state(), TccPromptState::Granted);
    assert_eq!(
        tracker.accessibility_state(),
        TccPromptState::PromptedAwaitingUser
    );
    assert!(!tracker.should_prompt_accessibility());
    let partial = tracker.to_permission_state();
    assert_eq!(
        partial.missing_permissions,
        vec!["input_injection".to_owned()]
    );
    assert!(!partial.is_ready_for_host());
    let ax_guidance = partial
        .guidance
        .as_deref()
        .expect("accessibility missing guidance");
    assert!(ax_guidance.contains("remove the old nnDesk entry"));
    assert!(ax_guidance.contains("add the current version again"));
    assert!(ax_guidance.contains("restart the app"));

    tracker.reconcile(true, true);
    let granted = tracker.to_permission_state();
    assert!(granted.is_ready_for_host());
    assert!(granted.guidance.is_none());

    tracker.reconcile(false, true);
    assert_eq!(
        tracker.screen_capture_state(),
        TccPromptState::PromptedAwaitingUser
    );
    assert!(!tracker.should_prompt_screen_capture());
    let screen_only = tracker.to_permission_state();
    assert!(!screen_only.is_ready_for_host());
    let screen_guidance = screen_only
        .guidance
        .as_deref()
        .expect("screen capture missing guidance");
    assert!(screen_guidance.contains("remove the old nnDesk entry"));
    assert!(screen_guidance.contains("add the current version again"));
    assert!(screen_guidance.contains("restart the app"));

    assert_eq!(
        mac_permission_settings_url("screen_capture"),
        MAC_SETTINGS_SCREEN_CAPTURE_URL
    );
    assert_eq!(
        mac_permission_settings_url("accessibility"),
        MAC_SETTINGS_ACCESSIBILITY_URL
    );
    assert_eq!(
        mac_permission_settings_url("input_injection"),
        MAC_SETTINGS_ACCESSIBILITY_URL
    );
    assert_eq!(
        mac_permission_settings_url("audio_capture"),
        MAC_SETTINGS_AUDIO_CAPTURE_URL
    );
    assert_eq!(
        mac_permission_settings_url("microphone"),
        MAC_SETTINGS_AUDIO_URL
    );
    assert_eq!(
        mac_permission_settings_url("unknown"),
        MAC_SETTINGS_PRIVACY_ROOT_URL
    );
}

/// 验证 macOS 能力上报诚实无假开关，且不支持的系统控制动作显式拒绝。
#[test]
fn mac_capabilities_and_reason_sanitization_are_honest() {
    let caps = mac_host_capabilities(vec!["screen_capture".to_owned()]);
    assert!(!caps.supports_privacy_screen);
    assert!(!caps.supports_lock_input);
    assert!(!caps.supports_virtual_display);
    assert!(!caps.supports_ctrl_alt_del);
    assert!(caps.supports_host_mute);
    assert!(caps.supports_system_audio);
    assert!(caps.supports_clipboard);
    assert_eq!(caps.missing_permissions, vec!["screen_capture".to_owned()]);

    let power = MacPowerControl::new();
    assert!(matches!(
        power.execute_power_action(RemotePowerAction::SendCtrlAltDel),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        power.set_privacy_screen(true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        power.set_input_locked(true),
        Err(AppError::InvalidState(_))
    ));

    assert_eq!(
        sanitize_mac_assertion_reason("   \n\t "),
        "NNDesk remote desktop session active"
    );
    let long = "a".repeat(200);
    assert_eq!(sanitize_mac_assertion_reason(&long).len(), 128);
}

/// 验证 Linux XDG Autostart `.desktop`、`systemd --user` 单元生成与文件读写闭环。
#[test]
fn linux_xdg_autostart_and_systemd_user_unit_generation() -> TestResult {
    let home = Path::new("/home/kong");
    assert_eq!(
        xdg_autostart_desktop_path(None, home),
        PathBuf::from("/home/kong/.config/autostart").join(LINUX_AUTOSTART_DESKTOP_FILENAME)
    );
    assert_eq!(
        xdg_autostart_desktop_path(Some(Path::new("/tmp/xdg-cfg")), home),
        PathBuf::from("/tmp/xdg-cfg/autostart").join(LINUX_AUTOSTART_DESKTOP_FILENAME)
    );
    assert_eq!(
        systemd_user_unit_path(None, home),
        PathBuf::from("/home/kong/.config/systemd/user").join(LINUX_SYSTEMD_UNIT_FILENAME)
    );

    assert_eq!(
        escape_desktop_exec_arg("/usr/bin/nndesk"),
        "/usr/bin/nndesk"
    );
    assert_eq!(
        escape_desktop_exec_arg("/opt/My App/nndesk %u"),
        "\"/opt/My App/nndesk %%u\""
    );
    assert_eq!(
        escape_systemd_exec_arg("/opt/My App/nndesk-host"),
        "\"/opt/My App/nndesk-host\""
    );

    let desktop = render_xdg_autostart_desktop(
        Path::new("/opt/NNDesk App/nndesk-desktop"),
        &["--minimized".to_owned()],
    )?;
    assert!(desktop.contains("[Desktop Entry]"));
    assert!(desktop.contains("Type=Application"));
    assert!(desktop.contains("Exec=\"/opt/NNDesk App/nndesk-desktop\" --minimized"));
    assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));

    let unit = render_systemd_user_unit(
        Path::new("/usr/local/bin/nndesk-host"),
        &["--daemon".to_owned()],
        Some(Path::new("/var/lib/nndesk data")),
    )?;
    assert!(unit.contains("[Unit]"));
    assert!(unit.contains("After=graphical-session.target network-online.target"));
    assert!(unit.contains("PassEnvironment=WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS"));
    assert!(unit.contains(
        "ExecStart=/usr/local/bin/nndesk-host --daemon --config-root \"/var/lib/nndesk data\""
    ));
    assert!(unit.contains("WantedBy=graphical-session.target"));

    let temp = tempfile::tempdir()?;
    let desktop_path = temp
        .path()
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME);
    let autostart = LinuxAutoStart::with_paths(
        &desktop_path,
        "/usr/bin/nndesk-desktop",
        vec!["--tray".to_owned()],
    );
    assert!(!autostart.is_enabled()?);
    autostart.set_enabled(true)?;
    assert!(autostart.is_enabled()?);
    let written = fs::read_to_string(&desktop_path)?;
    assert!(written.contains("Exec=/usr/bin/nndesk-desktop --tray"));
    autostart.set_enabled(false)?;
    assert!(!autostart.is_enabled()?);
    autostart.set_enabled(false)?;
    Ok(())
}

/// 验证 Linux `systemd --user` 环境变量诊断、X11/Wayland Portal 权限评估及 PipeWire/PulseAudio 静音解析。
#[test]
fn linux_env_diagnostics_portal_permissions_and_audio_parsers() {
    let wayland_ok = LinuxDisplayEnvSnapshot {
        wayland_display: Some("wayland-0".to_owned()),
        display: Some(":0".to_owned()),
        dbus_session_bus_address: Some("unix:path=/run/user/1000/bus".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
        xdg_runtime_dir: Some("/run/user/1000".to_owned()),
    };
    let diag = diagnose_linux_systemd_user_env(&wayland_ok);
    assert_eq!(diag.session_kind, LinuxDisplaySessionKind::Wayland);
    assert!(diag.is_systemd_user_ready());
    assert_eq!(
        diag.import_environment_command,
        LINUX_SYSTEMD_IMPORT_ENV_COMMAND
    );

    let wayland_no_dbus = LinuxDisplayEnvSnapshot {
        wayland_display: Some("wayland-0".to_owned()),
        ..Default::default()
    };
    let diag_missing = diagnose_linux_systemd_user_env(&wayland_no_dbus);
    assert!(!diag_missing.is_systemd_user_ready());
    assert!(
        diag_missing
            .missing_env_vars
            .contains(&"DBUS_SESSION_BUS_ADDRESS".to_owned())
    );
    assert!(
        diag_missing
            .summary
            .contains("systemctl --user import-environment")
    );

    let x11_perms = evaluate_linux_permissions(&LinuxPermissionProbeSnapshot {
        env: LinuxDisplayEnvSnapshot {
            display: Some(":0".to_owned()),
            dbus_session_bus_address: Some("unix:path=/run/user/1000/bus".to_owned()),
            xdg_session_type: Some("x11".to_owned()),
            ..Default::default()
        },
        pipewire_or_pulse_available: true,
        ..Default::default()
    });
    assert!(x11_perms.is_ready_for_host());
    assert_eq!(x11_perms.audio_capture, PermissionStatus::Granted);

    let wayland_uinput_perms = evaluate_linux_permissions(&LinuxPermissionProbeSnapshot {
        env: wayland_ok.clone(),
        portal_screencast_available: true,
        portal_remote_desktop_available: false,
        uinput_accessible: true,
        pipewire_or_pulse_available: true,
    });
    assert!(wayland_uinput_perms.is_ready_for_host());

    let wayland_missing_perms = evaluate_linux_permissions(&LinuxPermissionProbeSnapshot {
        env: wayland_ok,
        portal_screencast_available: false,
        portal_remote_desktop_available: false,
        uinput_accessible: false,
        pipewire_or_pulse_available: false,
    });
    assert!(!wayland_missing_perms.is_ready_for_host());
    assert!(
        wayland_missing_perms
            .missing_permissions
            .contains(&"wayland_screencast_portal".to_owned())
    );
    assert!(
        wayland_missing_perms
            .missing_permissions
            .contains(&"wayland_remote_desktop_portal".to_owned())
    );

    let headless_perms = evaluate_linux_permissions(&LinuxPermissionProbeSnapshot::default());
    assert!(!headless_perms.is_ready_for_host());
    assert_eq!(
        headless_perms.missing_permissions,
        vec!["linux_display_session".to_owned()]
    );

    assert_eq!(
        parse_wpctl_muted_output("Volume: 0.45 [MUTED]\n"),
        Some(true)
    );
    assert_eq!(parse_wpctl_muted_output("Volume: 0.80"), Some(false));
    assert_eq!(parse_wpctl_muted_output("unexpected"), None);
    assert_eq!(parse_pactl_muted_output("Mute: yes\n"), Some(true));
    assert_eq!(parse_pactl_muted_output("Mute: no"), Some(false));
    assert_eq!(parse_pactl_muted_output("invalid"), None);
    assert_eq!(
        sanitize_linux_inhibit_reason(""),
        "NNDesk remote desktop session active"
    );

    let linux_caps = linux_host_capabilities(vec![]);
    assert!(!linux_caps.supports_privacy_screen);
    assert!(!linux_caps.supports_lock_input);
    assert!(!linux_caps.supports_ctrl_alt_del);
    assert!(linux_caps.supports_host_mute);
    assert!(linux_caps.supports_clipboard);

    let linux_power = LinuxPowerControl::new();
    assert!(matches!(
        linux_power.execute_power_action(RemotePowerAction::SendCtrlAltDel),
        Err(AppError::InvalidState(_))
    ));
}

/// 零副作用 Linux 双层防休眠模拟后端，用于验证 System bus 与 Session bus 彻底解耦。
#[derive(Default)]
struct MockDualLayerSleepBackend {
    fail_system_acquire: bool,
    fail_session_acquire: bool,
    fail_system_release: bool,
    session_provider: Option<SessionInhibitProvider>,
    system_active: AtomicBool,
    session_active: AtomicBool,
    events: Mutex<Vec<&'static str>>,
}

impl MockDualLayerSleepBackend {
    fn record(&self, event: &'static str) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }

    fn events(&self) -> Vec<&'static str> {
        self.events.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl LinuxSleepInhibitBackend for MockDualLayerSleepBackend {
    fn acquire_system_inhibit(&self, _reason: &str) -> Result<(), InfraError> {
        self.record("acquire_system");
        if self.fail_system_acquire {
            return Err(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "模拟容器环境无 systemd-logind".to_owned(),
            });
        }
        self.system_active.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn release_system_inhibit(&self) -> Result<(), InfraError> {
        self.record("release_system");
        if self.fail_system_release {
            return Err(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "模拟 System bus 释放失败".to_owned(),
            });
        }
        self.system_active.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn acquire_session_inhibit(&self, _reason: &str) -> Result<SessionInhibitProvider, InfraError> {
        self.record("acquire_session");
        if self.fail_session_acquire {
            return Err(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "模拟无桌面会话总线".to_owned(),
            });
        }
        self.session_active.store(true, Ordering::SeqCst);
        Ok(self
            .session_provider
            .unwrap_or(SessionInhibitProvider::FreeDesktopScreenSaver))
    }

    fn release_session_inhibit(&self) -> Result<(), InfraError> {
        self.record("release_session");
        self.session_active.store(false, Ordering::SeqCst);
        Ok(())
    }
}

/// 验证 Linux 解耦双层防休眠：双层成功、仅 System 成功、仅 Session 成功、双层失败、单层释放失败不阻断另一层及 Drop 自动清理。
#[test]
fn linux_dual_layer_sleep_inhibitor_is_fully_decoupled() -> TestResult {
    let both_backend = Arc::new(MockDualLayerSleepBackend {
        session_provider: Some(SessionInhibitProvider::GnomeSessionManager),
        ..Default::default()
    });
    {
        let inhibitor = LinuxSleepInhibitor::with_backend(both_backend.clone());
        inhibitor.set_inhibited(true, "远控进行中")?;
        assert!(inhibitor.is_inhibited());
        assert_eq!(
            inhibitor.layer_status(),
            DualLayerInhibitStatus {
                system_bus_active: true,
                session_bus_active: true,
                session_provider: Some(SessionInhibitProvider::GnomeSessionManager),
            }
        );
    }
    assert!(!both_backend.system_active.load(Ordering::SeqCst));
    assert!(!both_backend.session_active.load(Ordering::SeqCst));
    assert_eq!(
        both_backend.events(),
        vec![
            "acquire_system",
            "acquire_session",
            "release_system",
            "release_session"
        ]
    );

    let sys_only = Arc::new(MockDualLayerSleepBackend {
        fail_session_acquire: true,
        ..Default::default()
    });
    let sys_inhibitor = LinuxSleepInhibitor::with_backend(sys_only);
    sys_inhibitor.set_inhibited(true, "headless")?;
    assert!(sys_inhibitor.is_inhibited());
    assert!(sys_inhibitor.layer_status().system_bus_active);
    assert!(!sys_inhibitor.layer_status().session_bus_active);
    sys_inhibitor.set_inhibited(false, "done")?;
    assert!(!sys_inhibitor.is_inhibited());

    let sess_only = Arc::new(MockDualLayerSleepBackend {
        fail_system_acquire: true,
        ..Default::default()
    });
    let sess_inhibitor = LinuxSleepInhibitor::with_backend(sess_only);
    sess_inhibitor.set_inhibited(true, "container-desktop")?;
    assert!(sess_inhibitor.is_inhibited());
    assert!(!sess_inhibitor.layer_status().system_bus_active);
    assert!(sess_inhibitor.layer_status().session_bus_active);

    let both_fail = Arc::new(MockDualLayerSleepBackend {
        fail_system_acquire: true,
        fail_session_acquire: true,
        ..Default::default()
    });
    let fail_inhibitor = LinuxSleepInhibitor::with_backend(both_fail);
    assert!(fail_inhibitor.set_inhibited(true, "test").is_err());
    assert!(!fail_inhibitor.is_inhibited());

    let partial_release = Arc::new(MockDualLayerSleepBackend {
        fail_system_release: true,
        ..Default::default()
    });
    let partial_inhibitor = LinuxSleepInhibitor::with_backend(partial_release.clone());
    partial_inhibitor.set_inhibited(true, "test")?;
    assert!(partial_inhibitor.set_inhibited(false, "test").is_err());
    assert!(!partial_release.session_active.load(Ordering::SeqCst));
    assert!(!partial_inhibitor.layer_status().session_bus_active);
    Ok(())
}

/// 静态回归检查 `mac_virtual_display.m`：全部必需私有选择器必须在支持度探针中显式检测，
/// 可选色域属性 setter 必须通过 `respondsToSelector:` 门控，防止低版本/变更版本触发运行期异常。
#[test]
fn mac_virtual_display_probes_required_selectors_and_gates_optional_color_setters() {
    let source = include_str!("../src/platform/mac_virtual_display.m").replace("\r\n", "\n");
    let supported_body = source
        .split_once("bool nndesk_mac_vd_is_supported(void) {")
        .expect("nndesk_mac_vd_is_supported function")
        .1
        .split_once("\n}\n")
        .expect("end of nndesk_mac_vd_is_supported")
        .0;

    for (class_var, selector) in [
        ("descCls", "setName:"),
        ("descCls", "setMaxPixelsWide:"),
        ("descCls", "setMaxPixelsHigh:"),
        ("descCls", "setSizeInMillimeters:"),
        ("descCls", "setDispatchQueue:"),
        ("descCls", "setVendorID:"),
        ("descCls", "setProductID:"),
        ("descCls", "setSerialNum:"),
        ("modeCls", "initWithWidth:height:refreshRate:"),
        ("setCls", "setModes:"),
        ("setCls", "setHiDPI:"),
        ("dispCls", "initWithDescriptor:"),
        ("dispCls", "applySettings:"),
        ("dispCls", "displayID"),
    ] {
        let probe = format!("[{class_var} instancesRespondToSelector:@selector({selector})]");
        assert!(
            supported_body.contains(&probe),
            "mac_virtual_display.m missing required selector probe: {probe}"
        );
    }

    let create_body = source
        .split_once("void *nndesk_mac_vd_create(")
        .expect("nndesk_mac_vd_create function")
        .1
        .split_once("\n}\n")
        .expect("end of nndesk_mac_vd_create")
        .0;

    for (setter, prop) in [
        ("setRedPrimary:", "desc.redPrimary ="),
        ("setGreenPrimary:", "desc.greenPrimary ="),
        ("setBluePrimary:", "desc.bluePrimary ="),
        ("setWhitePoint:", "desc.whitePoint ="),
    ] {
        let gate = format!("if ([desc respondsToSelector:@selector({setter})])");
        let gate_pos = create_body
            .find(&gate)
            .unwrap_or_else(|| panic!("missing respondsToSelector gate for {setter}"));
        let assign_pos = create_body
            .find(prop)
            .unwrap_or_else(|| panic!("missing property assignment for {prop}"));
        assert!(
            gate_pos < assign_pos,
            "optional color property {prop} must be assigned only inside {gate}"
        );
    }
}
