//! 隐私屏统一生命周期控制器与可验证资源账本。
//!
//! 设计原因：Windows GUI（4s）、宿主执行层（6s）与主控端 Ack（8s）三层超时各自为政，
//! 超时或断线后迟到完成的开启命令仍可能把物理屏关黑，而会话层布尔标记又未置位导致跳过恢复。
//! 本模块将状态机与资源账本收敛为无 I/O 的纯状态机，并严格区分「正常持有资源」与「撤销后
//! 尚未确认恢复的异常责任」：正常 `Active` 状态必须 `recovery_pending() == false`。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_domain::PrivacyScreenMode;

/// 隐私安全状态变化主动推送回调：本地紧急退出或恢复完成时通知活跃控制端权威状态。
pub type PrivacyStatePushCallback = Arc<dyn Fn() + Send + Sync>;

static PRIVACY_STATE_PUSH_CALLBACKS: OnceLock<Mutex<Vec<(u64, PrivacyStatePushCallback)>>> =
    OnceLock::new();
static NEXT_PUSH_CALLBACK_ID: AtomicU64 = AtomicU64::new(1);

/// 注册安全状态主动推送回调，返回唯一句柄供会话结束/换绑时注销。
pub fn register_privacy_state_push_callback(callback: PrivacyStatePushCallback) -> u64 {
    let id = NEXT_PUSH_CALLBACK_ID.fetch_add(1, Ordering::AcqRel);
    PRIVACY_STATE_PUSH_CALLBACKS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((id, callback));
    id
}

/// 注销已结束会话的安全状态推送回调，避免向已断线对端堆积推送。
pub fn unregister_privacy_state_push_callback(id: u64) {
    if let Some(slot) = PRIVACY_STATE_PUSH_CALLBACKS.get() {
        slot.lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(cb_id, _)| *cb_id != id);
    }
}

/// 安全状态推送回调 RAII 注册句柄：宿主任务退出或 abort 时自动注销，避免向已断线对端推送。
#[derive(Debug)]
pub struct PrivacyStatePushRegistration {
    id: u64,
}

impl PrivacyStatePushRegistration {
    /// 注册回调并返回在 Drop 时自动注销的生命周期守卫。
    pub fn new(callback: PrivacyStatePushCallback) -> Self {
        Self {
            id: register_privacy_state_push_callback(callback),
        }
    }
}

impl Drop for PrivacyStatePushRegistration {
    fn drop(&mut self) {
        unregister_privacy_state_push_callback(self.id);
    }
}

/// 通知当前全部活跃控制端回调主动推送最新权威安全状态；先拷贝再回调避免持锁重入。
pub fn notify_privacy_state_push_callbacks() {
    let callbacks: Vec<_> = PRIVACY_STATE_PUSH_CALLBACKS
        .get()
        .map(|slot| {
            slot.lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect()
        })
        .unwrap_or_default();
    for callback in callbacks {
        callback();
    }
}

/// 统一的隐私屏生命周期命令超时（GUI 命令与宿主命令共享同一上限）。
pub const PRIVACY_TRANSITION_TIMEOUT: Duration = Duration::from_secs(4);

/// 隐私屏显式生命周期阶段。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivacyLifecyclePhase {
    #[default]
    Off,
    Enabling,
    Active,
    Disabling,
    RecoveryPending,
}

/// 可验证的隐私屏运行资源类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PrivacyResource {
    /// 防窥保护幕 GUI 线程与窗口集合（含待回收句柄）。
    CurtainWindows,
    /// 真熄屏虚拟屏接管与原始物理拓扑恢复责任。
    PhysicalDisplayTakeover,
    /// 防窥占用的虚拟屏槽位。
    VirtualDisplaySlot,
    /// 系统物理光标隐藏会话。
    CursorHidden,
    /// 物理键鼠锁定引用。
    InputLockReference,
    /// CCD 熄屏看门狗保护位。
    CcdWatchdog,
    /// 系统光标隐藏看门狗保护位。
    CursorWatchdog,
}

