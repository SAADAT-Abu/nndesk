//! nnDesk 主控制台窗口视图：负责左侧导航、极简设备详情、三段式远程协助、账号同步、6 分页设置与文件传输抽屉编排。
//!
//! 默认尺寸 `980 × 640`（最小 `780 × 520`），精确对齐 `design.md` §2.1 布局，所有色值仅取自 `ThemeTokens`。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    Context, Entity, FocusHandle, Subscription, Window,
    component::{
        input::{InputEvent, InputState},
        select::SelectState,
    },
    prelude::*,
};
use nndesk_application::ports::{
    storage::{AppSettings, ThemePreference},
    system::PlatformPermissionState,
    transport::DiscoveredLanPeer,
};
use nndesk_domain::{Device, DeviceId, TransferId};

use crate::{
    bridge::{
        AccountSessionSnapshot, IncomingControllerSession, LocalNodeStatus,
        PeripheralDriverSnapshot, PortForwardRuleView, RegistrationMode, TransferProgressItem,
        UiAppBridge, UiExtraPreferences, UpdateStatusSnapshot,
    },
    theme::apply_theme_preference,
};

mod account_auth;
mod account_registration;
pub mod account_view;
pub mod actions;
mod actions_diagnostics;
mod actions_settings;
pub use actions_settings::relay_policy_matches_url;
pub mod controlled_view;
pub mod device_detail;
pub mod device_grid;
pub mod device_hero;
pub mod file_drawer;
mod modals;
pub mod port_forward_drawer;
pub mod quick_apps;
mod quick_apps_actions;
mod quick_apps_icons;
mod quick_apps_manage;
mod quick_apps_picker;
mod quick_apps_state;
pub mod quick_assist;
mod quick_assist_lan;
mod quick_assist_lan_connect;
pub mod quick_assist_local;
mod quick_assist_recent;
mod render;
mod settings_about;
pub mod settings_drivers;
mod settings_drivers_actions;
mod settings_drivers_view;
pub mod settings_host_service;
pub mod settings_hw_codec;
mod settings_tabs;
mod settings_update;
pub mod settings_view;
pub mod sidebar;
pub mod titlebar;
pub mod update_panel;

/// 主控制台当前激活的目标页签或设备。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleNav {
    Device(DeviceId),
    BeingControlled,
    QuickAssist,
    Account,
    Settings,
}

/// 账号页正在执行的后台请求分类，精确驱动对应按钮的加载文案与禁用态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum AccountBusyState {
    #[default]
    Idle,
    Submitting,
    Syncing,
    SigningOut,
}

impl AccountBusyState {
    /// 判断当前是否有任意账号网络请求在途。
    pub(crate) const fn is_busy(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// 控制台底部轻提示条语义级别，不阻塞操作也不引起正文重排。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

/// 控制台非破坏性轻反馈消息载体，带单调代次防止旧定时器提前清空新提示。
#[derive(Clone, Debug)]
pub struct ConsoleNotice {
    pub generation: u64,
    pub kind: NoticeKind,
    pub text: String,
}

/// 控制台轻提示自动消失时长：启动故障提示与交互提示统一复用同一 2.8s 过期计时。
pub const CONSOLE_NOTICE_DURATION: Duration = Duration::from_millis(2800);

/// 判断到期定时器是否仍应清除当前轻提示：仅当代次匹配时清除，防止旧定时器误清后续新提示。
pub fn console_notice_should_expire(current: Option<&ConsoleNotice>, generation: u64) -> bool {
    current.is_some_and(|item| item.generation == generation)
}

/// 主控制台窗口根视图，面向 `UiAppBridge` 契约维护设备列表、账号状态、草稿与浮层状态。
/// 设置同步错误的操作标识；不同操作的成功回执只能清除自己的错误。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsSyncOperation {
    ConfigRevision(u64),
    EnableHostService,
    DisableHostService,
    RetryHostService,
    ReprobeHardwareCodecs,
}

/// 挂起中的无人值守密码操作元数据，用于区分保存/清除意图及回退策略。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingUnattendedPasswordOp {
    pub(crate) operation_id: u64,
    pub(crate) clearing: bool,
    pub(crate) fallback_to_pin_only: bool,
}

