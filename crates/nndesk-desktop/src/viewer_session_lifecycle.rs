//! 主控端会话建链、断线重连、单连接副屏分窗订阅/退订、强制安全中转（Relay）与优雅退出生命周期管理子模块。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, PeerCapabilitiesExtInfo, ShutdownDeadline, ViewerSessionSnapshot,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::LiveViewerSession;
use crate::{
    viewer_force_relay::apply_force_relay_to_target, viewer_pumps::start_viewer_pipelines,
};

/// 构造桌面主控端建链/重连握手完成后向被控端声明的扩展能力集合。
/// 显式宣告 `FEAT_CURSOR_PRESENTATION`，使被控端向本端发送现代光标呈现迁移与按流状态消息。
fn viewer_capabilities_ext() -> PeerCapabilitiesExtInfo {
    PeerCapabilitiesExtInfo {
        feature_bits: nndesk_protocol::KNOWN_FEATURE_BITS
            | nndesk_protocol::FEAT_CURSOR_PRESENTATION,
        hw_encode: false,
        capture_backend: String::new(),
    }
}

/// 判定失败切屏后是否应回收预登记的期望视频显示器槽位：
/// 目标屏若仍是当前活跃观察屏或某个已订阅拆出副屏，其槽位仍需保留；否则释放防止幽灵等待 IDR。
pub(crate) fn should_release_expected_display_after_switch_failure(
    display_id: u16,
    active_display_id: Option<u16>,
    detached_display_ids: &[u16],
) -> bool {
    active_display_id != Some(display_id) && !detached_display_ids.contains(&display_id)
}

impl LiveViewerSession {
    /// 准备建链取消令牌并在可抢占的前提下获取 `lifecycle_lock`：
    /// 严禁在获取 `lifecycle_lock` 前覆盖旧 `connect_cancel` 令牌，防止冲掉并发 `disconnect_and_stop` 发出的用户关闭取消信号；
    /// 持锁后复检 `closed_by_user`，杜绝窗口关闭后后台重连任务拉起僵尸连接。
    async fn prepare_cancellable_connect(
        &self,
        reset_token: bool,
    ) -> Result<(CancellationToken, tokio::sync::MutexGuard<'_, ()>), AppError> {
        if self.closed_by_user.load(Ordering::Acquire) {
            return Err(AppError::Transport("Session closed".to_owned()));
        }
        let existing_token = self
            .connect_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let guard = tokio::select! {
            biased;
            _ = existing_token.cancelled() => {
                if !reset_token || self.closed_by_user.load(Ordering::Acquire) {
                    return Err(AppError::Transport("User cancelled the connection".to_owned()));
                }
                self.lifecycle_lock.lock().await
            }
            guard = self.lifecycle_lock.lock() => guard,
        };
        if self.closed_by_user.load(Ordering::Acquire) {
            return Err(AppError::Transport("Session closed".to_owned()));
        }
        let token = {
            let mut slot = self
                .connect_cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if reset_token {
                *slot = CancellationToken::new();
            } else if slot.is_cancelled() {
                return Err(AppError::Transport(
                    "User cancelled the connection".to_owned(),
                ));
            }
            slot.clone()
        };
        Ok((token, guard))
    }

    /// 执行真实 Iroh QUIC 建链、鉴权（含 6 位数字无人值守密码回退）、流协商并启动解码与四平面接收泵；
    /// 建链成功后自动触发 `on_transport_ready` 热替换关联的端口映射隧道句柄。
    pub async fn connect_and_start(
        self: &Arc<Self>,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (connect_token, _lifecycle_guard) = self.prepare_cancellable_connect(false).await?;
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.reset_voice_state();
        let snapshot = tokio::select! {
            biased;
            _ = connect_token.cancelled() => {
                let _ = self.orchestrator.disconnect("User cancelled the connection", ShutdownDeadline::from_timeout(Duration::from_millis(500))).await;
                return Err(AppError::Transport("User cancelled the connection".to_owned()));
            }
            res = self.connect_or_reconnect_with_fallback(false, "", deadline) => res?,
        };
        // 新连接代次在启动接收泵前由会话唯一重置安全状态机与光标协调器，
        // 防止各窗口重置竞态、旧回执串代及旧代次光标形状缓存污染新连接。
        self.reset_security_control_session();
        self.reset_cursor_coordinator_for_connection(snapshot.generation);
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        if let Some(ref host_name) = snapshot.remote_host_name {
            self.notify_remote_host_name(snapshot.remote_os, host_name);
        }
        let _ = self
            .orchestrator
            .send_peer_capabilities_ext(viewer_capabilities_ext())
            .await;
        self.start_media_and_rx_loops(&snapshot).await?;
        // 媒体与接收泵就绪后立即唤醒所有会话窗口，让 UI 快照在首帧前同步切换到最新阶段/代次。
        self.notify_all_session_windows();
        self.notify_transport_ready();
        let final_snapshot = self.apply_preferred_display_if_needed(snapshot).await;
        self.resubscribe_detached_displays().await;
        self.dispatch_pending_launch_app().await;
        Ok(final_snapshot)
    }

