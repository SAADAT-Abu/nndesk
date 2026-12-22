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
                    tracing::warn!("Failed to sync the active session hardware decoding preference to the host: {err}");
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

    /// 应用远端协商结果：同步本地 profile、更新编排器协商参数与活跃主显示器，
    /// 并唤醒所有会话窗口。热重协商与控制路径可复用同一入口。
    pub fn apply_negotiated_stream(&self, negotiation: StreamNegotiation) {
        let generation = self.snapshot().generation;
        self.sync_profile_from_negotiated(&negotiation);
        let _ = self.orchestrator.update_negotiated(generation, negotiation);
        self.notify_all_session_windows();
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
                snap.last_error = Some("The host is switching to the elevated system service; reconnecting automatically…".to_owned());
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
    ///
    /// P1-03/P1-04/P2-01：整个记录基线 + 更新 profile 过程在同一调和锁临界区内完成：
    /// - 当 `cursor_mode` 实际变化时，以**单次协调器锁**调用
    ///   `confirmed_presentation_identity(active_primary_display_id)` 原子取得完整的
    ///   `ConfirmedCursorPresentationIdentity`（连接代次、显示器、流绑定代次与 confirmed epoch
    ///   出自同一份状态，绝不拼接滞后的 `observed_bindings` 缓存）；
    /// - 直接由该身份构造 `CursorModeRequestFloor`（尚无已确认呈现时为 `None`）；
    /// - 同一临界区内更新 `request.profile` / `optimistic_profile` 等全部字段，
    ///   使调和回调根本无法插入“基线已记、profile 尚未写入”的窗口。
    pub fn remember_profile(&self, profile: StreamProfile) {
        // P2-01：先持有调和锁，整个“记录基线 + 写入 profile”作为单个原子临界区。
        let mut reconciliation = self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        // 检测 cursor_mode 是否变化：变化时以单次协调器锁原子取得完整转换身份基线。
        let previous_mode = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode;
        if previous_mode != profile.cursor_mode {
            let primary_display_id = self.orchestrator.snapshot().active_display_id.unwrap_or(0);
            let identity = self
                .cursor_coordinator
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .confirmed_presentation_identity(primary_display_id);
            reconciliation.request_floor = identity.map(|identity| super::CursorModeRequestFloor {
                connection_generation: identity.connection_generation,
                display_id: identity.display_id,
                stream_binding_generation: identity.stream_binding_generation,
                epoch: identity.epoch,
            });
        }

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
        drop(reconciliation);
    }

    /// 诊断/测试读取：当前是否记录着用户请求 `cursor_mode` 的完整转换身份基线。
    pub fn has_cursor_mode_request_floor(&self) -> bool {
        self.cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request_floor
            .is_some()
    }

    /// 当异步 `update_profile_hot` 下发失败时立即撤销乐观保护锁。
    pub fn clear_optimistic_profile(&self) {
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 根据协调器返回的精确 `CommittedCursorPresentation` 调和本地 `profile.cursor_mode`。
    ///
    /// 场景（P1-01/P1-02/P1-03）：用户切换游戏预设（`cursor_mode = GameRelativeLocked`）后宿主候选重建失败，
    /// 宿主回滚并重新广播保留的 `requested_mode = DesktopLocal`。若查看方不调和，
    /// 本地将永久卡在 `GameRelativeLocked`，且 `NegotiateStream` 清除乐观锁或 1500ms 守卫过期后
    /// 快照会复活被拒模式。
    ///
    /// 与旧版 `reconcile_cursor_mode_from_host` 的关键区别（P1-01）：
    /// 调和**仅**由协调器在**本次调用真实提交**迁移时返回的 `CommittedCursorPresentation` 驱动，
    /// 绝不把「消息受理成功」与「之前已提交的 epoch」错误配对。
    /// 控制消息到达路径（`on_presentation_changed_committed`）与帧呈现路径
    /// （`on_frame_presented_committed`）共用本方法，确保挂起的未来帧迁移在真正提交前绝不调和。
    ///
    /// P1-05/P1-04：控制到达与帧到达两条路径可能在协调器锁外并发回调，本方法必须先获取
    /// 单把调和串行化锁（`cursor_mode_reconciliation`），在临界区内原子完成：
    /// 1. 校验 `committed.connection_generation` 与当前协调器连接代次一致（拒绝旧连接迁移）；
    /// 2. 记录该显示器单调流绑定身份（对所有显示器均记录，供基线与诊断），
    ///    随后立即执行**主显示器门禁**：非当前主显示器的公告（含新绑定副屏）
    ///    直接返回 `false`，**绝不触碰 `request_floor` 或 `last_reconciled`**（P2-01）；
    /// 3. 校验与 `last_reconciled` 的单调性：同连接内旧流绑定代次，或同绑定下
    ///    `committed.epoch <= last.epoch` 的迁移均视为被超越，立即拒绝；
    /// 4. 请求基线门禁：仅当与 `request_floor` 的完整转换身份
    ///    `(connection_generation, display_id, stream_binding_generation)` 一致时，
    ///    才拒绝 `epoch <= floor.epoch`；主显示器上的新绑定代次使旧基线失效，
    ///    绝不拿旧绑定的大 epoch 误拒绝新绑定从 1/2 重新计数的回滚；
    /// 5. 应用 `orchestrator.reconcile_confirmed_cursor_mode` + `request.profile` + `optimistic_profile`，
    ///    并在释放锁前原子记账 `last_reconciled`、清除已消费/已超越的请求基线。
    ///
    /// 返回是否发生了调和（调用方据此递增 `cursor_revision` 驱动 UI 立即重绘）。
    pub fn reconcile_committed_cursor_presentation(
        &self,
        committed: &nndesk_application::CommittedCursorPresentation,
    ) -> bool {
        // P1-05/P1-04：先获取唯一调和串行化锁，将门禁、profile 应用与记账原子化。
        let mut reconciliation = self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        // 连接代次核验：拒绝旧连接代次的迟到已提交迁移。
        let current_connection_generation = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_generation();
        if committed.connection_generation != current_connection_generation {
            return false;
        }

        // P1-04：记录该显示器单调递增的流绑定身份（所有显示器均记录），
        // 供 `remember_profile` 解析完整基线与诊断使用。
        let update_binding = !matches!(
            reconciliation.observed_bindings.get(&committed.display_id),
            Some(existing)
                if existing.connection_generation == committed.connection_generation
                    && existing.stream_binding_generation
                        >= committed.stream_binding_generation
        );
        if update_binding {
            reconciliation.observed_bindings.insert(
                committed.display_id,
                super::ObservedDisplayBinding {
                    connection_generation: committed.connection_generation,
                    stream_binding_generation: committed.stream_binding_generation,
                },
            );
        }

        // P2-01：主显示器门禁必须先于 `request_floor`/`last_reconciled` 的检查与修改。
        // 副屏（即使带更新的流绑定代次）绝不能清除当前主显示器的请求基线，
        // 否则迟到的主屏旧 epoch 回调将有机会推翻用户的新模式选择。
        let primary_display_id = self.orchestrator.snapshot().active_display_id.unwrap_or(0);
        if committed.display_id != primary_display_id {
            return false;
        }

        // 权威单调门禁：同连接内旧流绑定代次，或同绑定下不严格更新的 epoch，均视为被超越。
        if let Some(last) = reconciliation.last_reconciled
            && last.connection_generation == committed.connection_generation
        {
            let older_binding =
                committed.stream_binding_generation < last.stream_binding_generation;
            let superseded_epoch = committed.stream_binding_generation
                == last.stream_binding_generation
                && committed.epoch <= last.epoch;
            if older_binding || superseded_epoch {
                return false;
            }
        }

        // 门禁 2（P1-04）：请求基线按完整转换身份作用域化。
        // 同一 `(connection, display, binding)` 下才拿 `epoch <= floor.epoch` 拒绝迟到的
        // 请求前公告；主显示器上的更新绑定代次使旧基线失效，不阻塞新绑定回滚调和。
        if let Some(floor) = reconciliation.request_floor
            && floor.connection_generation == committed.connection_generation
            && floor.display_id == committed.display_id
        {
            if committed.stream_binding_generation < floor.stream_binding_generation {
                // 同显示器旧绑定代次：陈旧迁移，拒绝。
                return false;
            }
            if committed.stream_binding_generation == floor.stream_binding_generation
                && committed.epoch <= floor.epoch
            {
                // 同一转换身份下未严格新于请求基线的 epoch：拒绝。
                return false;
            }
        }
        // 主显示器切换或主显示器上更新的流绑定代次使旧基线被超越，清除之。
        if let Some(floor) = reconciliation.request_floor
            && floor.connection_generation == committed.connection_generation
            && (floor.display_id != committed.display_id
                || floor.stream_binding_generation < committed.stream_binding_generation)
        {
            reconciliation.request_floor = None;
        }

        // 已通过全部门禁：在应用副作用前先记账本次已处理迁移，并清除已消费的请求基线，
        // 使后续低 epoch 迟到迁移与旧基线均无法再影响调和结果。
        reconciliation.last_reconciled = Some(super::LastReconciledCursorPresentation {
            connection_generation: committed.connection_generation,
            stream_binding_generation: committed.stream_binding_generation,
            epoch: committed.epoch,
        });
        reconciliation.request_floor = None;

        let host_requested_mode = committed.requested_mode;
        let current_mode = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode;
        if current_mode == host_requested_mode {
            // 模式一致：宿主接受了请求，清除基线后无需调和。
            return false;
        }

        // P1-02：耐久更新活会话编排器的 profile（不发送线缆 UpdateProfile），
        // 防止 NegotiateStream 清除乐观锁或守卫过期后快照复活被拒模式。
        self.orchestrator
            .reconcile_confirmed_cursor_mode(host_requested_mode);
        // 同步更新请求配置中的 cursor_mode。
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode = host_requested_mode;
        // 清除乐观覆盖中过期的 cursor_mode，保留其余乐观画质字段。
        let mut optimistic = self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some((_, profile)) = optimistic.as_mut()
            && profile.cursor_mode != host_requested_mode
        {
            profile.cursor_mode = host_requested_mode;
        }
        drop(optimistic);
        true
    }

    /// 读取当前活跃传输连接引用。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