pub struct MainConsoleView {
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) node_status: LocalNodeStatus,
    pub(crate) permission_state: PlatformPermissionState,
    pub(crate) share_ticket: String,
    pub(crate) temporary_pin: String,
    pub(crate) devices: Vec<Device>,
    pub(crate) active_session_counts: HashMap<DeviceId, usize>,
    pub(crate) lan_peers: Vec<DiscoveredLanPeer>,
    pub(crate) incoming_controllers: Vec<IncomingControllerSession>,
    pub(crate) controlled_view_dismissed: bool,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) account_snapshot: AccountSessionSnapshot,
    pub(crate) update_status: UpdateStatusSnapshot,
    pub(crate) update_panel: update_panel::UpdatePanelUiState,
    pub(crate) host_service_status: crate::bridge::HostServiceStatusSnapshot,
    pub(crate) host_service_busy: Option<settings_host_service::HostServiceActionKind>,
    pub(crate) hardware_codec_status: crate::bridge::HardwareCodecStatusSnapshot,
    pub(crate) hardware_codec_busy: Option<settings_hw_codec::HardwareCodecBusyKind>,
    pub(crate) last_hardware_codec_fault_notice_key:
        Option<settings_hw_codec::HardwareCodecFaultNoticeKey>,
    pub(crate) peripheral_drivers: PeripheralDriverSnapshot,
    pub(crate) peripheral_driver_busy: Option<settings_drivers::DriverBusyState>,
    pub(crate) display_driver_select: Entity<SelectState<Vec<settings_drivers::DriverSelectItem>>>,
    pub(crate) audio_driver_select: Entity<SelectState<Vec<settings_drivers::DriverSelectItem>>>,
    pub(crate) driver_selects_dirty: bool,
    pub(crate) pending_driver_silent_refresh: bool,
    pub(crate) driver_silent_refresh_in_flight: bool,
    pub(crate) driver_snapshot_generation: u64,
    pub(crate) account_register_mode: bool,
    pub(crate) account_registration_mode: RegistrationMode,
    pub(crate) account_policy_probe_generation: u64,
    /// 账号表单编辑修订号，健康探测与登录/注册回调共同使用。
    pub(crate) account_form_revision: u64,
    /// 登录/注册提交代次，旧响应不得清除新提交的 busy 状态。
    pub(crate) account_submit_generation: u64,
    pub(crate) account_last_server_url: String,
    pub(crate) account_invite_error: bool,
    pub(crate) account_busy: AccountBusyState,
    pub(crate) account_error: Option<String>,
    pub(crate) account_username_input: Entity<InputState>,
    pub(crate) account_password_input: Entity<InputState>,
    pub(crate) account_invite_code_input: Entity<InputState>,
    pub(crate) settings_draft: AppSettings,
    pub(crate) settings_committed_revision: u64,
    pub(crate) settings_ui_sync_dirty: bool,
    pub(crate) settings_save_error: Option<String>,
    /// 委派服务同步警告/错误（与本地自动保存失败分离，保存成功时不加「自动保存失败」前缀）。
    pub(crate) settings_sync_error: Option<String>,
    /// 该错误对应的操作标识；配置错误另受 revision 收敛门禁约束。
    pub(crate) settings_sync_error_operation: Option<SettingsSyncOperation>,
    pub(crate) settings_status_note: Option<String>,
    pub(crate) settings_tab: settings_view::SettingsTab,
    pub(crate) ui_prefs: UiExtraPreferences,
    pub(crate) server_url_input: Entity<InputState>,
    pub(crate) server_probe_busy: bool,
    pub(crate) server_probe_note: Option<(bool, String)>,
    pub(crate) probed_relay_url: Option<String>,
    pub(crate) probed_relay_quic_port: Option<u16>,
    pub(crate) relay_switch_busy: bool,
    pub(crate) unattended_password_input: Entity<InputState>,
    /// 本机是否已配置固定无人值守密码（0ms 快照投影，不返回密码明文）。
    pub(crate) unattended_password_configured: bool,
    /// 正在等待最终回执的操作元数据；`None` 表示没有挂起的密码操作。
    pub(crate) unattended_password_pending: Option<PendingUnattendedPasswordOp>,
    pub(crate) unattended_placeholder_dirty: bool,
    pub(crate) next_unattended_password_operation: u64,
    pub(crate) active_nav: ConsoleNav,
    pub(crate) last_non_settings_nav: ConsoleNav,
    pub(crate) my_devices_expanded: bool,
    pub(crate) pin_visible: bool,
    pub(crate) pin_refresh_busy: bool,
    pub(crate) recent_assist_targets: Vec<String>,
    pub(crate) hidden_finished_transfers: HashSet<TransferId>,
    pub(crate) device_menu_open: bool,
    pub(crate) more_actions_open: bool,
    pub(crate) active_modal: Option<modals::ConsoleModal>,
    pub(crate) rename_device_input: Entity<InputState>,
    pub(crate) rename_error: Option<String>,
    pub(crate) quick_app_name_input: Entity<InputState>,
    pub(crate) quick_app_path_input: Entity<InputState>,
    quick_app_search: Entity<InputState>,
    app_modal_focus: FocusHandle,
    app_modal_end: FocusHandle,
    app_return_focus: Option<FocusHandle>,
    picker: quick_apps_state::Picker,
    picker_scroll: gpui_kit::UniformListScrollHandle,
    app_generation: u64,
    app_icons: quick_apps_icons::AppIcons,
    tab_pending: Option<(DeviceId, nndesk_domain::QuickAppLaunchMode)>,
    pub(crate) file_drawer_open: bool,
    pub(crate) file_drawer_device_id: Option<DeviceId>,
    pub(crate) file_upload_busy: bool,
    pub(crate) confirming_cancel_transfer: Option<TransferId>,
    pub(crate) session_launching_for: Option<DeviceId>,
    pub(crate) file_transfer_opening_for: Option<DeviceId>,
    pub(crate) terminal_opening_for: Option<DeviceId>,
    pub(crate) port_forward_drawer_device_id: Option<DeviceId>,
    pub(crate) port_forward_busy: bool,
    pub(crate) pf_rule_name_input: Entity<InputState>,
    pub(crate) pf_local_port_input: Entity<InputState>,
    pub(crate) pf_remote_host_input: Entity<InputState>,
    pub(crate) pf_remote_port_input: Entity<InputState>,
    pub(crate) port_forward_error: Option<String>,
    pub(crate) assist_target_input: Entity<InputState>,
    pub(crate) assist_credential_input: Entity<InputState>,
    pub(crate) assist_error: Option<String>,
    /// 仅在 LAN 连接模态存活期间保存临时凭据，关闭后立即清空且不持久化。
    pub(crate) lan_connect_credential_input: Entity<InputState>,
    pub(crate) lan_connect_error: Option<String>,
    pub(crate) custom_relay_input: Entity<InputState>,
    pub(crate) editing_custom_relay: bool,
    pub(crate) link_diag: crate::link_diagnostics_panel::LinkDiagViewState,
    pub(crate) link_diag_has_remote: bool,
    pub(crate) notice: Option<ConsoleNotice>,
    pub(crate) notice_generation: u64,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) pending_root_focus: bool,
    _appearance_sub: Subscription,
    _input_subs: Vec<Subscription>,
}