/// 资源账本：`active` 为当前正常持有并将在退出时释放的资源；`recovery` 为已撤销但尚未确认恢复的资源。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrivacyResourceLedger {
    active: BTreeSet<PrivacyResource>,
    recovery: BTreeSet<PrivacyResource>,
}

impl PrivacyResourceLedger {
    /// 构造空账本常量。
    pub const fn empty() -> Self {
        Self {
            active: BTreeSet::new(),
            recovery: BTreeSet::new(),
        }
    }

    /// 登记正常持有资源；重复登记幂等，并清除同类的历史恢复责任。
    pub fn activate(&mut self, resource: PrivacyResource) {
        self.recovery.remove(&resource);
        self.active.insert(resource);
    }

    /// 在撤销/破坏性恢复动作前把资源从正常持有转入待确认恢复集合。
    pub fn begin_recovery(&mut self, resource: PrivacyResource) {
        self.active.remove(&resource);
        self.recovery.insert(resource);
    }

    /// 将全部正常持有资源转为待确认恢复（Off/超时/失败路径使用）。
    pub fn begin_all_recovery(&mut self) {
        self.recovery.append(&mut self.active);
    }

    /// 仅在资源经确认已恢复/确认从未创建后解除恢复与持有记录。
    pub fn confirm_recovered(&mut self, resource: PrivacyResource) {
        self.active.remove(&resource);
        self.recovery.remove(&resource);
    }

    /// 判断某资源当前是否正常持有。
    pub fn has_active_resource(&self, resource: PrivacyResource) -> bool {
        self.active.contains(&resource)
    }

    /// 当前是否仍正常持有任意资源。
    pub fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// 是否仍有已撤销但未确认恢复的资源责任。
    pub fn has_recovery(&self) -> bool {
        !self.recovery.is_empty()
    }

    /// 进程/会话退出时是否需要清理（正常持有或恢复责任任一存在）。
    pub fn needs_cleanup_on_exit(&self) -> bool {
        self.has_active() || self.has_recovery()
    }

    /// 返回正常持有的资源列表。
    pub fn active_resources(&self) -> Vec<PrivacyResource> {
        self.active.iter().copied().collect()
    }

    /// 返回待确认恢复的资源列表。
    pub fn pending_recovery_resources(&self) -> Vec<PrivacyResource> {
        self.recovery.iter().copied().collect()
    }

    /// 清空全部记录（仅应在显式核对所有资源均不存在后调用）。
    pub fn clear_confirmed(&mut self) {
        self.active.clear();
        self.recovery.clear();
    }
}

/// 一次生命周期命令代次令牌；迟到完成必须携带原令牌以便识别过期。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivacyTransitionToken {
    pub generation: u64,
    pub requested: PrivacyScreenMode,
}

/// 命令完成后的控制决策：调用方据此决定直接落地还是立即执行 `Off` 补偿。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrivacyCompletionDecision {
    /// 正常进入目标状态。
    Applied {
        phase: PrivacyLifecyclePhase,
        effective: PrivacyScreenMode,
    },
    /// 令牌已过期或目标已被切为 `Off`，必须立即执行补偿恢复。
    CompensateOff { generation: u64, reason: String },
    /// 本次操作失败，目标已切换为 `Off`；若仍有资源责任则保持 `RecoveryPending`。
    Failed {
        phase: PrivacyLifecyclePhase,
        error: String,
    },
}

/// 统一隐私屏生命周期控制器纯状态机。
#[derive(Clone, Debug)]
pub struct PrivacyLifecycleController {
    phase: PrivacyLifecyclePhase,
    generation: u64,
    target: PrivacyScreenMode,
    effective: PrivacyScreenMode,
    ledger: PrivacyResourceLedger,
    last_error: Option<String>,
    last_activity: Option<Instant>,
}

