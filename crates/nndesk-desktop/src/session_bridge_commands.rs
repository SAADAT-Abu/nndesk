//! `DesktopSessionBridge` 的 `SessionCommandBridge` Trait 全方法实现子模块：
//! 隔离输入投递、多槽位虚拟屏挂载/拔除、单连接副屏拆窗/合并、本地音频设备选择与精确会话句柄窗口操作。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, DisplayModeDescriptor, IdrReason, ModifierMappingPolicy,
    ReliableInputEvent, RemotePowerAction, ShutdownDeadline, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{LinkDiagReport, PeerNetEnvSnapshot, PrivacyScreenMode, StreamProfile};
use nndesk_ui::{
    AckOutcome, AudioDeviceItem, MacKeyMapping, OfferedRemoteFilesSummary, PortForwardRuleView,
    SessionCommandBridge, SystemControlAck,
};
use tokio::sync::mpsc;
use tracing::warn;
use uuid::Uuid;

use super::{DesktopSessionBridge, ReliableInputQueueItem};
use crate::{runtime::WindowCommand, win_key_hook::KeyboardCaptureMode};

/// 将手动重连失败转换为面向用户的可读中文原因，避免把内部状态前缀或中继预检提示包成嵌套技术错误。
fn format_manual_reconnect_failure(err: &AppError) -> String {
    match err {
        AppError::InvalidState(message)
            if message.contains("中继") || message.to_lowercase().contains("relay") =>
        {
            message.clone()
        }
        AppError::Transport(message)
            if matches!(
                message.as_str(),
                "用户取消连接"
                    | "用户取消重连"
                    | "会话已关闭"
                    | "User cancelled the connection"
                    | "User cancelled the reconnection"
                    | "Session closed"
            ) =>
        {
            message.clone()
        }
        other => format!("Reconnection failed: {other}"),
    }
}

impl SessionCommandBridge for DesktopSessionBridge {
    /// 将重试交给实际活跃会话，桥层不缓存轮次。
    fn trigger_p2p_upgrade(&self) -> bool {
        self.session.trigger_p2p_upgrade()
    }
    /// 投递 Plane 0 可靠键鼠事件：仅在携带权威点击坐标的 `MouseButton { pos: Some(..), .. }` 前清空陈旧待发绝对移动，
    /// 避免覆盖滚轮或锁鼠无坐标点击前尚未发出的有效移动。
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String> {
        self.session.record_user_interaction();
        if matches!(event, ReliableInputEvent::MouseButton { pos: Some(_), .. }) {
            self.mouse_coalescer.clear_pending_absolute();
        }
        // GPUI 直发路径的抢同步标记与本次事件合并成单个 FIFO 项，与钩子路径完全同构。
        let pre_paste = self.pending_pre_paste.swap(false, Ordering::AcqRel);
        self.enqueue_reliable_input(event, pre_paste)
    }

    /// 覆写当前会话（或独立副屏窗口目标屏）的最新归一化鼠标绝对坐标，实现零排队滞后与 100% 停点保留。
    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String> {
        self.session.record_user_interaction();
        let target_display = self.secondary_display_id.unwrap_or(display_id);
        self.mouse_coalescer
            .push_absolute(target_display, x_norm, y_norm);
        Ok(())
    }

    /// 在非原生硬件原始位移接管路径下将相对位移饱和累加进合并器。
    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String> {
        self.session.record_user_interaction();
        if self.pointer_lock.delivers_hardware_deltas() {
            return Ok(());
        }
        self.mouse_coalescer.push_relative(dx, dy);
        Ok(())
    }