impl MainConsoleView {
    /// 创建主控制台视图并应用初始三态外观偏好，自动聚焦根焦点句柄并监听系统外观变更与输入框事件。
    pub fn new(bridge: Arc<dyn UiAppBridge>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let node_status = bridge.local_node_status();
        let permission_state = bridge.platform_permission_state();
        let share_ticket = bridge.local_share_ticket();
        let temporary_pin = bridge.local_temporary_pin();
        let devices = bridge.devices();
        let lan_peers = bridge.discovered_lan_peers();
        let incoming_controllers = bridge.incoming_controllers();
        let transfers = bridge.transfers();
        let port_forward_rules = bridge.port_forward_rules();
        let settings = bridge.settings();
        let account_snapshot = bridge.account_snapshot();
        let update_status = bridge.update_status();
        let host_service_status = bridge.host_service_status();
        let hardware_codec_status = bridge.hardware_codec_status();
        let initial_fault =
            settings_hw_codec::take_new_hardware_codec_fault_notice(&hardware_codec_status, None);
        let last_hardware_codec_fault_notice_key =
            initial_fault.as_ref().map(|(key, _)| key.clone());
        let initial_fault_text = initial_fault.map(|(_, text)| text);
        let peripheral_drivers = bridge.peripheral_driver_snapshot();
        let ui_prefs = bridge.ui_preferences();
        let unattended_password_configured = bridge.unattended_password_configured();
        let committed_revision = settings.revision;

        apply_theme_preference(
            settings.theme,
            settings.reduce_motion,
            window.appearance(),
            cx,
        );

        let fallback_nav = devices
            .first()
            .map(|device| ConsoleNav::Device(device.id))
            .unwrap_or(ConsoleNav::QuickAssist);
        let initial_nav = if !incoming_controllers.is_empty() {
            ConsoleNav::BeingControlled
        } else {
            fallback_nav
        };

        let (assist_target_input, assist_credential_input, assist_subs) =
            quick_assist::init_assist_inputs(window, cx);
        let (lan_connect_credential_input, lan_connect_sub) =
            quick_assist_lan_connect::init_lan_connect_input(window, cx);

        let account_username_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let account_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Password")
                .masked(true)
        });
        let account_invite_code_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(account_view::UNKNOWN_INVITE_PLACEHOLDER)
        });
        let account_username_sub = cx.subscribe_in(
            &account_username_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if !view.account_busy.is_busy() => {
                    account_registration::bump_account_form_revision(view);
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );
        let account_pwd_sub = cx.subscribe_in(
            &account_password_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if !view.account_busy.is_busy() => {
                    account_registration::bump_account_form_revision(view);
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );
        let account_invite_sub = cx.subscribe_in(
            &account_invite_code_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if !view.account_busy.is_busy() {
                        account_registration::bump_account_form_revision(view);
                    }
                    if view.account_invite_error {
                        view.account_invite_error = false;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );

        let initial_server_url = if !ui_prefs.server_url.is_empty() {
            ui_prefs.server_url.clone()
        } else {
            account_snapshot.server_url.clone()
        };
        let server_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://nndesk.example.com or 192.168.1.10:8787")
                .default_value(initial_server_url.clone())
        });
        let account_last_server_url = initial_server_url.trim().to_owned();
        let server_url_sub = cx.subscribe_in(
            &server_url_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let new_url = input.read(cx).value().trim().to_owned();
                    account_view::on_server_url_changed(view, new_url, window, cx);
                }
                InputEvent::Blur if view.account_register_mode => {
                    account_view::trigger_registration_policy_probe(view, 0, window, cx);
                }
                _ => {}
            },
        );
        let unattended_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(
                    settings_view::security_tab::unattended_password_placeholder(
                        unattended_password_configured,
                    ),
                )
                .masked(true)
        });
        let unattended_pwd_sub = cx.subscribe_in(
            &unattended_password_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && view.active_modal.is_none()
                    && view.unattended_password_pending.is_none()
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_unattended_password_from_input(window, cx);
                }
            },
        );

        let editing_custom_relay = matches!(
            settings.relay_policy,
            nndesk_application::ports::transport::RelayPolicy::Custom(_)
        );
        let custom_relay_default = match &settings.relay_policy {
            nndesk_application::ports::transport::RelayPolicy::Custom(urls) => urls.join(", "),
            _ => String::new(),
        };
        let custom_relay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://relay.example.com (separate multiple addresses with commas)")
                .default_value(custom_relay_default)
        });

        let rename_device_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Enter a new device display name"));
        let quick_app_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("For example: VS Code / Edge"));
        let quick_app_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(r"C:\Program Files\... or msedge.exe")
        });
        let quick_app_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search apps…"));
        let quick_app_sub = cx.subscribe_in(
            &quick_app_search,
            window,
            |view, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change)
                    && matches!(
                        view.active_modal,
                        Some(modals::ConsoleModal::QuickAppPicker { .. })
                    )
                {
                    view.picker.filter(&input.read(cx).value());
                    view.picker_scroll
                        .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
                    cx.notify();
                }
            },
        );
        let actions_diagnostics::ConsolePortForwardInputs {
            rule_name: pf_rule_name_input,
            local_port: pf_local_port_input,
            remote_host: pf_remote_host_input,
            remote_port: pf_remote_port_input,
            subs: pf_subs,
        } = actions_diagnostics::init_port_forward_inputs(window, cx);
        let rename_sub = cx.subscribe_in(
            &rename_device_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    match view.active_modal {
                        Some(modals::ConsoleModal::RenameDevice { device_id }) => {
                            view.submit_rename_device(device_id, cx);
                        }
                        Some(modals::ConsoleModal::RenameLocalDevice) => {
                            view.submit_rename_local_device(cx);
                        }
                        _ => {}
                    }
                }
            },
        );
        let mut input_subs = vec![
            account_username_sub,
            account_pwd_sub,
            account_invite_sub,
            server_url_sub,
            unattended_pwd_sub,
            rename_sub,
            quick_app_sub,
        ];
        input_subs.extend(assist_subs);
        input_subs.push(lan_connect_sub);
        input_subs.extend(pf_subs);

        let (display_driver_select, audio_driver_select, driver_select_subs) =
            settings_drivers_actions::init_driver_select_controls(
                &peripheral_drivers,
                &ui_prefs,
                window,
                cx,
            );
        input_subs.extend(driver_select_subs);

        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.settings_draft.theme == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.settings_draft.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });

        let active_session_counts = devices
            .iter()
            .map(|d| (d.id, bridge.active_session_count(&d.id)))
            .collect();
        let recent_assist_targets = bridge.recent_assist_targets();
        let update_panel =
            update_panel::UpdatePanelUiState::from_initial_snapshot(&update_status, false);

        let mut view = Self {
            bridge,
            node_status,
            permission_state,
            share_ticket,
            temporary_pin,
            devices,
            active_session_counts,
            lan_peers,
            incoming_controllers,
            controlled_view_dismissed: false,
            transfers,
            port_forward_rules,
            account_snapshot,
            update_status,
            update_panel,
            host_service_status,
            host_service_busy: None,
            hardware_codec_status,
            hardware_codec_busy: None,
            last_hardware_codec_fault_notice_key,
            peripheral_drivers,
            peripheral_driver_busy: None,
            display_driver_select,
            audio_driver_select,
            driver_selects_dirty: false,
            pending_driver_silent_refresh: false,
            driver_silent_refresh_in_flight: false,
            driver_snapshot_generation: 0,
            account_register_mode: false,
            account_registration_mode: RegistrationMode::Unknown,
            account_policy_probe_generation: 0,
            account_form_revision: 0,
            account_submit_generation: 0,
            account_last_server_url,
            account_invite_error: false,
            account_busy: AccountBusyState::Idle,
            account_error: None,
            account_username_input,
            account_password_input,
            account_invite_code_input,
            settings_draft: settings,
            settings_committed_revision: committed_revision,
            settings_ui_sync_dirty: false,
            settings_save_error: None,
            settings_sync_error: None,
            settings_sync_error_operation: None,
            settings_status_note: None,
            settings_tab: settings_view::SettingsTab::General,
            ui_prefs,
            server_url_input,
            server_probe_busy: false,
            server_probe_note: None,
            probed_relay_url: None,
            probed_relay_quic_port: None,
            relay_switch_busy: false,
            unattended_password_input,
            unattended_password_configured,
            unattended_password_pending: None,
            unattended_placeholder_dirty: false,
            next_unattended_password_operation: 1,
            active_nav: initial_nav,
            last_non_settings_nav: fallback_nav,
            my_devices_expanded: true,
            pin_visible: false,
            pin_refresh_busy: false,
            recent_assist_targets,
            hidden_finished_transfers: HashSet::new(),
            device_menu_open: false,
            more_actions_open: false,
            active_modal: None,
            rename_device_input,
            rename_error: None,
            quick_app_name_input,
            quick_app_path_input,
            quick_app_search,
            app_modal_focus: cx.focus_handle().tab_stop(false),
            app_modal_end: cx.focus_handle().tab_stop(false),
            app_return_focus: None,
            picker: Default::default(),
            picker_scroll: Default::default(),
            app_generation: 0,
            app_icons: Default::default(),
            tab_pending: None,
            file_drawer_open: false,
            file_drawer_device_id: None,
            file_upload_busy: false,
            confirming_cancel_transfer: None,
            session_launching_for: None,
            file_transfer_opening_for: None,
            terminal_opening_for: None,
            port_forward_drawer_device_id: None,
            port_forward_busy: false,
            pf_rule_name_input,
            pf_local_port_input,
            pf_remote_host_input,
            pf_remote_port_input,
            port_forward_error: None,
            assist_target_input,
            assist_credential_input,
            assist_error: None,
            lan_connect_credential_input,
            lan_connect_error: None,
            custom_relay_input,
            editing_custom_relay,
            link_diag: crate::link_diagnostics_panel::LinkDiagViewState::default(),
            link_diag_has_remote: false,
            notice: None,
            notice_generation: 0,
            focus_handle,
            pending_root_focus: false,
            _appearance_sub: appearance_sub,
            _input_subs: input_subs,
        };
        if let Some(text) = initial_fault_text {
            // 启动故障提示必须与普通提示共享同一代次感知 2.8s 过期计时，绝不永久滞留。
            view.show_notice(NoticeKind::Info, text, cx);
        }
        view
    }

    /// 同步「设置 → 安全」分页快照与密码配置状态，并标记占位提示待刷新。
    pub(crate) fn sync_security_tab_snapshot(&mut self) {
        self.ui_prefs = self.bridge.ui_preferences();
        self.unattended_password_configured = self.bridge.unattended_password_configured();
        self.unattended_placeholder_dirty = true;
    }
}
