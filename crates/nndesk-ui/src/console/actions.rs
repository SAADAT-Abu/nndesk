//! 主控制台业务动作与状态协调方法：导航切换、快照刷新、无阻塞终端/文件传输/端口映射调度。
//!
//! 设置自动保存与自定义中继切换拆分至 `console/actions_settings.rs`，保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

#[path = "actions_launch.rs"]
mod launch;

use std::collections::HashMap;

use gpui_kit::Context;
use nndesk_domain::{Device, DeviceId};

pub use super::actions_settings::relay_policy_matches_url;
use crate::console::{
    CONSOLE_NOTICE_DURATION, ConsoleNav, ConsoleNotice, MainConsoleView, NoticeKind,
    SettingsSyncOperation, console_notice_should_expire,
    controlled_view::reconcile_controlled_nav_transition, modals::ConsoleModal, settings_hw_codec,
};

/// 统一清理主控台切换导航时必须关闭的全部瞬态模态弹层、设备菜单与抽屉标志（纯函数，供测试锁死防残留契约）。
pub fn clear_transient_overlays_for_nav<M>(
    active_modal: &mut Option<M>,
    device_menu_open: &mut bool,
    more_actions_open: &mut bool,
    file_drawer_open: &mut bool,
) {
    *active_modal = None;
    *device_menu_open = false;
    *more_actions_open = false;
    *file_drawer_open = false;
}

