//! 收敛状态、完整期望配置及修订号合并规则。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_infrastructure::{HostServiceConfigPatch, HostServiceSnapshot, PatchValue};

/// 快照读/写与离线判定共用的原子代次戳记：绑定 `snapshot_epoch` 与 `connection_gen`，
/// 防止 `endpoint_rejected` 或重连前后在途的旧轮询响应覆盖最新状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SnapshotStamp {
    pub(super) epoch: u64,
    pub(super) generation: u64,
}

/// 显式连接/身份/配置收敛状态；`Ready` 是唯一对外在线态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConvergenceState {
    #[default]
    Disconnected,
    Connected,
    IdentityVerified,
    ConfigSynchronized,
    Ready,
}

/// UI 和测试读取的一致性收敛快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigConvergenceSnapshot {
    pub state: ConvergenceState,
    pub desired_config_revision: u64,
    pub synced_config_revision: u64,
    pub restart_pending: bool,
    /// 当前是否要求服务返回修订回执；旧服务兼容降级会明确改为 `false`。
    pub config_revisioned: bool,
}

/// 完整期望配置及单调修订号；增量补丁只在这里合并，绝不在各调用点分别维护偏好。
#[derive(Clone, Debug)]
pub(super) struct DesiredConfigState {
    pub(super) config: HostServiceConfigPatch,
    pub(super) desired_config_revision: u64,
    pub(super) synced_config_revision: u64,
    pub(super) revisioned: bool,
}

impl DesiredConfigState {
    /// 创建期望配置；生产完整初始补丁从修订 1 开始，兼容测试空配置从 0 开始。
    fn new(mut config: HostServiceConfigPatch, revisioned: bool) -> Self {
        config.unattended_secret_b64 = normalize_secret_patch(config.unattended_secret_b64);
        let has_config = config != HostServiceConfigPatch::default();
        let desired_config_revision = u64::from(revisioned || has_config);
        Self {
            config,
            desired_config_revision,
            synced_config_revision: 0,
            revisioned,
        }
    }

    /// 将增量补丁合并进完整快照，并返回新 revision；线缆元数据不允许调用方伪造。
    pub(super) fn merge_patch(&mut self, patch: HostServiceConfigPatch) -> u64 {
        merge_config_patch(&mut self.config, patch);
        self.desired_config_revision = self.desired_config_revision.saturating_add(1);
        self.desired_config_revision
    }

    /// 生成准备发送的完整补丁；版本化模式附带本次 revision，旧版模式显式留空。
    pub(super) fn full_patch(&self) -> HostServiceConfigPatch {
        let mut patch = self.config.clone();
        patch.config_revision = self.revisioned.then_some(self.desired_config_revision);
        patch
    }
}

/// 连接状态与期望配置共用一把锁，保证 UI 读到的 revision 和 Ready 来自同一时刻。
pub(super) struct ConnectionState {
    pub(super) state: ConvergenceState,
    pub(super) connection_gen: u64,
    /// 当前连接代次内已收到过匹配 `expected_endpoint_id` 的新鲜服务快照；用于避免已刚拉取未移交快照时重复 `GetSnapshot`，
    /// 并在断线、Endpoint 拒绝或身份失败后强制重拉最新快照。
    pub(super) snapshot_verified_gen: Option<u64>,
    /// 当前连接代次内已通过真实服务快照校验匹配 `expected_endpoint_id` 且 `identity_adopted == true` 的代次；
    /// 一旦遇 `EndpointMismatch` 或断开即清零，绝不允许陈旧缓存快照跳过新鲜拉取重新放行敏感凭据。
    pub(super) identity_verified_gen: Option<u64>,
    pub(super) connection_failed: bool,
    pub(super) restart_pending: bool,
    /// 最近一次快照是否因 Endpoint 不匹配被明确拦截，供轮询返回真实失败。
    pub(super) endpoint_rejected: bool,
    pub(super) desired: DesiredConfigState,
    pub(super) retry: RetryState,
}