impl Default for PrivacyLifecycleController {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyLifecycleController {
    /// 构造处于 `Off` 状态、空账本的控制器。
    pub const fn new() -> Self {
        Self {
            phase: PrivacyLifecyclePhase::Off,
            generation: 0,
            target: PrivacyScreenMode::Off,
            effective: PrivacyScreenMode::Off,
            ledger: PrivacyResourceLedger::empty(),
            last_error: None,
            last_activity: None,
        }
    }

    /// 当前生命周期阶段。
    pub const fn phase(&self) -> PrivacyLifecyclePhase {
        self.phase
    }

    /// 当前命令代次。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 当前目标模式（超时/撤权/断线后会立即切为 `Off`）。
    pub const fn target(&self) -> PrivacyScreenMode {
        self.target
    }

    /// 当前系统实际生效模式。
    pub const fn effective_mode(&self) -> PrivacyScreenMode {
        self.effective
    }

    /// 最近一次异常原因。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 最近一次状态活动时间（用于确定性测试与恢复巡检）。
    pub const fn last_activity(&self) -> Option<Instant> {
        self.last_activity
    }

    /// 读取资源账本。
    pub const fn ledger(&self) -> &PrivacyResourceLedger {
        &self.ledger
    }

    /// 当前是否正常持有任意需要最终释放的资源（正常 Active 时为 true）。
    pub fn has_active_resources(&self) -> bool {
        self.ledger.has_active()
    }

    /// 仅当处于恢复失败/撤销未确认，或账本仍有待确认恢复资源时为 true；正常 Active 必须为 false。
    pub fn recovery_pending(&self) -> bool {
        self.phase == PrivacyLifecyclePhase::RecoveryPending || self.ledger.has_recovery()
    }

    /// 宿主/会话退出时是否需要清理（正常持有或恢复异常任一存在）。
    pub fn needs_cleanup_on_exit(&self) -> bool {
        self.phase != PrivacyLifecyclePhase::Off
            || self.target != PrivacyScreenMode::Off
            || self.ledger.needs_cleanup_on_exit()
    }

    /// 开始一次目标切换，分配新代次并返回令牌；不会提前修改 `effective`。
    pub fn begin(&mut self, requested: PrivacyScreenMode, now: Instant) -> PrivacyTransitionToken {
        self.generation = self.generation.saturating_add(1);
        self.target = requested;
        self.last_error = None;
        self.last_activity = Some(now);
        self.phase = if requested == PrivacyScreenMode::Off {
            PrivacyLifecyclePhase::Disabling
        } else {
            PrivacyLifecyclePhase::Enabling
        };
        PrivacyTransitionToken {
            generation: self.generation,
            requested,
        }
    }

    /// 在首次产生系统副作用前登记正常持有资源。
    pub fn activate_resource(&mut self, resource: PrivacyResource) {
        self.ledger.activate(resource);
    }

    /// 在撤销或恢复动作产生副作用前把资源转入待确认恢复。
    pub fn begin_resource_recovery(&mut self, resource: PrivacyResource) {
        self.ledger.begin_recovery(resource);
    }

    /// 将全部正常持有资源转入待确认恢复。
    pub fn begin_all_recovery(&mut self) {
        self.ledger.begin_all_recovery();
    }

    /// 仅在某资源经确认已完全恢复/确认不存在后解除对应账本记录。
    pub fn confirm_resource_recovered(&mut self, resource: PrivacyResource) {
        self.ledger.confirm_recovered(resource);
    }

    /// 返回某资源当前是否正常持有。
    pub fn has_active_resource(&self, resource: PrivacyResource) -> bool {
        self.ledger.has_active_resource(resource)
    }

