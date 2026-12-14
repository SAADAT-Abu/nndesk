//! 被控端会话编排器：管理活跃会话、观看模式门禁、多槽位虚拟屏与多屏订阅编排及有界回收。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessMode, AccessPolicy, BruteForceGuard, DeviceOs, EndpointIdentity, SessionId,
    StreamProfile, TemporaryPin,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, StreamNegotiation,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::HostAuthVerifier,
        control_router::recompute_session_negotiation,
        display_slots::SessionVirtualDisplaySlots,
        incoming_handshake::pin_params_for_policy,
        slot_ownership::{VirtualDisplaySlotRegistry, extract_physical_displays},
    },
    ports::{
        media::{VirtualDisplayHandle, VirtualDisplayPort},
        transport::PeerTransport,
    },
};

/// 远程协助鉴权方式门控策略：严格约束入站连接允许使用的交互式认证方式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AssistAuthMode {
    TempPinOnly,
    UnattendedOnly,
    #[default]
    Both,
}

/// 被控端静态能力与初始显示器配置。
#[derive(Clone, Debug)]
pub struct HostSessionConfig {
    pub host_name: String,
    pub host_os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub displays: Vec<DisplayDescriptor>,
    pub default_profile: StreamProfile,
}

/// 已通过鉴权并建立协商的活跃入站会话记录。
#[derive(Clone, Debug)]
pub struct HostSessionRecord {
    pub session_id: SessionId,
    pub logical_session_id: uuid::Uuid,
    pub session_generation: u64,
    pub connection_purpose: crate::ports::transport::ConnectionPurpose,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub auth_method: AuthMethod,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub peer_capabilities: CodecCapabilities,
    pub initial_profile: StreamProfile,
    pub current_profile: StreamProfile,
    pub active_display_id: u16,
    pub subscribed_displays: BTreeMap<u16, StreamProfile>,
    pub force_relay: bool,
    pub selected_audio_output_device: Option<String>,
    pub selected_audio_input_device: Option<String>,
    pub accepted_at: DateTime<Utc>,
}

impl HostSessionRecord {
    /// 同一设备重编号时只迁移目标，保留已协商的分辨率和编码参数，避免拓扑尚未刷新时重新选屏。
    fn remap_active_display(&mut self, display_id: u16) {
        self.active_display_id = display_id;
        self.negotiated.display_id = display_id;
    }

    /// 只有桌面视频可以唤屏、枚举设备和挂载虚拟显示器。
    pub fn is_desktop_video_session(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::Desktop
            && !self.peer_capabilities.supported_codecs.is_empty()
    }

    /// 应用即使尚未绑定窗口也独占交互桌面，轻量工具不占位。
    pub fn owns_interactive_slot(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp
            || self.is_desktop_video_session()
    }
}

pub(crate) struct ActiveHostSession {
    pub record: HostSessionRecord,
    pub transport: Arc<dyn PeerTransport>,
    pub display_slots: SessionVirtualDisplaySlots,
    pub prefer_hardware_codec: bool,
    pub peer_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
}

pub(crate) struct HostInternalState {
    pub policy: AccessPolicy,
    pub assist_auth_mode: AssistAuthMode,
    pub platform_capabilities: HostPlatformCapabilities,
    pub brute_force: BruteForceGuard,
    pub temporary_pin: Option<TemporaryPin>,
    pub unattended_secret: Option<Vec<u8>>,
    pub config: HostSessionConfig,
    pub topology_generation: u64,
    pub last_physical_displays: Vec<DisplayDescriptor>,
    pub slot_registry: VirtualDisplaySlotRegistry,
    pub keep_virtual_displays_on_disconnect: bool,
    pub retained_virtual_displays: Vec<VirtualDisplayHandle>,
    pub discarded_retained_displays: Vec<VirtualDisplayHandle>,
    pub sessions: HashMap<SessionId, ActiveHostSession>,
    pub revoked_app_claims: VecDeque<(EndpointIdentity, uuid::Uuid)>,
    pub replaced_app_sessions: VecDeque<(SessionId, EndpointIdentity, uuid::Uuid)>,
}