#[derive(Default)]
pub(super) struct RetryState {
    pub(super) key: Option<(u64, u64)>,
    pub(super) consecutive_failures: u32,
    pub(super) next_attempt_at: Option<Instant>,
}

impl ConnectionState {
    /// 根据构造器语义初始化状态；只有兼容测试快照可在无配置修订时直接假设 Ready。
    pub(super) fn new(
        transport_connected: bool,
        connection_failed: bool,
        initial_config: HostServiceConfigPatch,
        revisioned: bool,
        assume_ready: bool,
        initial_identity_verified: bool,
    ) -> Self {
        let desired = DesiredConfigState::new(initial_config, revisioned);
        let state = if assume_ready && desired.desired_config_revision == 0 {
            ConvergenceState::Ready
        } else if transport_connected {
            ConvergenceState::Connected
        } else {
            ConvergenceState::Disconnected
        };
        let synced_config_revision = if state == ConvergenceState::Ready {
            desired.desired_config_revision
        } else {
            0
        };
        let connection_gen = u64::from(transport_connected);
        let identity_verified_gen = (state == ConvergenceState::Ready || initial_identity_verified)
            .then_some(connection_gen);
        let snapshot_verified_gen = identity_verified_gen;
        Self {
            state,
            connection_gen,
            snapshot_verified_gen,
            identity_verified_gen,
            connection_failed,
            restart_pending: false,
            endpoint_rejected: false,
            desired: DesiredConfigState {
                synced_config_revision,
                ..desired
            },
            retry: RetryState::default(),
        }
    }

    /// 导出同一时刻的状态与修订号。
    pub(super) fn snapshot(&self) -> ConfigConvergenceSnapshot {
        ConfigConvergenceSnapshot {
            state: self.state,
            desired_config_revision: self.desired.desired_config_revision,
            synced_config_revision: self.desired.synced_config_revision,
            restart_pending: self.restart_pending,
            config_revisioned: self.desired.revisioned,
        }
    }

    /// 传输层重新连通时递增代次，并清空旧连接的已确认修订与身份验证代次，强制完整重新收敛。
    pub(super) fn mark_transport_connected(&mut self) {
        if self.state == ConvergenceState::Disconnected {
            self.state = ConvergenceState::Connected;
            self.connection_gen = self.connection_gen.saturating_add(1);
            self.snapshot_verified_gen = None;
            self.identity_verified_gen = None;
            self.desired.synced_config_revision = 0;
        }
        self.connection_failed = false;
    }

    /// 任意传输失败都退回 Disconnected，重置已验证身份代次，并保留 desired 配置供后台自动续传。
    pub(super) fn mark_disconnected(&mut self) {
        self.state = ConvergenceState::Disconnected;
        self.connection_failed = true;
        self.restart_pending = false;
        self.snapshot_verified_gen = None;
        self.identity_verified_gen = None;
        self.desired.synced_config_revision = 0;
    }

    /// 仅从 Connected 推进身份状态；稳态复核绝不把 ConfigSynchronized/Ready 倒退降级。
    pub(super) fn mark_identity_verified(&mut self) {
        if self.state == ConvergenceState::Connected
            && !self.restart_pending
            && !self.endpoint_rejected
        {
            self.state = ConvergenceState::IdentityVerified;
            self.connection_failed = false;
            self.snapshot_verified_gen = Some(self.connection_gen);
            self.identity_verified_gen = Some(self.connection_gen);
        }
    }

    /// Endpoint 校验失败时无条件递增连接代次、清除已验证身份代次并保留拒绝标志，
    /// 彻底阻断陈旧缓存快照与在途旧轮询响应在后续操作中清除拒绝标志或重新放行凭据。
    pub(super) fn mark_endpoint_rejected(&mut self) {
        self.connection_gen = self.connection_gen.saturating_add(1);
        self.state = ConvergenceState::Connected;
        self.connection_failed = true;
        self.restart_pending = false;
        self.endpoint_rejected = true;
        self.snapshot_verified_gen = None;
        self.identity_verified_gen = None;
        self.desired.synced_config_revision = 0;
    }

