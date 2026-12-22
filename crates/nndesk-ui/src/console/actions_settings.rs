//! 主控制台设置与自定义中继自动保存动作：乐观 revision 保存、扩展界面偏好同步与一键自建中继切换。
//!
//! 拆离自 `console/actions.rs` 以保持单文件 `<500` 行且职责单一。
//!
//! @author kongweiguang

#[path = "actions_hw_codec.rs"]
mod hw_codec;
#[path = "actions_sync_error.rs"]
mod sync_error;

use std::sync::Arc;

use gpui_kit::{Context, Focusable as _, Window};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{DeviceId, TransferId};

use crate::{
    bridge::UiExtraPreferences,
    console::{
        MainConsoleView, NoticeKind, SettingsSyncOperation, modals::ConsoleModal,
        settings_host_service::HostServiceActionKind,
    },
    theme::apply_theme_preference,
};

impl MainConsoleView {
    /// 修改核心设置草稿后立即触发乐观 revision 自动保存；返回是否落盘成功。
    ///
    /// 设计约束：仅在持久化返回 `Ok(saved)` 后才调用 `apply_theme_preference` 更新全局主题，
    /// 彻底杜绝保存失败时界面外观已漂移却伴随错误告警的视觉/状态分裂。
    pub(crate) fn commit_settings_change(
        &mut self,
        mutator: impl FnOnce(&mut AppSettings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut next = self.settings_draft.clone();
        mutator(&mut next);
        self.settings_draft = next.clone();
        let ok = match self
            .bridge
            .save_settings(next, self.settings_committed_revision)
        {
            Ok(saved) => {
                self.settings_committed_revision = saved.revision;
                self.settings_draft = saved;
                apply_theme_preference(
                    self.settings_draft.theme,
                    self.settings_draft.reduce_motion,
                    window.appearance(),
                    cx,
                );
                self.node_status = self.bridge.local_node_status();
                self.share_ticket = self.bridge.local_share_ticket();
                self.settings_save_error = None;
                self.settings_status_note = Some(format!(
                    "Saved automatically (revision #{})",
                    self.settings_committed_revision
                ));
                true
            }
            Err(err) => {
                if is_delegated_service_sync_error(&err) {
                    self.set_settings_sync_error_for_config(err);
                } else {
                    self.settings_save_error = Some(err);
                }
                self.settings_status_note = None;
                false
            }
        };
        cx.notify();
        ok
    }

    /// 修改扩展界面偏好后立即保存至桥接；返回是否落盘成功，失败时回滚至权威持久化快照并反馈真实原因。
    ///
    /// 成功后重新从桥接读取 `ui_preferences()`，确保本地 UI 不会在硬件开关后台落盘途中因旧快照覆盖而回退。
    pub(crate) fn commit_ui_prefs_change(
        &mut self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
        cx: &mut Context<Self>,
    ) -> bool {
        let mut next = self.bridge.ui_preferences();
        mutator(&mut next);
        let ok = match self.bridge.save_ui_preferences(next) {
            Ok(()) => {
                self.ui_prefs = self.bridge.ui_preferences();
                self.settings_save_error = None;
                self.settings_status_note = Some("Preferences saved automatically".to_owned());
                true
            }
            Err(err) => {
                self.ui_prefs = self.bridge.ui_preferences();
                self.settings_status_note = None;
                if is_delegated_service_sync_error(&err) {
                    self.set_settings_sync_error_for_config(err);
                } else {
                    self.settings_save_error = Some(err);
                }
                false
            }
        };
        cx.notify();
        ok
    }

    /// 将外部配置修订同步至窗口外观主题与自定义中继输入框（由 `render` 消费 `settings_ui_sync_dirty` 触发）。
    pub(crate) fn sync_settings_ui_with_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        apply_theme_preference(
            self.settings_draft.theme,
            self.settings_draft.reduce_motion,
            window.appearance(),
            cx,
        );
        match &self.settings_draft.relay_policy {
            RelayPolicy::Custom(urls) => {
                self.editing_custom_relay = true;
                let joined = urls.join(", ");
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(joined, window, cx);
                });
            }
            _ => {
                self.editing_custom_relay = false;
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
            }
        }
    }

    /// 将持久化后的 `AppSettings` 同步回草稿、修订号与自定义中继输入框。
    pub(crate) fn sync_settings_from_saved(
        &mut self,
        saved: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_committed_revision = saved.revision;
        match &saved.relay_policy {
            RelayPolicy::Custom(urls) => {
                self.editing_custom_relay = true;
                let joined = urls.join(", ");
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(joined, window, cx);
                });
            }
            _ => {
                self.editing_custom_relay = false;
            }
        }
        self.settings_draft = saved;
        self.node_status = self.bridge.local_node_status();
        self.share_ticket = self.bridge.local_share_ticket();
        self.settings_save_error = None;
        cx.notify();
    }

    /// 非阻塞一键切换至自建私有中继：在后台线程调用桥接并同步刷新设置草稿与自定义中继输入框。
    pub(crate) fn apply_custom_relay_async(
        &mut self,
        relay_url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = relay_url.trim().to_owned();
        if trimmed.is_empty() || self.relay_switch_busy {
            return;
        }
        self.relay_switch_busy = true;
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        let target_for_bg = trimmed.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.apply_custom_relay(&target_for_bg) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.relay_switch_busy = false;
                match result {
                    Ok(saved) => {
                        view.sync_settings_from_saved(saved, window, cx);
                        view.settings_status_note = Some(format!(
                            "Switched to the self-hosted relay (revision #{})",
                            view.settings_committed_revision
                        ));
                        view.show_notice(
                            NoticeKind::Success,
                            format!("Switched to and enabled the self-hosted relay: {trimmed}"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        if is_delegated_service_sync_error(&err) {
                            view.set_settings_sync_error_for_config(err.clone());
                        } else {
                            view.settings_save_error = Some(err.clone());
                        }
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程执行启用 Windows 后台系统服务（受控 UAC 提权，避免阻塞 GPUI 渲染线程）。
    pub(crate) fn enable_host_service_async(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_host_service_async(
            HostServiceActionKind::Enable,
            SettingsSyncOperation::EnableHostService,
            window,
            cx,
        );
    }

    /// 在后台线程执行停用并卸载 Windows 后台系统服务（受控 UAC 提权，完成后切回普通单进程模式）。
    pub(crate) fn disable_host_service_async(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_host_service_async(
            HostServiceActionKind::Disable,
            SettingsSyncOperation::DisableHostService,
            window,
            cx,
        );
    }

    /// 启用/停用 Windows 后台系统服务的共用后台调度：用户取消 UAC 仅展示温和提示而不写入持久化同步横幅。
    fn toggle_host_service_async(
        &mut self,
        action_kind: HostServiceActionKind,
        sync_operation: SettingsSyncOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_service_busy.is_some() {
            return;
        }
        self.host_service_busy = Some(action_kind);
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match action_kind {
                        HostServiceActionKind::Enable => bridge.enable_host_service(),
                        HostServiceActionKind::Disable => bridge.disable_host_service(),
                        HostServiceActionKind::RetryConnect => {
                            Err("Invalid system service toggle action".to_owned())
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let restarting = matches!(
                    &result,
                    Ok(msg) if msg.contains("正在重启") || msg.contains("restarting the app")
                );
                if !restarting {
                    view.host_service_busy = None;
                }
                view.host_service_status = view.bridge.host_service_status();
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match result {
                    Ok(msg) => {
                        view.settings_save_error = None;
                        view.complete_settings_sync_operation(sync_operation);
                        view.settings_status_note = Some(msg.clone());
                        view.show_notice(NoticeKind::Success, msg, cx);
                    }
                    Err(err)
                        if err.contains("取消") || err.to_ascii_lowercase().contains("cancel") =>
                    {
                        view.show_notice(NoticeKind::Info, err, cx);
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(err.clone(), sync_operation);
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 在后台线程重试后台系统服务 IPC 连接并刷新状态与硬件编解码快照。
    pub(crate) fn retry_host_service_connection_async(&mut self, cx: &mut Context<Self>) {
        if self.host_service_busy.is_some() {
            return;
        }
        self.host_service_busy = Some(HostServiceActionKind::RetryConnect);
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.retry_host_service_connection() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.host_service_busy = None;
                view.host_service_status = view.bridge.host_service_status();
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match result {
                    Ok(_) if view.host_service_status.ipc_online => {
                        view.settings_save_error = None;
                        view.complete_settings_sync_operation(
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.settings_status_note = Some("Reconnected to the background system service".to_owned());
                        view.show_notice(NoticeKind::Success, "Reconnected to the background system service", cx);
                    }
                    Ok(_) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(
                            "The background system service is not connected yet".to_owned(),
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.show_notice(NoticeKind::Info, "The background system service is not connected yet. Please retry later", cx);
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(
                            err.clone(),
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开修改本机名称弹层，预填当前本机设备名并全选以便直接键入替换，同时保存触发前焦点供关闭归还。
    pub(crate) fn open_rename_local_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial = self.settings_draft.device_name.clone();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        self.rename_error = None;
        self.active_modal = Some(ConsoleModal::RenameLocalDevice);
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 校验并提交修改本机名称请求，成功后同步设置修订号、刷新快照并提示。
    pub(crate) fn submit_rename_local_device(&mut self, cx: &mut Context<Self>) {
        let next_name = self.rename_device_input.read(cx).value().trim().to_owned();
        if next_name.is_empty() {
            self.rename_error = Some("The computer name cannot be empty".to_owned());
            cx.notify();
            return;
        }
        match self.bridge.rename_local_device(next_name) {
            Ok(updated) => {
                self.settings_committed_revision = updated.revision;
                self.settings_draft = updated.clone();
                self.close_modal(cx);
                self.refresh_snapshots(cx);
                self.show_notice(
                    NoticeKind::Success,
                    format!("Computer name changed to “{}”", updated.device_name),
                    cx,
                );
            }
            Err(err) => {
                self.rename_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 供组合根或控制台内打开居中端口映射管理模态框，按设备严格加载映射规则（保留旧方法名完全兼容）。
    pub fn open_port_forward_drawer_for(
        &mut self,
        device_id: Option<DeviceId>,
        cx: &mut Context<Self>,
    ) {
        self.open_port_forward_modal_for(device_id, cx);
    }

    /// 打开指定设备的居中端口映射管理模态框并同步刷新规则列表。
    pub fn open_port_forward_modal_for(
        &mut self,
        device_id: Option<DeviceId>,
        cx: &mut Context<Self>,
    ) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.file_drawer_open = false;
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.port_forward_drawer_device_id = resolved;
        self.active_modal = Some(ConsoleModal::PortForward {
            device_id: resolved,
        });
        self.defer_port_forward_modal_focus();
        self.port_forward_error = None;
        self.refresh_port_forward_rules_for(resolved);
        cx.notify();
    }

    /// 在后台线程取消进行中的文件传输并刷新任务列表。
    pub(crate) fn cancel_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.confirming_cancel_transfer = None;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .cancel_transfer(transfer_id)
                        .map(|()| bridge.transfers())
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(transfers) => {
                    view.transfers = transfers;
                    view.show_notice(NoticeKind::Info, "File transfer task cancelled", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程重试失败或取消的文件传输任务并刷新任务列表。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, "Retrying transfer…", cx);
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .retry_transfer(transfer_id)
                        .map(|_| bridge.transfers())
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(transfers) => {
                    view.transfers = transfers;
                    view.show_notice(NoticeKind::Success, "Added back to the transfer queue", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }
}

/// 判断错误是否属于委派后台系统服务同步/连接失败而非本地偏好落盘失败。
fn is_delegated_service_sync_error(err: &str) -> bool {
    err.contains("系统服务")
        || err.starts_with("同步「")
        || err.to_ascii_lowercase().contains("system service")
        || err.starts_with("Sync “")
}

/// 判断当前中继策略是否已启用指定自建中继地址（忽略首尾空白与末尾斜杠及大小写差异）。
pub fn relay_policy_matches_url(policy: &RelayPolicy, relay_url: &str) -> bool {
    let target = relay_url.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    match policy {
        RelayPolicy::Custom(urls) => urls.iter().any(|item| {
            item.trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(target)
        }),
        RelayPolicy::DefaultN0 | RelayPolicy::Disabled => false,
    }
}