impl HostInternalState {
    /// 递增全局显示器拓扑代际，供多会话拓扑送达追踪与异步枚举过期快照拦截使用。
    pub(crate) fn bump_topology_generation(&mut self) -> u64 {
        self.topology_generation = self.topology_generation.saturating_add(1);
        self.topology_generation
    }

    /// 保留最近的单应用物理编号供主动踢出定位；普通断线本身不撤权。
    pub(crate) fn remove_session(&mut self, session_id: SessionId) -> Option<ActiveHostSession> {
        let session = self.sessions.remove(&session_id)?;
        if session.record.connection_purpose
            == crate::ports::transport::ConnectionPurpose::StandaloneApp
        {
            if self.replaced_app_sessions.len() == 4096 {
                self.replaced_app_sessions.pop_front();
            }
            self.replaced_app_sessions.push_back((
                session.record.session_id,
                session.record.peer_endpoint.clone(),
                session.record.logical_session_id,
            ));
        }
        Some(session)
    }
}

/// 被控端核心编排器：强制执行访问策略、防爆破锁定、能力协商、多槽位虚拟屏归属隔离与同对端重连顶替回收。
pub struct HostSessionOrchestrator {
    pub(crate) admission: tokio::sync::Mutex<()>,
    pub(crate) interactive_desktop: fn() -> bool,
    pub(crate) virtual_display_op_lock: Mutex<()>,
    pub(crate) peer_handshake_locks: Mutex<HashMap<EndpointIdentity, Weak<tokio::sync::Mutex<()>>>>,
    pub(crate) state: Mutex<HostInternalState>,
    pub(crate) verifier: Arc<dyn HostAuthVerifier>,
    pub(crate) virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
}

impl HostSessionOrchestrator {
    /// 创建被控端编排器，注入安全策略、本机能力配置、鉴权核验器与可选多槽位虚拟屏端口。
    pub fn new(
        policy: AccessPolicy,
        config: HostSessionConfig,
        verifier: Arc<dyn HostAuthVerifier>,
        virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    ) -> Result<Self, AppError> {
        policy.validate()?;
        config.default_profile.validate()?;
        let last_physical_displays = extract_physical_displays(&config.displays);
        Ok(Self {
            admission: tokio::sync::Mutex::new(()),
            interactive_desktop: || false,
            virtual_display_op_lock: Mutex::new(()),
            peer_handshake_locks: Mutex::new(HashMap::new()),
            state: Mutex::new(HostInternalState {
                policy,
                assist_auth_mode: AssistAuthMode::Both,
                platform_capabilities: HostPlatformCapabilities::default(),
                brute_force: BruteForceGuard::new(),
                temporary_pin: None,
                unattended_secret: None,
                config,
                topology_generation: 1,
                last_physical_displays,
                slot_registry: VirtualDisplaySlotRegistry::new(),
                keep_virtual_displays_on_disconnect: false,
                retained_virtual_displays: Vec::new(),
                discarded_retained_displays: Vec::new(),
                sessions: HashMap::new(),
                revoked_app_claims: VecDeque::new(),
                replaced_app_sessions: VecDeque::new(),
            }),
            verifier,
            virtual_display_port,
        })
    }

    /// 组合根注入实时检查，避免把启动时未锁屏误当成永久授权。
    pub fn with_interactive_desktop(mut self, check: fn() -> bool) -> Self {
        self.interactive_desktop = check;
        self
    }

