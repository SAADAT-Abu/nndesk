//! `LiveViewerSession` 的属性读写器、乐观画质防覆盖快照与运行态查询子模块。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use nndesk_application::{
    AuthMethod, ControlMessage, FileTransferService, StreamNegotiation, ViewerSessionSnapshot,
    ports::{media::VirtualDisplaySpec, transport::PeerTransport},
};
use nndesk_domain::{DeviceId, QuickLaunchApp, SessionId, SessionPhase, StreamProfile};
use nndesk_ui::MacKeyMapping;

use super::{LiveViewerSession, MacKeyMappingReader, OPTIMISTIC_PROFILE_GUARD_WINDOW};
use crate::shared_peer::now_unix_us;

impl LiveViewerSession {
    /// 返回会话稳定领域主键。
    pub fn session_id(&self) -> SessionId {
        self.orchestrator.snapshot().session_id
    }

    /// 返回关联的设备簿主键（一次性远程协助时为 `None`）。
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// 返回用于绑定文件传输、端口映射与终端工具窗口的唯一隔离 `DeviceId`：
    /// 若为一次性远程协助（`device_id == None`），确定性映射为 `DeviceId(session_id.0)`，彻底根除串台到 `devices.first()` 的缺陷。
    pub fn effective_device_id(&self) -> DeviceId {
        self.device_id
            .unwrap_or_else(|| DeviceId(self.session_id().0))
    }

    /// 记录一次用户键鼠输入时间戳（供 `800ms` 交互无帧看门狗自动发 `RequestIdr` 使用）。
    pub fn record_user_interaction(&self) {
        self.last_interaction_us
            .store(now_unix_us(), Ordering::Release);
    }

    /// 读取最近一次用户交互的微秒时间戳。
    pub fn last_interaction_us(&self) -> u64 {
        self.last_interaction_us.load(Ordering::Acquire)
    }

    /// 读取当前会话的硬件解码器偏好。
    pub fn prefer_hardware_decoder(&self) -> bool {
        self.prefer_hardware_decoder.load(Ordering::Relaxed)
    }

    /// 更新当前会话的硬件解码器偏好。
    pub fn set_prefer_hardware_decoder(&self, enabled: bool) {
        self.prefer_hardware_decoder
            .store(enabled, Ordering::Relaxed);
    }

    /// 全局设置切换硬解偏好时同步活跃会话，并向被控端发起对应协商请求。
    /// 仅偏好实际变化时发送一次控制消息，避免重复加载已有会话；本地主/副屏解码器
    /// 会在收到被控端 ACK 或新 NegotiateStream 后按新偏好统一重建。
    pub(crate) fn propagate_hardware_decode_preference(&self, enabled: bool) {
        if self
            .prefer_hardware_decoder
            .swap(enabled, Ordering::Relaxed)
            == enabled
        {
            return;
        }
        if let Some(transport) = self.active_transport() {
            self.runtime.spawn(async move {
                if let Err(err) = transport
                    .send_control(&ControlMessage::SetHardwareCodec { enabled })
                    .await
                {
                    tracing::warn!("同步活跃会话硬解偏好至被控端失败：{err}");
                }
            });
        }
    }

    /// 读取当前会话是否开启强制安全中转（Relay）。
    pub fn is_force_relay_enabled(&self) -> bool {
        self.force_relay.load(Ordering::Acquire)
    }

    /// 为指定代次登记首次远端/管线异常原因；同代次已有记录时保留先到根因，
    /// 避免视频流与控制流同时断开时后到错误覆写更准确的首发诊断。
    pub(crate) fn record_remote_failure_once(
        &self,
        generation: nndesk_domain::SessionGeneration,
        reason: String,
    ) -> bool {
        let mut guard = self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard
            .as_ref()
            .is_some_and(|(existing_gen, _)| *existing_gen == generation)
        {
            return false;
        }
        *guard = Some((generation, reason));
        true
    }

    /// 配置“断开会话后自动锁屏”原子开关。
    pub fn set_lock_on_disconnect(&self, enabled: bool) {
        self.lock_on_disconnect.store(enabled, Ordering::Release);
    }

