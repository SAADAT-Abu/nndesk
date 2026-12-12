//! 主控端会话编排器：负责建链、鉴权、流协商、代次防串扰、多屏订阅快照与有界断开回收。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, atomic::AtomicU32},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_domain::{
    AccessMode, DeviceId, DeviceOs, EndpointIdentity, RemoteSession, SessionGeneration, SessionId,
    SessionPhase, StreamProfile, TelemetrySnapshot,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, ControlMessage, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, ReliableInputEvent, StreamNegotiation,
};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, PeerTransport, TransportEndpoint},
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};

/// 旧连接释放修饰键与有界回收的独立微超时（200ms），严禁耗尽外层 10s 重连握手或关闭总预算。
pub const OLD_TRANSPORT_MICRO_TIMEOUT: Duration = Duration::from_millis(200);

/// 发起主控端远程桌面连接所需的完整请求参数。
#[derive(Clone, Debug)]
pub struct ViewerConnectRequest {
    pub target: PeerAddress,
    pub device_id: Option<DeviceId>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub auth_method: AuthMethod,
    pub credential: Vec<u8>,
    pub capabilities: CodecCapabilities,
    pub client_name: String,
    pub client_os: DeviceOs,
}

/// 面向 UI 渲染层的只读会话快照，避免 UI 直接锁住领域状态机或接触传输句柄。
#[derive(Clone, Debug)]
pub struct ViewerSessionSnapshot {
    pub session_id: SessionId,
    pub generation: SessionGeneration,
    pub phase: SessionPhase,
    pub target_endpoint: EndpointIdentity,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub negotiated: Option<StreamNegotiation>,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: Vec<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub telemetry: TelemetrySnapshot,
    pub last_error: Option<String>,
}

pub(crate) struct ViewerRuntimeState {
    pub session: RemoteSession,
    pub transport: Option<Arc<dyn PeerTransport>>,
    pub negotiated: Option<StreamNegotiation>,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: BTreeSet<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub remote_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
}

/// 主控端远程会话用例编排器，串行推进状态机并与 `PeerTransport` 协作执行四平面协议。
pub struct ViewerSessionOrchestrator {
    pub(crate) endpoint: Arc<dyn TransportEndpoint>,
    pub(crate) state: Mutex<ViewerRuntimeState>,
    pub(crate) mouse_seq: AtomicU32,
}

impl ViewerSessionOrchestrator {
    /// 基于初始目标与画质档位创建处于 `Idle` 状态的会话编排器。
    pub fn new(
        endpoint: Arc<dyn TransportEndpoint>,
        target_endpoint: EndpointIdentity,
        device_id: Option<DeviceId>,
        access_mode: AccessMode,
        profile: StreamProfile,
    ) -> Result<Self, AppError> {
        let session =
            RemoteSession::new(target_endpoint, device_id, access_mode, profile, Utc::now())?;
        Ok(Self {
            endpoint,
            state: Mutex::new(ViewerRuntimeState {
                session,
                transport: None,
                negotiated: None,
                displays: Vec::new(),
                active_display_id: None,
                subscribed_displays: BTreeSet::new(),
                force_relay: false,
                remote_os: None,
                remote_host_name: None,
                remote_capabilities: None,
                remote_capabilities_ext: None,
            }),
            mouse_seq: AtomicU32::new(1),
        })
    }