    /// 当前连接是否被拒绝或尚未在当前连接代次内收到过匹配 Endpoint 的新鲜快照。
    pub(super) fn needs_fresh_identity_snapshot(&self) -> bool {
        self.endpoint_rejected || self.snapshot_verified_gen != Some(self.connection_gen)
    }

    /// 身份移交重启期间明确保留未就绪标记，旧连接代次不能借此提前在线。
    pub(super) fn mark_restarting(&mut self) {
        self.state = ConvergenceState::Connected;
        self.restart_pending = true;
        self.snapshot_verified_gen = None;
        self.identity_verified_gen = None;
        self.connection_failed = false;
        self.desired.synced_config_revision = 0;
    }

    /// 记录一次失败并计算有界指数退避，防止持久错误每秒猛击控制管道。
    pub(super) fn record_failure(&mut self, generation: u64, revision: u64) {
        let key = (generation, revision);
        if self.retry.key != Some(key) {
            self.retry = RetryState {
                key: Some(key),
                ..RetryState::default()
            };
        }
        self.retry.consecutive_failures = self.retry.consecutive_failures.saturating_add(1);
        let exponent = self.retry.consecutive_failures.saturating_sub(1).min(4);
        let seconds = 2u64.saturating_mul(1u64 << exponent).min(30);
        self.retry.next_attempt_at = Some(Instant::now() + Duration::from_secs(seconds));
    }

    /// 判断后台轮询是否已过退避窗口；revision 或连接代次变化会自动重置旧失败状态。
    pub(super) fn retry_allowed(&mut self, generation: u64, revision: u64) -> bool {
        let key = (generation, revision);
        if self.retry.key != Some(key) {
            self.retry = RetryState {
                key: Some(key),
                ..RetryState::default()
            };
            return true;
        }
        self.retry
            .next_attempt_at
            .is_none_or(|next| Instant::now() >= next)
    }

    /// 成功后清除对应 revision 的退避状态。
    pub(super) fn record_success(&mut self, generation: u64, revision: u64) {
        if self.retry.key == Some((generation, revision)) {
            self.retry = RetryState {
                key: Some((generation, revision)),
                ..RetryState::default()
            };
        }
    }

    /// 在当前连接锁内合并增量期望配置，必要时将已就绪态退回 `IdentityVerified` 并重置退避，
    /// 供普通更新与强确认快照捕获共用同一临界区语义。
    pub(super) fn apply_desired_patch(&mut self, patch: HostServiceConfigPatch) -> u64 {
        let revision = self.desired.merge_patch(patch);
        if matches!(
            self.state,
            ConvergenceState::Ready | ConvergenceState::ConfigSynchronized
        ) {
            self.state = ConvergenceState::IdentityVerified;
        }
        self.retry = RetryState::default();
        revision
    }
}

/// 将仅含空白字符的 `Set` 密钥补丁归一化为显式 `Clear`，避免空字符串被误判为已配置无人值守密码。
pub(super) fn normalize_secret_patch(patch: PatchValue<String>) -> PatchValue<String> {
    match patch {
        PatchValue::Set(s) if s.trim().is_empty() => PatchValue::Clear,
        other => other,
    }
}

