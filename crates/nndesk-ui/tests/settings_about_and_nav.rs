//! 设置页 6 分页（含独立「驱动」与「关于」分页）、顶栏设置入口、纯扁平侧栏导航与导航切换模态清理回归测试。
//!
//! @author kongweiguang

use nndesk_application::{
    IdrReason, ReliableInputEvent, RemotePowerAction, ports::storage::AppSettings,
};
use nndesk_domain::{EndpointIdentity, StreamProfile};
use nndesk_ui::{
    InMemoryUiBridge, SessionCommandBridge, SettingsTab, UiAppBridge,
    console::{
        actions::clear_transient_overlays_for_nav, sidebar::SIDEBAR_PRIMARY_NAV_LABELS,
        titlebar::TITLEBAR_FIXED_TOOL_IDS,
    },
};

/// 最小会话桥接桩：记录 `upload_dropped_files` 收到的路径以验证默认 `upload_dropped_files_at` 兼容路由。
struct RecordingDropBridge {
    received: std::sync::Mutex<Vec<String>>,
}

impl SessionCommandBridge for RecordingDropBridge {
    fn send_reliable_input(&self, _event: ReliableInputEvent) -> Result<(), String> {
        Ok(())
    }
    fn send_mouse_move(&self, _d: u16, _x: u16, _y: u16) -> Result<(), String> {
        Ok(())
    }
    fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> {
        Ok(())
    }
    fn release_all_modifiers(&self) -> Result<(), String> {
        Ok(())
    }
    fn switch_display(&self, _display_id: u16) -> Result<(), String> {
        Ok(())
    }
    fn request_virtual_display(
        &self,
        _spec: nndesk_application::ports::media::VirtualDisplaySpec,
    ) -> Result<(), String> {
        Ok(())
    }
    fn restore_physical_displays(&self) -> Result<(), String> {
        Ok(())
    }
    fn update_profile(&self, _profile: StreamProfile) -> Result<(), String> {
        Ok(())
    }
    fn request_idr(&self, _reason: IdrReason) -> Result<(), String> {
        Ok(())
    }
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_lock_remote_input(&self, _locked: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_host_muted(&self, _muted: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_mic_passthrough(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_always_on_top(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn send_power_action(&self, _action: RemotePowerAction) -> Result<(), String> {
        Ok(())
    }
    fn capture_screenshot(&self) -> Result<String, String> {
        Ok(String::new())
    }
    fn export_diagnostics(&self) -> Result<String, String> {
        Ok(String::new())
    }
    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String> {
        *self.received.lock().expect("lock") = paths;
        Ok(())
    }
    fn open_file_transfer(&self) -> Result<(), String> {
        Ok(())
    }
    fn open_port_forward(&self) -> Result<(), String> {
        Ok(())
    }
    fn reconnect(&self) -> Result<(), String> {
        Ok(())
    }
    fn disconnect(&self, _reason: &str) -> Result<(), String> {
        Ok(())
    }
}

/// 验证设置页分页清单精确包含 6 个顺序固定的分页，并将「驱动」与「关于」独立呈现。
#[test]
fn settings_tabs_include_dedicated_about_tab() {
    let tabs = SettingsTab::all();
    assert_eq!(tabs.len(), 6);
    assert_eq!(
        tabs[0],
        (SettingsTab::General, "settings-tab-general", "General")
    );
    assert_eq!(
        tabs[1],
        (SettingsTab::Security, "settings-tab-security", "Security")
    );
    assert_eq!(
        tabs[2],
        (SettingsTab::Keyboard, "settings-tab-keyboard", "Keyboard")
    );
    assert_eq!(
        tabs[3],
        (SettingsTab::Network, "settings-tab-network", "Network")
    );
    assert_eq!(
        tabs[4],
        (SettingsTab::Drivers, "settings-tab-drivers", "Drivers")
    );
    assert_eq!(tabs[5], (SettingsTab::About, "settings-tab-about", "About"));
}

/// 验证裸 EndpointId 入簿时使用友好默认名称而非裸十六进制短码占位。
#[test]
fn bare_endpoint_entry_uses_friendly_name_instead_of_short_hash() {
    let local = EndpointIdentity::parse("nnd1localnav001").expect("local");
    let peer =
        EndpointIdentity::parse("16552bd50135aac388d605d476ceaee0b44bcd74345a18101e94c2807ad62ae7")
            .expect("peer");
    let bridge = InMemoryUiBridge::new(local, Vec::new(), Vec::new(), AppSettings::default());

    let created = bridge
        .toggle_recent_target_favorite(peer.as_str())
        .expect("register ok")
        .expect("device created");
    assert_eq!(created.name, "Unnamed device");
    assert_ne!(created.name, peer.short_label());
    assert!(nndesk_application::is_placeholder_device_name(
        &created.name
    ));
}

/// 回归测试：设置入口已移至顶部标题栏、左侧栏精简为扁平主导航（不含收藏与设置），且导航切换统一清理模态与菜单。
#[test]
fn titlebar_hosts_settings_sidebar_is_flat_and_nav_change_clears_overlays() {
    assert_eq!(
        TITLEBAR_FIXED_TOOL_IDS,
        ["titlebar-account", "titlebar-settings"]
    );
    assert_eq!(SIDEBAR_PRIMARY_NAV_LABELS, ["Quick connect"]);
    assert!(!SIDEBAR_PRIMARY_NAV_LABELS.contains(&"全部设备"));
    assert!(!SIDEBAR_PRIMARY_NAV_LABELS.contains(&"收藏设备"));
    assert!(!SIDEBAR_PRIMARY_NAV_LABELS.contains(&"Settings"));

    let mut active_modal = Some("rename_modal");
    let mut device_menu_open = true;
    let mut more_actions_open = true;
    let mut file_drawer_open = true;
    clear_transient_overlays_for_nav(
        &mut active_modal,
        &mut device_menu_open,
        &mut more_actions_open,
        &mut file_drawer_open,
    );
    assert_eq!(active_modal, None);
    assert!(!device_menu_open);
    assert!(!more_actions_open);
    assert!(!file_drawer_open);
}

/// 验证 `SessionCommandBridge::upload_dropped_files_at` 默认向后兼容路由至 `upload_dropped_files`。
#[test]
fn upload_dropped_files_at_defaults_to_upload_dropped_files() {
    let bridge = RecordingDropBridge {
        received: std::sync::Mutex::new(Vec::new()),
    };
    bridge
        .upload_dropped_files_at(vec!["/tmp/a.txt".to_owned()], Some((0, 1234, 5678)))
        .expect("upload ok");
    assert_eq!(
        *bridge.received.lock().expect("lock"),
        vec!["/tmp/a.txt".to_owned()]
    );
}