    /// 断开旧管线后以新代次重新建链并恢复主屏及全部已拆出副屏解码，同时热替换端口映射底层连接不断监听端口。
    pub async fn reconnect_and_restart(
        self: &Arc<Self>,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (connect_token, _lifecycle_guard) = self.prepare_cancellable_connect(true).await?;
        self.service_takeover_reconnecting
            .store(false, Ordering::Release);
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.reset_voice_state();
        self.stop_active_pipelines(deadline).await;
        self.clear_generation_caches();
        let snapshot = tokio::select! {
            biased;
            _ = connect_token.cancelled() => {
                let _ = self.orchestrator.disconnect("User cancelled the reconnection", ShutdownDeadline::from_timeout(Duration::from_millis(500))).await;
                return Err(AppError::Transport("User cancelled the reconnection".to_owned()));
            }
            res = self.connect_or_reconnect_with_fallback(true, reason, deadline) => res?,
        };
        self.reset_security_control_session();
        self.reset_cursor_coordinator_for_connection(snapshot.generation);
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        if let Some(ref host_name) = snapshot.remote_host_name {
            self.notify_remote_host_name(snapshot.remote_os, host_name);
        }
        let _ = self
            .orchestrator
            .send_peer_capabilities_ext(viewer_capabilities_ext())
            .await;
        self.start_media_and_rx_loops(&snapshot).await?;
        // 重连成功后立即唤醒全部会话窗口，避免 UI 滞后到下一次 240ms 轮询才离开等待/断线态。
        self.notify_all_session_windows();
        self.notify_transport_ready();
        let final_snapshot = self.apply_preferred_display_if_needed(snapshot).await;
        self.resubscribe_detached_displays().await;
        Ok(final_snapshot)
    }