    /// 读取“断开会话后自动锁屏”状态。
    pub fn lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.load(Ordering::Acquire)
    }

    /// 原子消费一次“断开会话后自动锁屏”标志。
    pub fn take_lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.swap(false, Ordering::AcqRel)
    }

    /// 用被控端权威返回的 `StreamNegotiation` 同步本地 `profile` 并解除乐观保护锁。
    pub fn sync_profile_from_negotiated(&self, negotiated: &StreamNegotiation) {
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(negotiated.clone());
        let mut req = self.request.lock().unwrap_or_else(|p| p.into_inner());
        req.profile.preferred_codec = negotiated.selected_codec;
        req.profile.chroma = negotiated.chroma;
        req.profile.color_depth = negotiated.color_depth;
        req.profile.target_fps = negotiated.target_fps;
        req.profile.audio_enabled = negotiated.audio_enabled;
    }

    /// 配置建链成功后自动派发的快速启动应用。
    pub fn set_launch_app_on_connect(&self, app: Option<QuickLaunchApp>) {
        *self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = app;
    }

    /// 配置建链成功后自动切换的预设目标显示器 ID。
    pub fn set_preferred_display_id(&self, display_id: Option<u16>) {
        *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_id;
    }

    /// 配置 6 位纯数字凭据的备选鉴权方式。
    pub fn set_fallback_auth_method(&self, method: Option<AuthMethod>) {
        *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = method;
    }

    /// 注入本机主屏物理分辨率与刷新率。
    pub fn set_local_display_spec(&self, spec: Option<VirtualDisplaySpec>) {
        *self
            .local_display_spec
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = spec;
    }

    /// 读取本机主屏物理分辨率与刷新率快照。
    pub fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        *self
            .local_display_spec
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 注入实时读取跨平台 macOS 修饰键映射偏好的回调。
    pub fn set_mac_key_mapping_reader(&self, reader: MacKeyMappingReader) {
        *self
            .mac_key_mapping_reader
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(reader);
    }

    /// 读取当前生效的跨平台 macOS 修饰键映射偏好。
    pub fn mac_key_mapping(&self) -> MacKeyMapping {
        self.mac_key_mapping_reader
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|reader| reader())
            .unwrap_or_default()
    }

    /// 返回关联的应用层文件传输服务句柄。
    pub fn file_transfer(&self) -> &Arc<FileTransferService> {
        &self.file_transfer
    }

    /// 返回当前是否已将远端物理扬声器静音。
    pub fn is_host_muted(&self) -> bool {
        self.host_muted.load(Ordering::Relaxed)
    }

    /// 返回被控端是否触发 UAC / 安全桌面访问拒绝提示。
    pub fn uac_warning(&self) -> bool {
        self.uac_warning.load(Ordering::Relaxed)
    }

    /// 返回当前只读会话快照：优先保护在途乐观 `UpdateProfile` 不被 240ms 轮询闪回覆盖，收到 `NegotiateStream` 后平滑对齐权威参数。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let mut snap = self.orchestrator.snapshot();
        snap.force_relay = if snap.phase == SessionPhase::Streaming {
            self.active_transport_forced_relay.load(Ordering::Acquire)
        } else {
            self.force_relay.load(Ordering::Acquire)
        };
        let optimistic = self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .filter(|(ts, _)| ts.elapsed() < OPTIMISTIC_PROFILE_GUARD_WINDOW);
        if let Some((_, opt_profile)) = optimistic {
            snap.profile = opt_profile;
        } else if snap.negotiated.is_some()
            && let Some(neg) = self
                .synced_negotiated_profile
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            snap.profile.preferred_codec = neg.selected_codec;
            snap.profile.chroma = neg.chroma;
            snap.profile.color_depth = neg.color_depth;
            snap.profile.target_fps = neg.target_fps;
            snap.profile.audio_enabled = neg.audio_enabled;
        }
        if snap.phase == SessionPhase::Closed {
            if self.service_takeover_reconnecting.load(Ordering::Acquire) {
                snap.phase = SessionPhase::Reconnecting { attempt: 1 };
                snap.last_error = Some("被控端正在切换高权限系统服务，正在自动重连…".to_owned());
            } else if let Some((failed_gen, reason)) = self
                .remote_failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                && *failed_gen == snap.generation
            {
                snap.phase = SessionPhase::Failed;
                snap.last_error = Some(reason.clone());
            }
        }
        snap
    }

    /// 判断当前会话是否仍持有运行中的主解码线程。
    pub async fn is_decoder_running(&self) -> bool {
        let guard = self.active_pipelines.lock().await;
        guard.as_ref().is_some_and(|pipelines| {
            pipelines
                .decoder_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        })
    }

    /// 读取当前会话本地维护的请求档位配置副本，供控制面在解码能力受阻时构造回退协商请求。
    pub fn current_profile(&self) -> StreamProfile {
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .clone()
    }

    /// 记录用户主动发起的乐观 `StreamProfile` 更新，防止异步发送与远端回包窗口期内被 240ms 快照轮询覆盖。
    pub fn remember_profile(&self, profile: StreamProfile) {
        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), profile.clone()));
        self.audio_enabled.store(
            profile.audio_enabled && self.enable_audio_playback,
            Ordering::Relaxed,
        );
        self.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile = profile;
    }

    /// 当异步 `update_profile_hot` 下发失败时立即撤销乐观保护锁。
    pub fn clear_optimistic_profile(&self) {
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 读取当前活跃传输连接引用。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