    fn release_all_modifiers(&self) -> Result<(), String> {
        let epoch = self.input_sequence.snapshot_epoch();
        match self
            .reliable_input_tx
            .try_send(ReliableInputQueueItem::ReleaseAllModifiers { epoch })
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.pending_release_all.store(true, Ordering::Release);
                let _ = self.input_sequence.mark_overflow();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err("The reliable input send channel is closed".to_owned())
            }
        }
    }

    fn switch_display(&self, display_id: u16) -> Result<(), String> {
        // 在发送 `SwitchDisplay` 前先登记目标屏期望映射，防止新屏首批包丢失或流重置被误归因到旧主屏。
        if let Some(iroh) = self.session.current_iroh_transport() {
            iroh.register_expected_video_display(display_id);
        }
        let orch = Arc::clone(&self.session.orchestrator);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.switch_display(display_id).await {
                session.release_unused_expected_video_display(display_id);
                warn!(display_id, "Failed to switch the remote display: {err}");
            }
        });
        Ok(())
    }

    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String> {
        self.request_virtual_display_impl(spec)
    }

    fn attach_virtual_display(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(), String> {
        self.attach_virtual_display_impl(slot, width, height, refresh_hz)
    }

    fn detach_virtual_display(&self, display_id: u16) -> Result<(), String> {
        self.detach_virtual_display_impl(display_id)
    }

    fn restore_physical_displays(&self) -> Result<(), String> {
        self.spawn_control(ControlMessage::RestoreDisplays, "restore_physical_displays")
    }

    fn detach_display_window(&self, display_id: u16) -> Result<(), String> {
        self.detach_display_window_impl(display_id)
    }

    fn merge_display_window(&self, display_id: u16) -> Result<(), String> {
        self.merge_display_window_internal(display_id)
    }

    fn detached_display_ids(&self) -> Vec<u16> {
        self.session.detached_display_ids()
    }

    fn is_secondary_display_window(&self) -> bool {
        self.secondary_display_id.is_some()
    }

    fn active_port_forward_count(&self) -> usize {
        self.port_forward_runtime.as_ref().map_or(0, |pf| {
            pf.active_count_for_session(
                self.session.session_id(),
                Some(self.session.effective_device_id()),
            )
        })
    }

    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.session_port_forward_rules_impl()
    }

    fn is_local_port_available(&self, local_port: u16) -> bool {
        self.session_is_local_port_available_impl(local_port)
    }

    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        self.session_recommend_available_local_port_impl(preferred)
    }

    fn add_port_forward_rule(
        &self,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.session_add_port_forward_rule_impl(name, local_port, remote_host, remote_port)
    }

    fn toggle_port_forward_rule(
        &self,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.session_toggle_port_forward_rule_impl(rule_id, enabled)
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.session_remove_port_forward_rule_impl(rule_id)
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.session_copy_to_clipboard_impl(text)
    }

    fn update_profile(&self, profile: StreamProfile) -> Result<(), String> {
        profile.validate().map_err(|err| err.to_string())?;
        self.session.remember_profile(profile.clone());
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.orchestrator.update_profile_hot(profile).await {
                sess.clear_optimistic_profile();
                warn!("Failed to hot switch the streaming quality preset: {err}");
            }
        });
        Ok(())
    }

    fn set_force_relay(&self, enabled: bool) -> Result<(), String> {
        // 先同步预检中继可用性：不可用时直接把中文原因交给 UI 横幅，绝不静默跳过。
        self.session.precheck_force_relay(enabled)?;
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.apply_force_relay(enabled).await {
                warn!(
                    enabled,
                    "Failed to switch the session secure relay path: {err}"
                );
            }
        });
        Ok(())
    }

    fn is_force_relay_enabled(&self) -> bool {
        self.session.is_force_relay_enabled()
    }

    /// 异步拨号完成后由 UI 轮询消费错误，避免同步派发被误判为切换成功。
    fn take_force_relay_error(&self) -> Option<String> {
        self.session.take_force_relay_error()
    }

    fn request_idr(&self, reason: IdrReason) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sec_id = self.secondary_display_id;
        self.session.runtime.spawn(async move {
            let res = match sec_id {
                Some(did) => orch.request_idr_for_display(did, reason).await,
                None => orch.request_idr(reason).await,
            };
            if let Err(err) = res {
                warn!("Failed to request a remote IDR key frame: {err}");
            }
        });
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::PrivacyScreen { enabled },
            "set_privacy_screen",
        )
    }

    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::LockRemoteInput { locked },
            "set_lock_remote_input",
        )
    }

    fn set_host_muted(&self, muted: bool) -> Result<(), String> {
        self.set_host_muted_impl(muted)
    }

    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String> {
        self.set_mic_passthrough_impl(enabled)
    }

    fn set_voice_intercom(&self, enabled: bool) -> Result<(), String> {
        self.set_voice_intercom_impl(enabled)
    }

    fn clear_pending_voice_requests(&self) {
        self.session.clear_pending_voice_requests();
    }

    fn set_always_on_top(&self, enabled: bool) -> Result<(), String> {
        self.set_always_on_top_impl(enabled)
    }

    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String> {
        self.spawn_control(ControlMessage::PowerAction(action), "send_power_action")
    }

    fn capture_screenshot(&self) -> Result<String, String> {
        self.capture_screenshot_impl()
    }

    fn export_diagnostics(&self) -> Result<String, String> {
        self.export_diagnostics_impl()
    }

    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String> {
        self.upload_dropped_files_at_impl(paths, None)
    }

    fn upload_dropped_files_at(
        &self,
        paths: Vec<String>,
        drop_target: Option<(u16, u16, u16)>,
    ) -> Result<(), String> {
        self.upload_dropped_files_at_impl(paths, drop_target)
    }

    fn open_file_transfer(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or("The current session has no main console window mounted")?;
        let _ = tx.send(WindowCommand::OpenFileTransferWindow {
            device_id: self.session.effective_device_id(),
        });
        Ok(())
    }

    fn open_port_forward(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or("The current session has no main console window mounted")?;
        let _ = tx.send(WindowCommand::OpenConsolePortForwardDrawer {
            device_id: Some(self.session.effective_device_id()),
        });
        Ok(())
    }

    fn open_remote_terminal(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or("The current session has no main console window mounted")?;
        let _ = tx.send(WindowCommand::OpenTerminalWindow {
            device_id: self.session.effective_device_id(),
        });
        Ok(())
    }

    fn open_shortcut_settings(&self) -> Result<(), String> {
        if let Some(tx) = &self.window_cmd_tx {
            let _ = tx.send(WindowCommand::OpenConsoleShortcutSettings);
        }
        Ok(())
    }

    /// 触发一次有界手动重连；早期失败（阶段/代次尚未推进）必须写入一次性错误槽并立即唤醒 UI，
    /// 避免等待覆盖层/失败卡片上的「重新连接」按钮永久停留在加载态。
    fn reconnect(&self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        let reconnect_error = Arc::clone(&self.reconnect_error);
        *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
            if let Err(err) = session
                .reconnect_and_restart("user requested reconnect", deadline)
                .await
            {
                warn!("Controller manual reconnection failed: {err}");
                *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format_manual_reconnect_failure(&err));
                session.notify_all_session_windows();
            }
        });
        Ok(())
    }

    fn take_reconnect_error(&self) -> Option<String> {
        self.reconnect_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    fn disconnect(&self, reason: &str) -> Result<(), String> {
        self.disconnect_impl(reason)
    }

    fn disconnect_with_auto_lock(&self, lock_before_disconnect: bool) -> Result<(), String> {
        self.disconnect_with_auto_lock_impl(lock_before_disconnect)
    }

    fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        self.local_display_spec_impl()
    }

    fn mac_key_mapping(&self) -> MacKeyMapping {
        self.session.mac_key_mapping()
    }

    /// 返回当前平台是否支持可靠隐藏本地系统光标（Linux 仅 X11 支持，Wayland 诚实返回 false）。
    fn supports_local_cursor_hiding(&self) -> bool {
        super::os_state::native_hide_supported()
    }

    /// 隐藏/恢复本地系统光标并返回操作系统确认结果；委托共享状态机（P2-01）。
    ///
    /// 事务语义：首次 acquiring 隐藏所有权时若 OS 确认失败，立即回滚
    /// `HIDDEN_CURSOR_OWNERS` 与本桥的本地隐藏标记，绝不泄漏所有权；
    /// 只有返回 `true` 时调用方才允许把自身状态置为已隐藏。
    /// 释放路径由状态机优先检查 `pending_native_cursor_restore`（Bug A），
    /// 确保挂起恢复未被确认前重复调用不会经相等 fast-path 谎报成功。
    fn set_local_cursor_hidden(&self, hidden: bool) -> bool {
        self.native_cursor_visibility
            .set_local_cursor_hidden(hidden)
    }

    /// 返回最近一次原生光标隐藏是否已确认失败。
    fn native_hide_failed(&self) -> bool {
        super::os_state::native_hide_failed()
    }

    /// 轮询指定显示器的最新光标状态快照，供 UI 层计算唯一渲染决策。
    fn poll_viewer_cursor_snapshot(
        &self,
        display_id: u16,
    ) -> Option<nndesk_ui::bridge::ViewerCursorSnapshot> {
        let target_display = self.secondary_display_id.unwrap_or(display_id);
        Some(self.session.cursor_snapshot_for_display(target_display))
    }

    fn poll_system_control_acks(&self) -> Vec<SystemControlAck> {
        let after = self.last_seen_ack_seq.load(Ordering::Acquire);
        let (newest, acks) = self.session.system_control_acks_since(after);
        if newest > after {
            self.last_seen_ack_seq.store(newest, Ordering::Release);
        }
        acks
    }

    fn poll_tracked_system_control_acks(&self) -> Vec<nndesk_ui::TrackedSystemControlAck> {
        // 带序号安全回执已由会话级状态机唯一消费，窗口桥不再重复返回并二次提交。
        let _ = &self.last_seen_tracked_ack_seq;
        Vec::new()
    }

    fn poll_security_control_feedback(&self) -> Vec<AckOutcome> {
        let after = self.last_seen_security_feedback_seq.load(Ordering::Acquire);
        let (newest, outcomes) = self.session.security_feedback_since(after);
        if newest > after {
            self.last_seen_security_feedback_seq
                .store(newest, Ordering::Release);
        }
        outcomes
    }

    fn shared_control_ack_tracker(&self) -> Option<Arc<Mutex<nndesk_ui::SystemControlAckTracker>>> {
        Some(Arc::clone(&self.session.control_ack_tracker))
    }

    fn supports_tracked_system_control(&self) -> bool {
        self.session
            .orchestrator
            .remote_capabilities_ext()
            .is_some_and(|ext| ext.supports(nndesk_protocol::FEAT_SYSTEM_CONTROL_TRACKED_ACK))
    }

    fn set_privacy_mode_request(
        &self,
        mode: PrivacyScreenMode,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        if let Some(request_seq) = request_seq
            && self.supports_tracked_system_control()
        {
            return self.spawn_control(
                ControlMessage::TrackedSetPrivacyMode { mode, request_seq },
                "set_privacy_mode",
            );
        }
        self.set_privacy_mode(mode)
    }

    fn set_lock_remote_input_request(
        &self,
        locked: bool,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        if let Some(request_seq) = request_seq
            && self.supports_tracked_system_control()
        {
            return self.spawn_control(
                ControlMessage::TrackedLockRemoteInput {
                    locked,
                    request_seq,
                },
                "set_lock_remote_input",
            );
        }
        self.set_lock_remote_input(locked)
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), String> {
        self.spawn_control(ControlMessage::SetPrivacyMode { mode }, "set_privacy_mode")
    }
    fn set_lock_on_disconnect(&self, enabled: bool) {
        self.session.set_lock_on_disconnect(enabled);
    }
    fn set_restore_host_audio(&self, restore_on_disconnect: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetRestoreHostAudio {
                restore_on_disconnect,
            },
            "set_restore_host_audio",
        )
    }
    fn set_audio_volume(&self, volume: f32) -> Result<(), String> {
        self.session.set_audio_volume(volume);
        Ok(())
    }
    fn audio_volume(&self) -> f32 {
        self.session.audio_volume()
    }
    fn audio_output_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_output_devices()
    }
    fn selected_audio_output_device(&self) -> Option<String> {
        self.session.selected_local_audio_output_device()
    }
    fn select_audio_output_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_output_device(device_id)
    }
    fn audio_input_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_input_devices()
    }
    fn selected_audio_input_device(&self) -> Option<String> {
        self.session.selected_local_audio_input_device()
    }
    fn select_audio_input_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_input_device(device_id)
    }
    fn set_hardware_codec(&self, enabled: bool) -> Result<(), String> {
        self.session.set_prefer_hardware_decoder(enabled);
        self.spawn_control(
            ControlMessage::SetHardwareCodec { enabled },
            "set_hardware_codec",
        )
    }
    fn request_display_modes(&self, display_id: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::ListDisplayModes { display_id },
            "request_display_modes",
        )
    }
    fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.session.available_display_modes(display_id)
    }
    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayMode {
                display_id,
                width,
                height,
                refresh_hz,
            },
            "set_display_mode",
        )
    }
    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayDpiScale {
                display_id,
                scale_percent,
            },
            "set_display_scale",
        )
    }
    fn set_keyboard_hook_state(&self, canvas_active: bool, capture_system_combos: bool) {
        let hwnd = self
            .window_target
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(|target| target.win32_hwnd)
            .unwrap_or(0);
        let generation = self.hook_generation.load(Ordering::Acquire);
        self.keyboard_hook.update_capture_target(
            hwnd,
            KeyboardCaptureMode::Desktop,
            generation,
            canvas_active,
            capture_system_combos,
        );
    }
    /// 同步钩子捕获路径的修饰键映射策略快照：钩子线程只做一次原子读，绝不查询会话快照或偏好锁。
    fn set_hook_modifier_policy(&self, policy: ModifierMappingPolicy) {
        self.hook_modifier_policy.store(policy);
    }
    /// 切换锁鼠模式：退出锁鼠时同步清空残留的相对位移累加器，防止切回绝对模式后光标被旧相对增量拉偏。
    fn set_pointer_lock_active(&self, active: bool) {
        if !active {
            self.mouse_coalescer.clear_pending_relative();
        }
        self.pointer_lock.set_active(active);
    }
    fn set_window_opacity(&self, opacity: f32) -> Result<(), String> {
        self.set_window_opacity_impl(opacity)
    }
    fn set_mini_window_mode(&self, enabled: bool) -> Result<(), String> {
        self.set_mini_window_mode_impl(enabled)
    }
    fn request_input_elevation(&self) -> Result<(), String> {
        self.request_input_elevation_impl()
    }
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        self.local_net_env_snapshot_impl()
    }
    fn diagnostic_direct_endpoints(&self) -> Vec<String> {
        self.diagnostic_direct_endpoints_impl()
    }
    fn run_link_diagnostics(&self) -> Result<LinkDiagReport, String> {
        self.run_link_diagnostics_impl()
    }
    fn pre_paste_clipboard_sync(&self) {
        self.pre_paste_clipboard_sync_impl();
    }
    fn offered_remote_files_summary(&self) -> Option<OfferedRemoteFilesSummary> {
        self.offered_remote_files_summary_impl()
    }
    fn has_offered_remote_files(&self) -> bool {
        self.has_offered_remote_files_impl()
    }
    fn begin_virtual_file_drag_out(&self) -> Result<(), String> {
        self.begin_virtual_file_drag_out_impl()
    }
    fn save_offered_remote_files(&self) -> Result<String, String> {
        self.save_offered_remote_files_impl()
    }
}