    /// 热更新远程协助鉴权模式（`TempPinOnly` / `UnattendedOnly` / `Both`）。
    pub fn set_assist_auth_mode(&self, mode: AssistAuthMode) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode = mode;
    }

    /// 查询当前生效的远程协助鉴权模式。
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode
    }

    /// 热更新宿主机平台能力与缺失权限声明。
    pub fn set_platform_capabilities(&self, capabilities: HostPlatformCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities = capabilities;
    }

    /// 查询当前缓存的宿主机平台能力矩阵快照。
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities
            .clone()
    }

    /// 热更新「断开远控后保留虚拟显示器」开关（默认关闭）。
    ///
    /// 设计意图：开启后远控会话断开（含同对端重连顶替）不再自动卸载该会话挂载的虚拟屏，
    /// 而是将句柄暂存于 `retained_virtual_displays` 供后续重连自动重新纳管，满足服务器常驻高分桌面需求。
    pub fn set_keep_virtual_displays_on_disconnect(&self, enabled: bool) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .keep_virtual_displays_on_disconnect = enabled;
        if !enabled {
            self.cleanup_retained_virtual_displays_if_disabled();
        }
    }

    /// 查询当前「断开远控后保留虚拟显示器」开关状态。
    pub fn keep_virtual_displays_on_disconnect(&self) -> bool {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .keep_virtual_displays_on_disconnect
    }

    /// 返回当前因断开保留而暂存、等待下次重连纳管的虚拟显示器句柄快照。
    pub fn retained_virtual_displays(&self) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .retained_virtual_displays
            .clone()
    }

    /// 取出并清空重连纳管时因设备已离线或失效而被丢弃的保留虚拟显示器句柄列表，供宿主日志/诊断显式记录。
    pub fn take_discarded_retained_displays(&self) -> Vec<VirtualDisplayHandle> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .expect("host state mutex poisoned")
                .discarded_retained_displays,
        )
    }

    /// 轮换本机 6 位临时协助 PIN 并返回新 PIN。
    pub fn rotate_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<TemporaryPin, AppError> {
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 按当前 `AccessPolicy.pin_rotation` 策略签发并替换本机 6 位临时协助 PIN。
    pub fn rotate_temporary_pin_with_policy(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 检查当前临时 PIN 是否仍有效；若缺失、已过期或已被单次消耗则自动按策略轮换。
    pub fn ensure_fresh_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(pin) = guard.temporary_pin.as_ref()
            && pin.is_active(now)
        {
            return Ok(pin.clone());
        }
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 配置或清除无人值守模式核验密钥。
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .unattended_secret = secret;
    }

    /// 更新运行期安全访问策略。
    pub fn update_access_policy(&self, policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        self.state.lock().expect("host state mutex poisoned").policy = policy;
        Ok(())
    }

    /// 返回当前生效的安全访问策略快照。
    pub fn access_policy(&self) -> AccessPolicy {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .policy
            .clone()
    }

    /// 返回被控端当前宣告的编码器能力矩阵。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities
            .clone()
    }

    /// 热更新被控端宣告的编码器与音频设备能力矩阵。
    pub fn update_host_capabilities(&self, capabilities: CodecCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities = capabilities;
    }

    /// 热更新被控端对外通告的计算机显示名称（用于用户修改本机名称后同步后续 `HostInfo`）。
    pub fn update_host_name(&self, host_name: impl Into<String>) {
        let next = host_name.into();
        let trimmed = next.trim();
        if !trimmed.is_empty() {
            self.state
                .lock()
                .expect("host state mutex poisoned")
                .config
                .host_name = trimmed.chars().take(64).collect();
        }
    }

    /// 查询被控端当前对外通告的计算机显示名称。
    pub fn host_name(&self) -> String {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .host_name
            .clone()
    }

    /// 按稳定设备名原子迁移槽位、订阅与主流编号，避免旧编号被其他屏幕复用后串流，并同步重算活跃屏的 `StreamNegotiation` 分辨率。
    pub fn update_displays(&self, displays: Vec<DisplayDescriptor>) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        Self::apply_displays_locked(&mut guard, displays);
    }

    /// 返回当前全局显示器拓扑快照及其单调递增代际，供多会话同步与过期枚举校验使用。
    pub fn displays_with_generation(&self) -> (u64, Vec<DisplayDescriptor>) {
        let guard = self.state.lock().expect("host state mutex poisoned");
        (guard.topology_generation, guard.config.displays.clone())
    }

    /// 判断指定会话当前是否仍处于活跃会话表中。
    pub fn is_session_active(&self, session_id: SessionId) -> bool {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .contains_key(&session_id)
    }

    /// 异步分辨率漂移枚举完成后的条件提交：
    /// 仅当 `session_id` 仍有效且当前 `topology_generation == expected_generation` 时才提交并推进代际；
    /// 若异步枚举期间用户关闭虚拟屏或发生其他拓扑变更导致代际已推进，直接拒绝过期快照返回 `None`。
    pub fn try_commit_drifted_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if guard.topology_generation != expected_generation
            || !guard.sessions.contains_key(&session_id)
        {
            return None;
        }
        Some(Self::apply_displays_locked(&mut guard, displays))
    }

    /// 锁内原子刷新缓存拓扑、对齐全部活跃/暂存虚拟屏编号、重算活跃会话协商参数并递增拓扑代际。
    fn apply_displays_locked(
        guard: &mut HostInternalState,
        displays: Vec<DisplayDescriptor>,
    ) -> u64 {
        let physical = extract_physical_displays(&displays);
        if !physical.is_empty() {
            guard.last_physical_displays = physical;
        }
        let host_caps = guard.config.capabilities.clone();
        for entry in guard.sessions.values_mut() {
            let remapped = entry.display_slots.reconcile_display_ids(&displays);
            if !remapped.is_empty() {
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                if let Some(&(_, new_active)) = remapped
                    .iter()
                    .find(|&&(old_id, _)| old_id == entry.record.active_display_id)
                {
                    entry.record.remap_active_display(new_active);
                }
            }
            if displays
                .iter()
                .any(|d| d.id == entry.record.active_display_id)
            {
                recompute_session_negotiation(entry, None, &host_caps, &displays, None);
            }
        }
        // 同步按稳定设备名对齐暂存的常驻虚拟屏句柄编号，防止重编号后旧 ID 被其他虚拟屏复用导致误清。
        for handle in &mut guard.retained_virtual_displays {
            if let Some(dev) = handle.device_name()
                && let Some(live) = displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            {
                handle.display_id = live.id;
            }
        }
        guard.config.displays = displays;
        guard.bump_topology_generation()
    }

    /// 驱动临时编号切换到真实编号时同步迁移主流和订阅，副屏重绑不改变当前主流。
    pub fn rebind_virtual_display_id(
        &self,
        session_id: SessionId,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        let rebound = entry
            .display_slots
            .rebind_display_id(old_display_id, new_display_id);
        if rebound {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
            if entry.record.active_display_id == old_display_id {
                entry.record.remap_active_display(new_display_id);
            }
        }
        rebound
    }

    /// 返回当前被控端已缓存的显示器拓扑快照。
    pub fn displays(&self) -> Vec<DisplayDescriptor> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .displays
            .clone()
    }

    /// 查询指定活跃会话当前绑定的目标主显示器标识。
    pub fn active_display_id(&self, session_id: SessionId) -> Option<u16> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.active_display_id)
    }

    /// 查询指定会话已激活的全部多槽位虚拟显示器句柄快照。
    pub fn session_virtual_displays(&self, session_id: SessionId) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.active_handles())
            .unwrap_or_default()
    }

    /// 查询指定会话当前所有单连接分窗订阅的 `(display_id -> StreamProfile)` 映射。
    pub fn subscribed_displays(&self, session_id: SessionId) -> BTreeMap<u16, StreamProfile> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.subscribed_displays().clone())
            .unwrap_or_default()
    }

    /// 返回当前所有活跃入站会话快照。
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// 显式同步指定会话的硬/软编解码偏好（含软编重建失败回滚场景），并重算返回权威 `StreamNegotiation`。
    pub fn set_session_hardware_codec(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        entry.prefer_hardware_codec = enabled;
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// 查询指定会话当前的硬/软编解码偏好（默认 `true`）。
    pub fn session_prefers_hardware_codec(&self, session_id: SessionId) -> Option<bool> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.prefer_hardware_codec)
    }

    /// 查询指定会话对端上报的扩展能力快照（旧版主控端未上报时为 `None`）。
    pub fn peer_capabilities_ext(&self, session_id: SessionId) -> Option<PeerCapabilitiesExtInfo> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .and_then(|entry| entry.peer_capabilities_ext.clone())
    }

    /// 获取或惰性创建按 `peer_id` 隔离的异步握手互斥锁，并自动回收已无活跃握手的弱引用条目。
    ///
    /// 设计原因：同一主控端并发重连时必须串行化完整握手至会话登记，确保后一条连接在鉴权后必然顶替前一条会话，
    /// 彻底根治双活跃视频会话与双编码泵竞态；采用 `Weak` 存储防止海量随机 `EndpointIdentity` 造成内存泄漏。
    pub(crate) fn peer_handshake_mutex(
        &self,
        peer_id: &EndpointIdentity,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .peer_handshake_locks
            .lock()
            .expect("peer handshake locks mutex poisoned");
        if let Some(existing) = guard.get(peer_id).and_then(Weak::upgrade) {
            return existing;
        }
        guard.retain(|_, weak| weak.strong_count() > 0);
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(peer_id.clone(), Arc::downgrade(&mutex));
        mutex
    }

    /// 撤权与准入串行，旧编号只映射同一对端及逻辑会话；记录限最近 4096 项。
    pub async fn revoke_standalone_session(&self, session_id: SessionId) -> Option<SessionId> {
        let _admission = self.admission.lock().await;
        let mut state = self.state.lock().expect("host state mutex poisoned");
        let claim = state
            .sessions
            .get(&session_id)
            .map(|session| &session.record)
            .filter(|record| {
                record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
            })
            .map(|record| (record.peer_endpoint.clone(), record.logical_session_id))
            .or_else(|| {
                state
                    .replaced_app_sessions
                    .iter()
                    .find(|(id, _, _)| *id == session_id)
                    .map(|(_, peer, logical)| (peer.clone(), *logical))
            })?;
        let active = state
            .sessions
            .values()
            .find(|session| {
                session.record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
                    && session.record.peer_endpoint == claim.0
                    && session.record.logical_session_id == claim.1
            })
            .map(|session| session.record.session_id);
        if !state.revoked_app_claims.contains(&claim) {
            if state.revoked_app_claims.len() == 4096 {
                state.revoked_app_claims.pop_front();
            }
            state.revoked_app_claims.push_back(claim);
        }
        active
    }

    /// 断开并回收单个入站会话（被动断网/通道结束路径）：移出活跃表、按常驻开关策略处理虚拟屏，再有界关闭底层传输。
    pub async fn disconnect_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        self.disconnect_session_inner(session_id, reason, deadline, false)
            .await
    }

    /// 主动踢出先封禁单应用逻辑身份并定位最新连接，桌面则只强制卸载指定会话的虚拟屏。
    pub async fn revoke_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        let revoke = self.revoke_standalone_session(session_id);
        let target = tokio::time::timeout(deadline.remaining(), revoke)
            .await
            .map_err(|_| AppError::Timeout("等待交互会话撤权超时".into()))?
            .unwrap_or(session_id);
        self.disconnect_session_inner(target, reason, deadline, true)
            .await
    }

    /// 先在硬件锁内摘除会话并交接槽位，再无锁关闭传输；驱动失败也要关闭连接并优先反馈清理错误。
    async fn disconnect_session_inner(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
        force_restore: bool,
    ) -> Result<bool, AppError> {
        let Some((session, restore)) = self.remove_session_and_restore(session_id, force_restore)
        else {
            return Ok(false);
        };
        let close = session.transport.close(reason, deadline.as_instant()).await;
        restore.and(close)?;
        Ok(true)
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.slot_registry.clear_all();
            guard.retained_virtual_displays.clear();
            if !guard.last_physical_displays.is_empty() {
                guard.config.displays = guard.last_physical_displays.clone();
            } else {
                guard.config.displays.retain(|d| !d.is_virtual);
            }
            guard.bump_topology_generation();
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for mut session in drained {
            {
                let _vdd_guard = self
                    .virtual_display_op_lock
                    .lock()
                    .expect("virtual display op mutex poisoned");
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let _ = session.display_slots.restore_all_for_session(port);
                }
            }
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
        }

        let restore_all_res = {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned");
            self.virtual_display_port
                .as_ref()
                .map_or(Ok(()), |port| port.restore_all())
        };
        restore_all_res?;
        Ok(())
    }
}