    /// 在尚未产生任何 OS 副作用前撤销本次未提交事务：恢复先前的稳定态，
    /// 绝不写入 RecoveryPending 或触发补偿撤幕，避免过期票据污染新 owner 生命周期。
    pub fn abort_uncommitted(&mut self, token: PrivacyTransitionToken) {
        if token.generation != self.generation
            || !matches!(
                self.phase,
                PrivacyLifecyclePhase::Enabling | PrivacyLifecyclePhase::Disabling
            )
        {
            return;
        }
        self.last_error = None;
        if self.ledger.has_recovery() {
            self.target = PrivacyScreenMode::Off;
            self.phase = PrivacyLifecyclePhase::RecoveryPending;
        } else {
            self.target = self.effective;
            self.phase = if self.effective == PrivacyScreenMode::Off {
                PrivacyLifecyclePhase::Off
            } else {
                PrivacyLifecyclePhase::Active
            };
        }
    }

    /// 提交一次命令执行结果：过期令牌/目标已变必须补偿 Off，失败转恢复责任。
    pub fn complete(
        &mut self,
        token: PrivacyTransitionToken,
        result: Result<PrivacyScreenMode, String>,
        now: Instant,
    ) -> PrivacyCompletionDecision {
        self.last_activity = Some(now);
        let stale_generation = token.generation != self.generation;
        let target_revoked =
            token.requested != PrivacyScreenMode::Off && self.target == PrivacyScreenMode::Off;
        if stale_generation || target_revoked {
            self.target = PrivacyScreenMode::Off;
            self.generation = self.generation.saturating_add(1);
            self.ledger.begin_all_recovery();
            self.phase = PrivacyLifecyclePhase::RecoveryPending;
            let reason = if stale_generation {
                "隐私屏命令代次已过期，立即补偿关闭"
            } else {
                "隐私屏目标已切换为 Off，立即补偿关闭"
            };
            self.last_error = Some(reason.to_owned());
            return PrivacyCompletionDecision::CompensateOff {
                generation: self.generation,
                reason: reason.to_owned(),
            };
        }
        match result {
            Ok(actual) => {
                if token.requested == PrivacyScreenMode::Off {
                    if actual == PrivacyScreenMode::Off && !self.ledger.needs_cleanup_on_exit() {
                        self.phase = PrivacyLifecyclePhase::Off;
                        self.effective = PrivacyScreenMode::Off;
                        self.target = PrivacyScreenMode::Off;
                        self.last_error = None;
                    } else {
                        self.target = PrivacyScreenMode::Off;
                        self.ledger.begin_all_recovery();
                        self.phase = PrivacyLifecyclePhase::RecoveryPending;
                        if actual == PrivacyScreenMode::Off {
                            self.effective = PrivacyScreenMode::Off;
                        }
                    }
                    PrivacyCompletionDecision::Applied {
                        phase: self.phase,
                        effective: self.effective,
                    }
                } else if actual == PrivacyScreenMode::Off {
                    self.target = PrivacyScreenMode::Off;
                    self.ledger.begin_all_recovery();
                    self.effective = PrivacyScreenMode::Off;
                    self.phase = PrivacyLifecyclePhase::RecoveryPending;
                    PrivacyCompletionDecision::Applied {
                        phase: self.phase,
                        effective: self.effective,
                    }
                } else {
                    self.effective = actual;
                    self.phase = PrivacyLifecyclePhase::Active;
                    self.last_error = None;
                    PrivacyCompletionDecision::Applied {
                        phase: self.phase,
                        effective: self.effective,
                    }
                }
            }
            Err(error) => {
                self.target = PrivacyScreenMode::Off;
                self.last_error = Some(error.clone());
                self.ledger.begin_all_recovery();
                self.phase = PrivacyLifecyclePhase::RecoveryPending;
                PrivacyCompletionDecision::Failed {
                    phase: self.phase,
                    error,
                }
            }
        }
    }