    /// 返回当前会话只读快照，供 GPUI 会话窗顶栏、控制中心与 HUD 消费。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let guard = self.state.lock().expect("viewer state mutex poisoned");
        self.snapshot_locked(&guard)
    }

    /// 获取当前活跃传输连接引用，供媒体解码管线读取 Plane 2 视频帧与 Plane 1 音频包。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.state
            .lock()
            .expect("viewer state mutex poisoned")
            .transport
            .clone()
    }

    /// 采样底层本机端点当前已观测到的直连地址列表，供遥测按活跃路径域提取本机（控制端）真实 IP。
    pub fn local_direct_addrs(&self) -> Vec<String> {
        self.endpoint.local_direct_addrs()
    }

    /// 执行完整建链生命周期：先脱离终态并推进代次，再更新画质档位、建链、鉴权、流协商并进入 `Streaming`。
    pub async fn connect(
        &self,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let expected_gen = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let now = Utc::now();
            let transition = guard.session.begin_connect(now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, now)?;
            transition.generation
        };

        self.run_handshake_pipeline(request, expected_gen, deadline)
            .await
    }

    /// 在断线或网络切换后推进会话代次、更新最新画质档位、尽力释放修饰键并执行有界重连。
    pub async fn reconnect(
        &self,
        reason: impl Into<String>,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let (old_transport, should_release_modifiers, next_gen) = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let now = Utc::now();
            let can_input = guard.session.can_send_input();
            let transition = guard.session.enter_reconnecting(reason, now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.remote_os = None;
            guard.remote_host_name = None;
            guard.remote_capabilities = None;
            guard.remote_capabilities_ext = None;
            (guard.transport.take(), can_input, transition.generation)
        };

        if let Some(transport) = old_transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            let close_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
            if !close_budget.is_zero() {
                let close_until = deadline.as_instant().min(Instant::now() + close_budget);
                let _ = tokio::time::timeout(
                    close_budget,
                    transport.close("reconnecting", close_until),
                )
                .await;
            }
        }

        {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            self.ensure_generation(&guard.session, next_gen)?;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, Utc::now())?;
        }

        self.run_handshake_pipeline(request, next_gen, deadline)
            .await
    }

    /// 按会话代次写入最新遥测指标，拒绝任何来自历史连接的迟到遥测数据。
    pub fn record_telemetry(
        &self,
        generation: SessionGeneration,
        snapshot: TelemetrySnapshot,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        guard
            .session
            .record_telemetry(generation, snapshot, Utc::now())?;
        Ok(())
    }

    /// 按会话代次动态更新远端推送的最新显示器拓扑。
    pub fn update_displays(
        &self,
        generation: SessionGeneration,
        displays: Vec<DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        if let Some(active_id) = guard.active_display_id
            && !displays.is_empty()
            && !displays.iter().any(|d| d.id == active_id)
        {
            guard.active_display_id = displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .map(|d| d.id);
        }
        guard
            .subscribed_displays
            .retain(|id| displays.is_empty() || displays.iter().any(|d| d.id == *id));
        guard.displays = displays;
        Ok(())
    }

    /// 按会话代次动态更新远端热切编码器/色度/分辨率后的最新流协商参数。
    pub fn update_negotiated(
        &self,
        generation: SessionGeneration,
        negotiated: StreamNegotiation,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        guard.active_display_id = Some(negotiated.display_id);
        guard.subscribed_displays.insert(negotiated.display_id);
        guard.negotiated = Some(negotiated);
        Ok(())
    }

    /// 有界优雅断开（对 `Disconnecting`/终态幂等）：递增代次、尽力释放修饰键并在共享截止时间内关闭传输。
    pub async fn disconnect(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (transport, should_release_modifiers, already_closing) = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let phase = guard.session.phase();
            if phase.is_terminal() {
                return Ok(self.snapshot_locked(&guard));
            }
            if phase == SessionPhase::Idle {
                guard.session.mark_closed(Utc::now())?;
                return Ok(self.snapshot_locked(&guard));
            }
            let can_input = guard.session.can_send_input();
            let already_closing = phase == SessionPhase::Disconnecting;
            if !already_closing {
                guard.session.begin_disconnect(Utc::now())?;
            }
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.force_relay = false;
            (guard.transport.take(), can_input, already_closing)
        };

        if let Some(transport) = transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            if !deadline.is_expired() {
                let closing_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    closing_budget,
                    transport.send_control(&ControlMessage::SessionClosing {
                        reason: reason.to_owned(),
                    }),
                )
                .await;
            }
            let _ = transport.close(reason, deadline.as_instant()).await;
        }

        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if !already_closing && guard.session.phase() == SessionPhase::Disconnecting {
            guard.session.mark_closed(Utc::now())?;
        }
        Ok(self.snapshot_locked(&guard))
    }

    /// 首次登记逻辑身份，重连只递增代次，禁止以设备身份隐式抢占。
    async fn run_handshake_pipeline(
        &self,
        request: ViewerConnectRequest,
        expected_gen: SessionGeneration,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let transport: Arc<dyn PeerTransport> = match self
            .endpoint
            .connect(request.target.clone(), deadline.as_instant())
            .await
        {
            Ok(conn) => Arc::from(conn),
            Err(err) => {
                self.mark_failed_if_current(expected_gen, err.to_string());
                return Err(err);
            }
        };

        if let Err(err) = self.transition_if_current(expected_gen, SessionPhase::Authenticating) {
            let _ = transport
                .close("generation superseded", deadline.as_instant())
                .await;
            return Err(err);
        }

        let handshake_result = async {
            let granted_mode = execute_viewer_auth(&transport, &request, deadline).await?;
            self.transition_if_current(expected_gen, SessionPhase::NegotiatingStream)?;
            if !request.capabilities.supported_codecs.is_empty() {
                let logical_session_id = self.snapshot().session_id.0;
                super::handshake::send_control_with_deadline(
                    &transport,
                    &ControlMessage::SessionReconnectClaim {
                        logical_session_id,
                        session_generation: expected_gen.0,
                    },
                    deadline,
                )
                .await?;
            }
            let bootstrap =
                execute_viewer_stream_negotiation(&transport, &request, deadline).await?;
            Ok::<_, AppError>((granted_mode, bootstrap))
        }
        .await;

        match handshake_result {
            Ok((granted_mode, bootstrap)) => {
                let commit_result = {
                    let mut guard = self.state.lock().expect("viewer state mutex poisoned");
                    match self.ensure_generation(&guard.session, expected_gen) {
                        Ok(()) => guard
                            .session
                            .transition_to(SessionPhase::Streaming, Utc::now())
                            .map(|_| {
                                guard
                                    .session
                                    .apply_granted_access_mode(granted_mode, Utc::now());
                                guard.active_display_id = Some(bootstrap.negotiated.display_id);
                                guard.subscribed_displays.clear();
                                guard
                                    .subscribed_displays
                                    .insert(bootstrap.negotiated.display_id);
                                guard.displays = bootstrap.displays;
                                guard.negotiated = Some(bootstrap.negotiated);
                                guard.remote_os = bootstrap.remote_os;
                                guard.remote_host_name = bootstrap.remote_host_name;
                                guard.remote_capabilities = bootstrap.remote_capabilities;
                                guard.remote_capabilities_ext = bootstrap.remote_capabilities_ext;
                                guard.transport = Some(Arc::clone(&transport));
                                self.snapshot_locked(&guard)
                            })
                            .map_err(AppError::from),
                        Err(err) => Err(err),
                    }
                };
                match commit_result {
                    Ok(snapshot) => Ok(snapshot),
                    Err(err) => {
                        let _ = transport
                            .close("generation superseded", deadline.as_instant())
                            .await;
                        Err(err)
                    }
                }
            }
            Err(err) => {
                let _ = transport
                    .close("handshake failed", deadline.as_instant())
                    .await;
                self.mark_failed_if_current(expected_gen, err.to_string());
                Err(err)
            }
        }
    }

    pub(crate) fn require_control_transport(&self) -> Result<Arc<dyn PeerTransport>, AppError> {
        let guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.access_mode() == AccessMode::ViewOnly {
            return Err(AppError::PermissionDenied(
                "当前为观看模式，禁止向远端执行控制操作".to_owned(),
            ));
        }
        if !guard.session.can_send_input() {
            return Err(AppError::InvalidState(format!(
                "当前阶段 {:?} 不允许发送远端控制指令",
                guard.session.phase()
            )));
        }
        guard
            .transport
            .clone()
            .ok_or_else(|| AppError::InvalidState("活动传输连接不存在".to_owned()))
    }

    pub(crate) fn ensure_generation(
        &self,
        session: &RemoteSession,
        expected: SessionGeneration,
    ) -> Result<(), AppError> {
        if !session.is_generation_current(expected) {
            return Err(AppError::Cancelled(format!(
                "会话代次已更新（期望 {}，当前 {}）",
                expected.0,
                session.generation().0
            )));
        }
        Ok(())
    }

    fn transition_if_current(
        &self,
        expected: SessionGeneration,
        next: SessionPhase,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, expected)?;
        guard.session.transition_to(next, Utc::now())?;
        Ok(())
    }

    fn mark_failed_if_current(&self, expected: SessionGeneration, reason: String) {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.is_generation_current(expected) && !guard.session.phase().is_terminal() {
            let _ = guard.session.mark_failed(reason, Utc::now());
        }
    }

    fn snapshot_locked(&self, guard: &ViewerRuntimeState) -> ViewerSessionSnapshot {
        ViewerSessionSnapshot {
            session_id: guard.session.id(),
            generation: guard.session.generation(),
            phase: guard.session.phase(),
            target_endpoint: guard.session.target_endpoint().clone(),
            access_mode: guard.session.access_mode(),
            profile: guard.session.profile().clone(),
            negotiated: guard.negotiated.clone(),
            displays: guard.displays.clone(),
            active_display_id: guard.active_display_id,
            subscribed_displays: guard.subscribed_displays.iter().copied().collect(),
            force_relay: guard.force_relay,
            remote_os: guard.remote_os,
            remote_host_name: guard.remote_host_name.clone(),
            remote_capabilities: guard.remote_capabilities.clone(),
            telemetry: guard.session.telemetry().clone(),
            last_error: guard.session.last_error().map(str::to_owned),
        }
    }
}