/// 把调用方增量合并到完整配置；`Unchanged` 不覆盖已有值，`Clear` 必须保留为明确清除。
fn merge_config_patch(base: &mut HostServiceConfigPatch, patch: HostServiceConfigPatch) {
    let HostServiceConfigPatch {
        device_name,
        relay_policy,
        access_policy,
        enable_lan_discovery,
        assist_auth_mode,
        allow_file_transfer,
        allow_same_account,
        unattended_secret_b64,
        account_session_json,
        preferred_virtual_display,
        preferred_virtual_audio,
        hardware_codec_enabled,
        keep_virtual_displays_on_disconnect,
        config_revision: _,
    } = patch;
    if device_name.is_some() {
        base.device_name = device_name;
    }
    if relay_policy.is_some() {
        base.relay_policy = relay_policy;
    }
    if access_policy.is_some() {
        base.access_policy = access_policy;
    }
    if enable_lan_discovery.is_some() {
        base.enable_lan_discovery = enable_lan_discovery;
    }
    if assist_auth_mode.is_some() {
        base.assist_auth_mode = assist_auth_mode;
    }
    if allow_file_transfer.is_some() {
        base.allow_file_transfer = allow_file_transfer;
    }
    if allow_same_account.is_some() {
        base.allow_same_account = allow_same_account;
    }
    merge_patch_value(
        &mut base.unattended_secret_b64,
        normalize_secret_patch(unattended_secret_b64),
    );
    merge_patch_value(&mut base.account_session_json, account_session_json);
    merge_patch_value(
        &mut base.preferred_virtual_display,
        preferred_virtual_display,
    );
    merge_patch_value(&mut base.preferred_virtual_audio, preferred_virtual_audio);
    if hardware_codec_enabled.is_some() {
        base.hardware_codec_enabled = hardware_codec_enabled;
    }
    if keep_virtual_displays_on_disconnect.is_some() {
        base.keep_virtual_displays_on_disconnect = keep_virtual_displays_on_disconnect;
    }
}

/// 合并单个三态字段，集中保护 Clear 不被 Option 风格的判空误删。
fn merge_patch_value<T>(base: &mut PatchValue<T>, patch: PatchValue<T>) {
    if !patch.is_unchanged() {
        *base = patch;
    }
}

/// 检查快照已暴露的配置字段；`skip_write_check` 为 `true` 时用于判断旧服务能否免写跳过，
/// 若期望补丁包含快照中不可观测的字段（如密码、云端会话、中继策略等）则绝不允许免写跳过。
pub(super) fn observable_config_matches(
    snapshot: &HostServiceSnapshot,
    desired: &HostServiceConfigPatch,
    skip_write_check: bool,
) -> bool {
    if skip_write_check
        && (desired.relay_policy.is_some()
            || desired.enable_lan_discovery.is_some()
            || desired.assist_auth_mode.is_some()
            || desired.allow_same_account.is_some()
            || !desired.unattended_secret_b64.is_unchanged()
            || !desired.account_session_json.is_unchanged()
            || !desired.preferred_virtual_display.is_unchanged()
            || !desired.preferred_virtual_audio.is_unchanged()
            || desired.keep_virtual_displays_on_disconnect.is_some())
    {
        return false;
    }
    if let Some(name) = desired.device_name.as_deref()
        && snapshot.host_name != name
    {
        return false;
    }
    if let Some(policy) = desired.access_policy.as_ref()
        && snapshot.allow_incoming != policy.allow_incoming
    {
        return false;
    }
    if let Some(allow) = desired.allow_file_transfer
        && snapshot.allow_file_transfer != allow
    {
        return false;
    }
    if let Some(enabled) = desired.hardware_codec_enabled {
        match snapshot.hardware_codec.as_ref() {
            Some(hardware) if hardware.user_enabled == enabled => {}
            Some(_) => return false,
            None if skip_write_check => return false,
            None => {}
        }
    }
    if let (Some(actual_mode), Some(want_mode)) =
        (snapshot.assist_auth_mode, desired.assist_auth_mode)
        && actual_mode != want_mode
    {
        return false;
    }
    if let (Some(actual_same), Some(want_same)) =
        (snapshot.allow_same_account, desired.allow_same_account)
        && actual_same != want_same
    {
        return false;
    }
    if let Some(actual_cfg) = snapshot.unattended_password_configured {
        match &desired.unattended_secret_b64 {
            PatchValue::Set(s) if !s.trim().is_empty() => {
                if !actual_cfg {
                    return false;
                }
            }
            PatchValue::Set(_) | PatchValue::Clear => {
                if actual_cfg {
                    return false;
                }
            }
            PatchValue::Unchanged => {}
        }
    }
    true
}