impl MainConsoleView {
    /// 解析退出「设置 / 账号 / 本机被控中」后的安全回退页面（设备已删除时自动回落首台设备或「快速连接」）。
    pub(crate) fn resolve_fallback_nav(&self) -> ConsoleNav {
        match self.last_non_settings_nav {
            ConsoleNav::Device(id) if self.devices.iter().any(|d| d.id == id) => {
                ConsoleNav::Device(id)
            }
            ConsoleNav::QuickAssist => self.last_non_settings_nav,
            _ => self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist),
        }
    }

    /// 静默刷新设备、mDNS 发现、入站被控会话、权限状态、协助票据/PIN、设置修订号、账号、更新与文件/端口快照。
    ///
    /// 设计约束：逐项做变更比对（diff-gate），仅当至少一项展示态数据发生实质变化时才调用 `cx.notify()`，
    /// 杜绝后台常驻主控台窗口在无变化轮询周期内反复触发 Metal/DX12 GPU 重绘。
    pub fn refresh_snapshots(&mut self, cx: &mut Context<Self>) {
        let mut ui_changed = false;

        let next_node_status = self.bridge.local_node_status();
        if next_node_status != self.node_status {
            self.node_status = next_node_status;
            ui_changed = true;
        }
        let next_perm = self.bridge.platform_permission_state();
        if next_perm != self.permission_state {
            self.permission_state = next_perm;
            ui_changed = true;
        }
        let next_ticket = self.bridge.local_share_ticket();
        if next_ticket != self.share_ticket {
            self.share_ticket = next_ticket;
            ui_changed = true;
        }
        let next_pin = self.bridge.local_temporary_pin();
        if next_pin != self.temporary_pin {
            self.temporary_pin = next_pin;
            ui_changed = true;
        }
        let persisted_settings = self.bridge.settings();
        if persisted_settings.revision != self.settings_committed_revision {
            self.settings_committed_revision = persisted_settings.revision;
            self.settings_draft = persisted_settings;
            self.settings_save_error = None;
            self.settings_status_note = None;
            self.settings_ui_sync_dirty = true;
            ui_changed = true;
        }
        let mut next_ui_prefs = self.bridge.ui_preferences();
        if self.hardware_codec_busy.is_some() {
            next_ui_prefs.hardware_codec_enabled = self.ui_prefs.hardware_codec_enabled;
        }
        if next_ui_prefs != self.ui_prefs {
            if next_ui_prefs.preferred_virtual_display_driver
                != self.ui_prefs.preferred_virtual_display_driver
                || next_ui_prefs.preferred_virtual_audio_driver
                    != self.ui_prefs.preferred_virtual_audio_driver
            {
                self.driver_selects_dirty = true;
            }
            self.ui_prefs = next_ui_prefs;
            ui_changed = true;
        }
        let next_unattended_configured = self.bridge.unattended_password_configured();
        if next_unattended_configured != self.unattended_password_configured {
            self.unattended_password_configured = next_unattended_configured;
            self.unattended_placeholder_dirty = true;
            ui_changed = true;
        }
        let next_devices = self.bridge.devices();
        if next_devices != self.devices {
            self.devices = next_devices;
            ui_changed = true;
        }
        let next_active_counts: HashMap<DeviceId, usize> = self
            .devices
            .iter()
            .map(|device| (device.id, self.bridge.active_session_count(&device.id)))
            .collect();
        if next_active_counts != self.active_session_counts {
            self.active_session_counts = next_active_counts;
            ui_changed = true;
        }
        let next_lan_peers = self.bridge.discovered_lan_peers();
        if next_lan_peers != self.lan_peers {
            self.lan_peers = next_lan_peers;
            ui_changed = true;
        }
        let was_controllers_empty = self.incoming_controllers.is_empty();
        let next_controllers = self.bridge.incoming_controllers();
        let now_controllers_empty = next_controllers.is_empty();
        if next_controllers != self.incoming_controllers {
            self.incoming_controllers = next_controllers;
            ui_changed = true;
        }
        let next_transfers = self.bridge.transfers();
        if next_transfers != self.transfers {
            self.transfers = next_transfers;
            ui_changed = true;
        }
        let pf_target = match self.active_modal {
            Some(ConsoleModal::PortForward { device_id }) => device_id
                .or_else(|| self.selected_device().map(|d| d.id))
                .or_else(|| self.devices.first().map(|d| d.id)),
            _ => self
                .port_forward_drawer_device_id
                .or_else(|| self.selected_device().map(|d| d.id)),
        };
        let next_pf_rules = match pf_target {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
        if next_pf_rules != self.port_forward_rules {
            self.port_forward_rules = next_pf_rules;
            ui_changed = true;
        }
        let next_account = self.bridge.account_snapshot();
        if next_account != self.account_snapshot {
            self.account_snapshot = next_account;
            ui_changed = true;
        }
        let next_update = self.bridge.update_status();
        let update_changed = next_update != self.update_status;
        if update_changed {
            self.update_status = next_update;
            ui_changed = true;
        }
        let suppress_update_panel = self.is_viewing_about_settings();
        let panel_was_open = self.update_panel.is_open();
        self.update_panel
            .sync_with_snapshot(&self.update_status, suppress_update_panel);
        if self.update_panel.is_open() != panel_was_open {
            ui_changed = true;
        }
        if self.update_panel.take_up_to_date_notice() {
            self.show_notice(NoticeKind::Success, "You are on the latest version", cx);
            ui_changed = true;
        }
        let next_host_service = self.bridge.host_service_status();
        if next_host_service != self.host_service_status {
            self.host_service_status = next_host_service;
            ui_changed = true;
        }
        let next_hardware_codec = self.bridge.hardware_codec_status();
        if next_hardware_codec != self.hardware_codec_status {
            self.hardware_codec_status = next_hardware_codec;
            ui_changed = true;
        }
        if self.settings_sync_error.is_some() {
            let should_clear = match self.settings_sync_error_operation {
                Some(SettingsSyncOperation::ConfigRevision(failed_revision)) => {
                    settings_hw_codec::settings_sync_error_recovered(
                        &self.host_service_status,
                        failed_revision,
                    )
                }
                Some(
                    SettingsSyncOperation::RetryHostService
                    | SettingsSyncOperation::EnableHostService,
                ) => self.host_service_status.ipc_online,
                Some(SettingsSyncOperation::DisableHostService) => {
                    !self.host_service_status.installed
                        && !self.host_service_status.delegated_active
                }
                Some(SettingsSyncOperation::ReprobeHardwareCodecs) | None => false,
            };
            if should_clear {
                self.clear_settings_sync_error();
                ui_changed = true;
            }
        }
        let new_fault_notice = settings_hw_codec::take_new_hardware_codec_fault_notice(
            &self.hardware_codec_status,
            self.last_hardware_codec_fault_notice_key.as_ref(),
        );
        if let Some((key, text)) = new_fault_notice {
            self.last_hardware_codec_fault_notice_key = Some(key);
            self.show_notice(NoticeKind::Info, text, cx);
        }
        if self.peripheral_driver_busy.is_none() {
            let mut next_drivers = self.bridge.peripheral_driver_snapshot();
            let preserve_error = next_drivers.last_error.is_none()
                && self.peripheral_drivers.last_error.is_some()
                && next_drivers.virtual_display == self.peripheral_drivers.virtual_display
                && next_drivers.virtual_audio == self.peripheral_drivers.virtual_audio;
            let changed = next_drivers.virtual_display != self.peripheral_drivers.virtual_display
                || next_drivers.virtual_audio != self.peripheral_drivers.virtual_audio;
            if preserve_error {
                next_drivers.last_error = self.peripheral_drivers.last_error.clone();
            }
            if next_drivers != self.peripheral_drivers {
                self.peripheral_drivers = next_drivers;
                ui_changed = true;
            }
            if changed {
                self.driver_selects_dirty = true;
            }
        }
        if let ConsoleNav::Device(id) = self.active_nav
            && !self.devices.iter().any(|item| item.id == id)
        {
            self.active_nav = self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist);
            ui_changed = true;
        }
        if was_controllers_empty
            && !now_controllers_empty
            && !matches!(
                self.active_nav,
                ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
            )
        {
            self.last_non_settings_nav = self.active_nav;
        }
        let fallback = self.resolve_fallback_nav();
        let (next_nav, next_dismissed) = reconcile_controlled_nav_transition(
            was_controllers_empty,
            now_controllers_empty,
            self.active_nav,
            self.active_modal.is_some(),
            self.controlled_view_dismissed,
            fallback,
        );
        if next_nav != self.active_nav || next_dismissed != self.controlled_view_dismissed {
            self.active_nav = next_nav;
            self.controlled_view_dismissed = next_dismissed;
            ui_changed = true;
        }
        if ui_changed {
            cx.notify();
        }
    }

    /// 按指定设备 ID 刷新端口映射规则列表（未指定时回退全局规则列表）。
    pub(crate) fn refresh_port_forward_rules_for(&mut self, device_id: Option<DeviceId>) {
        self.port_forward_rules = match device_id {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
    }

    /// 切换导航目标并收起残留的设备上下文浮层与右侧抽屉；进入账号、设置或被控页前记住原页面便于二次切回。
    pub fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
        let is_transient = matches!(
            nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        );
        if !is_transient {
            self.last_non_settings_nav = nav;
        } else if !matches!(
            self.active_nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        ) {
            self.last_non_settings_nav = self.active_nav;
        }
        self.active_nav = nav;
        if nav == ConsoleNav::QuickAssist {
            self.permission_state = self.bridge.platform_permission_state();
        } else if nav == ConsoleNav::Settings {
            if self.settings_tab == crate::console::settings_view::SettingsTab::Security {
                self.sync_security_tab_snapshot();
            }
            if self.peripheral_driver_busy.is_none() {
                self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
                self.driver_selects_dirty = true;
                if self.settings_tab == crate::console::settings_view::SettingsTab::Drivers {
                    self.pending_driver_silent_refresh = true;
                }
            }
        }
        if self.is_viewing_about_settings() && self.update_panel.is_open() {
            self.update_panel.dismiss(&self.update_status);
        }
        clear_transient_overlays_for_nav(
            &mut self.active_modal,
            &mut self.device_menu_open,
            &mut self.more_actions_open,
            &mut self.file_drawer_open,
        );
        self.rename_error = None;
        self.picker = Default::default();
        self.app_return_focus = None;
        self.port_forward_error = None;
        self.confirming_cancel_transfer = None;
        cx.notify();
    }

    /// 供会话控制中心「配置快捷键」跨窗直达主控台「设置 → 键盘」分页，同时收起残留弹窗并归还控制台焦点。
    pub fn open_keyboard_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.settings_tab = crate::console::settings_view::SettingsTab::Keyboard;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 供桌面被控置顶胶囊点击「详情」或侧栏折叠卡片点击时直达主控台「本机被控中」展开视图。
    pub fn open_being_controlled_view(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.incoming_controllers = self.bridge.incoming_controllers();
        self.controlled_view_dismissed = false;
        self.select_nav(ConsoleNav::BeingControlled, cx);
    }

    /// 顶部账号图标切换：非账号页时进入「账号与同步」，已在账号页时切回先前页面。
    pub(crate) fn toggle_account_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Account {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.account_snapshot = self.bridge.account_snapshot();
            self.select_nav(ConsoleNav::Account, cx);
        }
    }

    /// 顶部标题栏设置入口切换：非设置页时进入 6 分页设置并同步更新状态快照，已在设置页时切回先前页面。
    pub(crate) fn toggle_settings_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Settings {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.update_status = self.bridge.update_status();
            if self.peripheral_driver_busy.is_none() {
                self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
                self.driver_selects_dirty = true;
            }
            self.select_nav(ConsoleNav::Settings, cx);
        }
    }

    /// 判断当前主视图是否正停留在「设置 → 关于」完整更新卡片页（此时抑制右下角小浮层自动重复弹出）。
    pub(crate) fn is_viewing_about_settings(&self) -> bool {
        self.active_nav == ConsoleNav::Settings
            && self.settings_tab == crate::console::settings_view::SettingsTab::About
    }

    /// 响应标题栏按需「更新」图标点击：刷新更新快照并切换右下角非阻塞更新浮层的展开/收起。
    pub(crate) fn toggle_update_panel_from_titlebar(&mut self, cx: &mut Context<Self>) {
        self.update_status = self.bridge.update_status();
        self.update_panel.toggle_from_titlebar(&self.update_status);
        cx.notify();
    }

    /// 点击更新浮层「稍后 / 后台下载 / ×」或按 `Esc` 收起当前阶段浮层，保留顶栏更新图标以便随时再次点开。
    pub(crate) fn dismiss_update_panel(&mut self, cx: &mut Context<Self>) {
        self.update_panel.dismiss(&self.update_status);
        cx.notify();
    }

    /// 从轻量更新浮层点击「更新详情」直达主控台「设置 → 关于」完整应用更新卡片，并收起右下角浮层避免双卡片重叠。
    pub fn open_about_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.update_panel.dismiss(&self.update_status);
        self.settings_tab = crate::console::settings_view::SettingsTab::About;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 记录最近一次手动发起远程协助的目标并按对端 `EndpointIdentity` 保序去重（最多保留 6 条），同步持久化。
    pub(crate) fn record_recent_assist_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_key = extract_recent_endpoint_key(trimmed);
        self.recent_assist_targets.retain(|existing| {
            if let (Some(a), Some(b)) = (&target_key, extract_recent_endpoint_key(existing)) {
                a != &b
            } else {
                !existing.eq_ignore_ascii_case(trimmed)
            }
        });
        self.recent_assist_targets.insert(0, trimmed.to_owned());
        self.recent_assist_targets.truncate(6);
        self.persist_recent_assist_targets();
    }

    /// 将当前最近协助记录同步写入桥接持久化端口。
    pub(crate) fn persist_recent_assist_targets(&self) {
        let _ = self
            .bridge
            .save_recent_assist_targets(self.recent_assist_targets.clone());
    }

    /// 返回当前选中的设备引用；当未停留在单设备页时返回 `None`。
    pub(crate) fn selected_device(&self) -> Option<&Device> {
        match self.active_nav {
            ConsoleNav::Device(id) => self.devices.iter().find(|item| item.id == id),
            _ => None,
        }
    }

    /// 展示底部自动淡出的轻提示条，每次展示递增代次防止旧定时器误清后续消息。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some(ConsoleNotice {
            generation,
            kind,
            text: text.into(),
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(CONSOLE_NOTICE_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if console_notice_should_expire(view.notice.as_ref(), generation) {
                    view.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 复制文本到剪贴板并反馈结果，返回是否复制成功（严禁伪造成功态）。
    pub(crate) fn copy_text(
        &mut self,
        text: &str,
        success_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.bridge.copy_to_clipboard(text) {
            Ok(()) => {
                self.show_notice(NoticeKind::Success, success_message, cx);
                true
            }
            Err(err) => {
                self.show_notice(NoticeKind::Error, format!("Copy failed: {err}"), cx);
                false
            }
        }
    }
}

/// 从 `nnd1:...` 分享票据或裸 `EndpointId` 提取归一化节点标识键，用于最近连接去重。
fn extract_recent_endpoint_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("nnd1:") {
        nndesk_application::ShareTicket::decode(trimmed)
            .ok()
            .map(|t| t.address.endpoint_id.as_str().to_ascii_lowercase())
    } else {
        nndesk_domain::EndpointIdentity::parse(trimmed)
            .ok()
            .map(|ep| ep.as_str().to_ascii_lowercase())
    }
}