    /// 超时/撤权/断线统一入口：目标立即切换为 `Off` 并把持有资源转入恢复责任。
    pub fn force_target_off(&mut self, reason: &str, now: Instant) -> PrivacyTransitionToken {
        self.generation = self.generation.saturating_add(1);
        self.target = PrivacyScreenMode::Off;
        self.last_error = Some(reason.to_owned());
        self.last_activity = Some(now);
        self.ledger.begin_all_recovery();
        self.phase = PrivacyLifecyclePhase::RecoveryPending;
        PrivacyTransitionToken {
            generation: self.generation,
            requested: PrivacyScreenMode::Off,
        }
    }

    /// 物理紧急退出一致化：目标切为 `Off`；清理成功且账本无活跃/恢复资源才回到 Off。
    pub fn note_emergency_exit(
        &mut self,
        cleanup_result: Result<(), String>,
        now: Instant,
    ) -> PrivacyLifecyclePhase {
        self.generation = self.generation.saturating_add(1);
        self.target = PrivacyScreenMode::Off;
        self.last_activity = Some(now);
        match cleanup_result {
            Ok(()) if !self.ledger.needs_cleanup_on_exit() => {
                self.phase = PrivacyLifecyclePhase::Off;
                self.effective = PrivacyScreenMode::Off;
                self.last_error = None;
            }
            Ok(()) => {
                self.phase = PrivacyLifecyclePhase::RecoveryPending;
                self.last_error = Some("部分隐私屏资源尚未确认恢复".to_owned());
            }
            Err(error) => {
                self.phase = PrivacyLifecyclePhase::RecoveryPending;
                self.last_error = Some(error);
            }
        }
        self.phase
    }

    /// 恢复巡检结果：只有目标 Off、恢复成功且账本已无待释放资源时才允许进入 Off。
    pub fn note_recovery_attempt(
        &mut self,
        result: Result<(), String>,
        now: Instant,
    ) -> PrivacyLifecyclePhase {
        self.last_activity = Some(now);
        if self.target == PrivacyScreenMode::Off
            && result.is_ok()
            && !self.ledger.needs_cleanup_on_exit()
        {
            self.phase = PrivacyLifecyclePhase::Off;
            self.effective = PrivacyScreenMode::Off;
            self.last_error = None;
        } else {
            self.phase = PrivacyLifecyclePhase::RecoveryPending;
            if let Err(error) = result {
                self.last_error = Some(error);
            }
        }
        self.phase
    }

    /// 当前是否允许执行指定目标的新副作用（仅代次匹配且目标一致时允许）。
    pub fn can_apply(&self, token: PrivacyTransitionToken) -> bool {
        token.generation == self.generation && self.target == token.requested
    }

    /// 屏幕拓扑原子提交成功后同步实际生效模式（仅目标仍非 Off 时允许）。
    pub fn note_layout_committed(&mut self, actual: PrivacyScreenMode, now: Instant) {
        if self.target == PrivacyScreenMode::Off || actual == PrivacyScreenMode::Off {
            return;
        }
        self.last_activity = Some(now);
        self.effective = actual;
        self.phase = PrivacyLifecyclePhase::Active;
        self.last_error = None;
        // 新窗口组已提交，旧窗口组保留期间转入恢复责任的幕布资源重新确认正常持有。
        self.ledger.activate(PrivacyResource::CurtainWindows);
    }

    /// 记录屏幕拓扑换代失败：保留旧幕布但如实进入 RecoveryPending，避免无声撤防伪报正常。
    pub fn note_layout_failure(&mut self, reason: impl Into<String>, now: Instant) {
        self.last_activity = Some(now);
        self.last_error = Some(reason.into());
        self.ledger.begin_recovery(PrivacyResource::CurtainWindows);
        self.phase = PrivacyLifecyclePhase::RecoveryPending;
    }

    /// 判断当前是否允许布局换代提交（仅目标仍非 Off；局部布局失败保留旧窗口组并允许后续代次重试）。
    pub fn layout_commit_allowed(&self) -> bool {
        self.target != PrivacyScreenMode::Off
    }
}
