//! 主控制台设置与自定义中继自动保存动作：乐观 revision 保存、扩展界面偏好同步与一键自建中继切换。
//!
//! 拆离自 `console/actions.rs` 以保持单文件 `<500` 行且职责单一。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, Focusable as _, Window};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{DeviceId, TransferId};

use crate::{
    bridge::{HardwareCodecMode, UiExtraPreferences},
    console::{MainConsoleView, NoticeKind, modals::ConsoleModal},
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
                    "已自动保存（修订号 #{}）",
                    self.settings_committed_revision
                ));
                true
            }
            Err(err) => {
                self.settings_save_error = Some(err);
                self.settings_status_note = None;
                false
            }
        };
        cx.notify();
        ok
    }

    /// 修改扩展界面偏好后立即保存至桥接；返回是否落盘成功，失败时回滚至持久化快照并反馈真实原因。
    pub(crate) fn commit_ui_prefs_change(
        &mut self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
        cx: &mut Context<Self>,
    ) -> bool {
        let previous = self.ui_prefs.clone();
        let mut next = previous.clone();
        mutator(&mut next);
        let ok = match self.bridge.save_ui_preferences(next.clone()) {
            Ok(()) => {
                self.ui_prefs = next;
                self.settings_save_error = None;
                self.settings_status_note = Some("已自动保存偏好设置".to_owned());
                true
            }
            Err(err) => {
                self.ui_prefs = previous;
                self.settings_save_error = Some(err);
                self.settings_status_note = None;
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
                            "已切换至自建中继（修订号 #{}）",
                            view.settings_committed_revision
                        ));
                        view.show_notice(
                            NoticeKind::Success,
                            format!("已切换并启用自建中继：{trimmed}"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.settings_save_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程执行启用或停用 Windows 后台系统服务（受控 UAC 提权，避免阻塞 GPUI 渲染线程）。
    pub(crate) fn toggle_host_service_async(
        &mut self,
        enable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_service_busy.is_some() {
            return;
        }
        self.host_service_busy = Some(enable);
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if enable {
                        bridge.enable_host_service()
                    } else {
                        bridge.disable_host_service()
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.host_service_busy = None;
                view.host_service_status = view.bridge.host_service_status();
                match result {
                    Ok(msg) => {
                        view.settings_save_error = None;
                        view.settings_status_note = Some(msg.clone());
                        view.show_notice(NoticeKind::Success, msg, cx);
                    }
                    Err(err) => {
                        view.settings_save_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开修改本机名称弹层，预填当前本机设备名并全选以便直接键入替换。
    pub(crate) fn open_rename_local_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial = self.settings_draft.device_name.clone();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        self.rename_error = None;
        self.active_modal = Some(ConsoleModal::RenameLocalDevice);
        cx.notify();
    }

    /// 校验并提交修改本机名称请求，成功后同步设置修订号、刷新快照并提示。
    pub(crate) fn submit_rename_local_device(&mut self, cx: &mut Context<Self>) {
        let next_name = self.rename_device_input.read(cx).value().trim().to_owned();
        if next_name.is_empty() {
            self.rename_error = Some("本机名称不能为空".to_owned());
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
                    format!("本机名称已修改为「{}」", updated.device_name),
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
        self.pending_root_focus = true;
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
                    view.show_notice(NoticeKind::Info, "已取消文件传输任务", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 切换「硬件编解码加速」全局开关：立即落盘偏好与同步系统服务；重新开启时在后台隔离探针安全核验驱动健康。
    pub(crate) fn toggle_hardware_codec_async(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.hardware_codec_reprobe_busy {
            return;
        }
        if !self.commit_ui_prefs_change(|p| p.hardware_codec_enabled = enabled, cx) {
            return;
        }
        self.hardware_codec_status = self.bridge.hardware_codec_status();
        if !enabled {
            self.show_notice(
                NoticeKind::Info,
                "已关闭硬件编解码加速，新会话将使用 OpenH264 软件编解码",
                cx,
            );
            cx.notify();
            return;
        }
        // 重新开启时走后台隔离探针确认硬件可用，避免卡顿 UI 线程且在异常驱动上零闪退。
        self.reprobe_hardware_codecs_async(cx);
    }

    /// 在后台线程触发强制跨进程硬件编解码重新检测，完成后更新设置状态并给出明确中文反馈。
    pub(crate) fn reprobe_hardware_codecs_async(&mut self, cx: &mut Context<Self>) {
        if self.hardware_codec_reprobe_busy {
            return;
        }
        self.hardware_codec_reprobe_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.reprobe_hardware_codecs() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.hardware_codec_reprobe_busy = false;
                match res {
                    Ok(status) => {
                        view.hardware_codec_status = status.clone();
                        match status.mode {
                            HardwareCodecMode::Active => {
                                view.show_notice(
                                    NoticeKind::Success,
                                    "硬件编解码加速已检测就绪，新会话自动启用",
                                    cx,
                                );
                            }
                            HardwareCodecMode::DriverFaultFallback => {
                                let code = status
                                    .fault_code_hex
                                    .as_deref()
                                    .map(|c| format!("（{c}）"))
                                    .unwrap_or_default();
                                view.show_notice(
                                    NoticeKind::Error,
                                    format!(
                                        "显卡驱动仍存在异常{code}，已继续保持软件编解码防崩溃保护"
                                    ),
                                    cx,
                                );
                            }
                            HardwareCodecMode::NoHardwareDetected => {
                                view.show_notice(
                                    NoticeKind::Info,
                                    "未检测到可用 GPU 硬件编解码器，当前使用软件编解码",
                                    cx,
                                );
                            }
                            HardwareCodecMode::ProbeUnavailable => {
                                view.show_notice(
                                    NoticeKind::Info,
                                    "硬件编解码能力检测暂时未完成，已临时使用软件编解码，可稍后再次点击「重新检测」重试",
                                    cx,
                                );
                            }
                            HardwareCodecMode::DisabledByUser
                            | HardwareCodecMode::DisabledByEnvOrCli => {}
                        }
                    }
                    Err(err) => {
                        view.show_notice(
                            NoticeKind::Error,
                            format!("重新检测硬件编解码失败：{err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 在后台线程重试失败或取消的文件传输任务并刷新任务列表。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, "正在重试传输…", cx);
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
                    view.show_notice(NoticeKind::Success, "已重新加入传输队列", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }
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