    /// 在同一 `LiveViewerSession` 内订阅指定副屏以供独立副屏窗口渲染（严禁新建第二条 `LiveViewerSession`）。
    pub async fn subscribe_detached_display(&self, display_id: u16) -> Result<(), AppError> {
        let _ = self.ensure_display_slot(display_id);
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id);
        // 订阅发出前预注册副屏槽位，确保该屏首包丢失/流重置时仍能精确归因并补发 RequestIdr。
        if let Some(iroh) = self.current_iroh_transport() {
            iroh.register_expected_video_display(display_id);
        }
        let profile = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .clone();
        if let Err(err) = self
            .orchestrator
            .subscribe_display(display_id, profile)
            .await
        {
            // 订阅被编排器拒绝时必须完整回滚预登记槽位与期望显示映射，避免残留幽灵副屏状态。
            self.detached_displays
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&display_id);
            self.per_display_slots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&display_id);
            self.per_display_wakeups
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&display_id);
            self.per_display_rendered_images
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&display_id);
            if let Some(iroh) = self.current_iroh_transport() {
                iroh.release_display(display_id);
            }
            return Err(err);
        }
        Ok(())
    }

    /// 切屏失败时回滚预登记的期望显示器槽位：若目标屏当前仍是活跃观察屏或已订阅的拆出副屏，
    /// 则保留其接收槽位；否则释放 `IncomingVideoQueue` 与发送槽位，避免失败切屏残留幽灵期望槽位。
    pub(crate) fn release_unused_expected_video_display(&self, display_id: u16) {
        let active_display_id = self.snapshot().active_display_id;
        let detached = self.detached_display_ids();
        if !should_release_expected_display_after_switch_failure(
            display_id,
            active_display_id,
            &detached,
        ) {
            return;
        }
        if let Some(iroh) = self.current_iroh_transport() {
            iroh.release_display(display_id);
        }
    }

    /// 关闭拆出的独立副屏窗口时仅退订该 `display_id` 并回收其从属解码线程，绝不断开主连接或触发自动锁屏。
    pub async fn unsubscribe_detached_display(&self, display_id: u16) -> Result<(), AppError> {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        // 退订显示器时同步清空协调器中该显示器的全部光标状态，防止旧形状缓存跨显示器泄漏。
        self.clear_cursor_display(display_id);
        if let Some(pipelines) = self.active_pipelines.lock().await.as_ref() {
            pipelines.stop_secondary_decoder(display_id).await;
        }
        // 若该 display_id 恰好也是主窗口当前观察的 active_display_id，不向被控端发 UnsubscribeDisplay 以免停掉主画面。
        if self.orchestrator.snapshot().active_display_id == Some(display_id) {
            return Ok(());
        }
        if let Some(iroh) = self.current_iroh_transport() {
            iroh.release_display(display_id);
        }
        self.orchestrator.unsubscribe_display(display_id).await
    }

    /// 清空旧代次残留的显示器分辨率档位缓存与未消费 `SystemControlAck` 队列。
    pub fn clear_generation_caches(&self) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.reset_security_control_session();
        *self
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 按统一绝对截止时间停止全部主/副屏解码线程、收发循环并优雅关闭底层 Iroh 传输连接；
    /// 若存在正在打洞/重连中的挂起建链协程，先立即触发 `connect_cancel` 抢占唤醒以免阻塞在 `lifecycle_lock` 上。
    pub async fn disconnect_and_stop(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.closed_by_user.store(true, Ordering::Release);
        self.service_takeover_reconnecting
            .store(false, Ordering::Release);
        self.connect_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cancel();
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.clear_remote_failure();
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.stop_active_pipelines(deadline).await;
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.orchestrator.disconnect(reason, deadline).await
    }

    /// 重连成功后自动向被控端重新订阅所有仍处于打开状态的独立副屏窗口。
    async fn resubscribe_detached_displays(&self) {
        let detached = self.detached_display_ids();
        if detached.is_empty() {
            return;
        }
        let profile = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .clone();
        for display_id in detached {
            if let Some(iroh) = self.current_iroh_transport() {
                iroh.register_expected_video_display(display_id);
            }
            if self
                .orchestrator
                .subscribe_display(display_id, profile.clone())
                .await
                .is_err()
                && let Some(iroh) = self.current_iroh_transport()
            {
                iroh.release_display(display_id);
            }
        }
    }

    /// 通知外部注册的传输就绪钩子（用于会话建链/重连后原地热更新端口映射隧道的底层连接）。
    fn notify_transport_ready(&self) {
        let Some(transport) = self.active_transport() else {
            return;
        };
        let hook = self
            .on_transport_ready
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(
                self.session_id(),
                Some(self.effective_device_id()),
                transport,
            );
        }
    }

    /// 若本次会话携带建链后立即启动的快速启动应用，则在进入推流态后立即派发 `LaunchRemoteApp`。
    async fn dispatch_pending_launch_app(&self) {
        let app = self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let Some(app) = app else {
            return;
        };
        let Some(transport) = self.active_transport() else {
            return;
        };
        if let Err(err) = transport
            .send_control(&ControlMessage::LaunchRemoteApp {
                name: app.name,
                executable_path: app.executable_path,
                args: app.args,
            })
            .await
        {
            warn!(
                "Failed to dispatch the quick launch app command after the link was established: {err}"
            );
        }
    }

    /// 执行建链或重连：支持强制安全中转（清空直连候选）、终态（`Closed`/`Failed`）自动走 `begin_connect` 推进代次重连，以及 6 位数字密码回退 `UnattendedPassword`。
    async fn connect_or_reconnect_with_fallback(
        &self,
        is_reconnect: bool,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let mut req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // 重连前刷新目标节点的最新云端心跳与 mDNS 直连地址，避免继续拨打对端换绑/重启前遗留的失效 UDP 端口。
        if is_reconnect
            && let Some(refresher) = self
                .peer_address_refresher
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        {
            let refreshed = refresher(&req.target);
            req.target = refreshed.clone();
            self.request
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .target = refreshed;
        }
        if self.force_relay.load(Ordering::Acquire) {
            let local_relay = self.local_home_relay();
            let resolution =
                apply_force_relay_to_target(&mut req.target, true, local_relay.as_deref());
            if !resolution.has_relay() {
                return Err(AppError::InvalidState(
                    crate::viewer_force_relay::FORCE_RELAY_UNAVAILABLE_REASON.to_owned(),
                ));
            }
        }
        if !self.prefer_hardware_decoder() && !req.capabilities.supported_codecs.is_empty() {
            req.capabilities.supported_codecs = vec![VideoCodecKind::H264];
            req.capabilities.supports_yuv444 = false;
            req.capabilities.supports_hdr10 = false;
            req.profile.preferred_codec = VideoCodecKind::H264;
            req.profile.chroma = ChromaSubsampling::Yuv420;
            req.profile.color_depth = ColorDepth::Bit8;
        }
        let fallback_method = *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let first = if is_reconnect && !self.orchestrator.snapshot().phase.is_terminal() {
            self.orchestrator
                .reconnect(reason, req.clone(), deadline)
                .await
        } else {
            self.orchestrator.connect(req.clone(), deadline).await
        };

        let snapshot = match first {
            Ok(snapshot) => Ok(snapshot),
            Err(AppError::AuthFailed(first_err)) => {
                let Some(alt_method) = fallback_method.filter(|m| *m != req.auth_method) else {
                    return Err(AppError::AuthFailed(first_err));
                };
                if deadline.is_expired() {
                    return Err(AppError::AuthFailed(first_err));
                }
                let mut retry_req = req;
                retry_req.auth_method = alt_method;
                match self.orchestrator.connect(retry_req, deadline).await {
                    Ok(snapshot) => {
                        self.request
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .auth_method = alt_method;
                        *self
                            .fallback_auth_method
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = None;
                        Ok(snapshot)
                    }
                    Err(AppError::AuthFailed(second_err))
                        if second_err.contains("未启用所选鉴权方式")
                            || second_err
                                .contains("not enabled the selected authentication method") =>
                    {
                        Err(AppError::AuthFailed(first_err))
                    }
                    Err(err) => Err(err),
                }
            }
            Err(other) => Err(other),
        }?;
        if self.active_transport_forced_relay.load(Ordering::Acquire) {
            self.orchestrator.set_force_relay(true).await?;
            return Ok(self.orchestrator.snapshot());
        }
        Ok(snapshot)
    }

    /// 若启动请求指定了 `preferred_display_id` 且与初始协商显示器不同，立即下发切屏指令。
    async fn apply_preferred_display_if_needed(
        &self,
        snapshot: ViewerSessionSnapshot,
    ) -> ViewerSessionSnapshot {
        let preferred = *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(target_id) = preferred else {
            return snapshot;
        };
        let needs_switch = snapshot.active_display_id != Some(target_id)
            && (snapshot.displays.is_empty()
                || snapshot.displays.iter().any(|d| d.id == target_id));
        if !needs_switch {
            return snapshot;
        }
        // 切屏指令发出前先登记目标屏期望映射，确保切换瞬间首批包丢失/重置也能精确归因并自愈。
        if let Some(iroh) = self.current_iroh_transport() {
            iroh.register_expected_video_display(target_id);
        }
        match self.orchestrator.switch_display(target_id).await {
            Ok(()) => self.orchestrator.snapshot(),
            Err(err) => {
                self.release_unused_expected_video_display(target_id);
                warn!(
                    preferred_display_id = target_id,
                    "Failed to switch to the preset target display after the link was established: {err}"
                );
                snapshot
            }
        }
    }

    /// 清除历史远端异常断开错误与 UAC 安全桌面告警标记。
    fn clear_remote_failure(&self) {
        *self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.uac_warning.store(false, Ordering::Relaxed);
    }

    /// 启动并注册当前活跃解码线程与异步接收泵。
    async fn start_media_and_rx_loops(
        self: &Arc<Self>,
        snapshot: &ViewerSessionSnapshot,
    ) -> Result<(), AppError> {
        self.stop_active_pipelines(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;
        let pipelines = start_viewer_pipelines(self, snapshot).await?;
        let mut guard = self.active_pipelines.lock().await;
        *guard = Some(pipelines);
        Ok(())
    }

    /// 控制泵被强制中止时不会执行尾部清理，停止后仍须按会话令牌撤回远端挂载。
    async fn stop_active_pipelines(&self, deadline: ShutdownDeadline) {
        self.reset_voice_state();
        *self.audio_cmd_tx.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let active = self.active_pipelines.lock().await.take();
        if let Some(pipelines) = active {
            pipelines.shutdown(deadline).await;
        }
        crate::viewer_virtual_files::clear_offered_remote_files(self);
    }
}
