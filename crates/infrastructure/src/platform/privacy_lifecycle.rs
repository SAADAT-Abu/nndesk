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
                "The privacy screen command generation has expired; closing immediately as compensation"
            } else {
                "The privacy screen target switched to Off; closing immediately as compensation"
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
                self.last_error = Some(
                    "Some privacy screen resources have not been confirmed as restored".to_owned(),
                );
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

    /// 记录物理熄屏/Gamma LUT 被系统或热插拔强制降级为黑幕：
    /// 仅更新实际生效模式并解除已回退的接管/看门狗资源；若当前另有未确认恢复责任（如热插拔 SCK 失败），
    /// 必须完整保留 `RecoveryPending` 与 `CurtainWindows` 待恢复状态，绝不覆盖清除。
    pub fn note_mode_downgraded(&mut self, actual: PrivacyScreenMode, now: Instant) {
        if self.target == PrivacyScreenMode::Off || actual == PrivacyScreenMode::Off {
            return;
        }
        self.last_activity = Some(now);
        self.effective = actual;
        if actual != PrivacyScreenMode::MonitorPowerOff {
            self.ledger
                .confirm_recovered(PrivacyResource::PhysicalDisplayTakeover);
            self.ledger.confirm_recovered(PrivacyResource::CcdWatchdog);
        }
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

/// 物理显示器与防窥遮罩窗口的逻辑覆盖矩形描述（用于跨平台纯状态机判定拓扑变化覆盖关系）。
///
/// 设计原因：仅靠窗口数量比较（`windows.count < screens.count`）无法识别「拔掉旧屏同时接入新屏」
/// 或「单屏分辨率扩大」等覆盖缺口；按 `display_id` 与矩形包含关系联合判定可避免漏遮。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct DisplayCoverageBounds {
    pub display_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DisplayCoverageBounds {
    /// 构造仅以 `CGDirectDisplayID` 标识的覆盖描述符（宽高为 0 表示按屏幕 ID 集合等价覆盖）。
    pub const fn by_display_id(display_id: u32) -> Self {
        Self {
            display_id,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    /// 构造包含逻辑坐标与尺寸的完整显示器覆盖描述符。
    pub const fn new(display_id: u32, x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            display_id,
            x,
            y,
            width,
            height,
        }
    }

    /// 判断当前窗口覆盖边界是否完整覆盖目标物理屏幕边界。
    ///
    /// 约束：当 `display_id` 均非 0 时要求 ID 匹配；若未提供显式尺寸（`width == 0 && height == 0`）
    /// 则退化为纯 ID 集合覆盖判定，否则严格校逻辑矩形包含关系（防溢出使用 `i64` 计算边界）。
    pub fn covers(&self, target: &Self) -> bool {
        let id_matches =
            self.display_id == 0 || target.display_id == 0 || self.display_id == target.display_id;
        if !id_matches {
            return false;
        }
        if (self.width == 0 && self.height == 0) || (target.width == 0 && target.height == 0) {
            return true;
        }
        let self_left = i64::from(self.x);
        let self_top = i64::from(self.y);
        let self_right = self_left + i64::from(self.width);
        let self_bottom = self_top + i64::from(self.height);
        let target_left = i64::from(target.x);
        let target_top = i64::from(target.y);
        let target_right = target_left + i64::from(target.width);
        let target_bottom = target_top + i64::from(target.height);
        self_left <= target_left
            && self_top <= target_top
            && self_right >= target_right
            && self_bottom >= target_bottom
    }
}

/// 屏幕拓扑变化后 SCK 排除窗口同步失败时的布局处置决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutSyncFailureAction {
    /// 旧窗口集合已能完整覆盖当前全部物理显示器（如拔出副屏或同屏无扩张重排）：允许回滚至旧窗口集合。
    RollbackToPreviousWindows,
    /// 旧窗口集合无法覆盖当前全部物理显示器（如热插拔新增扩展屏或屏幕扩张）：
    /// 严禁缩回旧窗口集合让新增屏幕裸露，必须保留全屏新遮罩并显影，同时标记需重试同步 SCK 排除。
    PreserveFullCoverageAndResync,
}

/// 判定给定幕布集合是否完整覆盖当前所有物理显示器。
///
/// 约束：空屏幕列表返回 `false`，避免在显示器短暂重配置空窗期误判为覆盖满足而撤销保护幕。
pub fn current_screens_covered_by(
    current_screens: &[DisplayCoverageBounds],
    covered_windows: &[DisplayCoverageBounds],
) -> bool {
    if current_screens.is_empty() || covered_windows.is_empty() {
        return false;
    }
    current_screens
        .iter()
        .all(|screen| covered_windows.iter().any(|window| window.covers(screen)))
}

/// 屏幕拓扑热插拔导致 SCK 排除同步失败时，决策是否允许回滚到旧幕布集合。
///
/// 设计取舍：安全防泄密优先于旧窗口复用。只要旧幕布无法完整覆盖当前物理屏幕集合，
/// 就禁止回滚缩回旧集合，改由调用方保留全屏新幕布、显影黑屏遮罩并异步有界重试排除同步。
pub fn decide_layout_sync_failure_action(
    old_covered: &[DisplayCoverageBounds],
    current_screens: &[DisplayCoverageBounds],
) -> LayoutSyncFailureAction {
    if current_screens_covered_by(current_screens, old_covered) {
        LayoutSyncFailureAction::RollbackToPreviousWindows
    } else {
        LayoutSyncFailureAction::PreserveFullCoverageAndResync
    }
}

/// macOS 屏幕拓扑排除同步有界重试的默认最大重试次数。
pub const MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS: u32 = 6;

/// 屏幕拓扑 SCK 排除同步失败后的纯状态机有界重试调度模型。
///
/// 设计意图：将重试次数上限、代次作废判定与指数退避间隔收敛为无 I/O 状态机，
/// 既供 `MacPowerControl` 后台恢复线程驱动，也可在任意平台通过单元测试确定性校验边界。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacLayoutResyncStateMachine {
    pending: bool,
    target_epoch: u64,
    window_ids: Vec<u32>,
    attempts: u32,
    max_attempts: u32,
    base_backoff: Duration,
    max_backoff: Duration,
    last_error: Option<String>,
}

impl Default for MacLayoutResyncStateMachine {
    fn default() -> Self {
        Self::new(
            MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
            Duration::from_millis(50),
            Duration::from_secs(1),
        )
    }
}

impl MacLayoutResyncStateMachine {
    /// 构造有界重试状态机；`max_attempts` 至少为 1，防止错误配置导致完全不重试。
    pub fn new(max_attempts: u32, base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            pending: false,
            target_epoch: 0,
            window_ids: Vec::new(),
            attempts: 0,
            max_attempts: max_attempts.max(1),
            base_backoff,
            max_backoff: max_backoff.max(base_backoff),
            last_error: None,
        }
    }

    /// 登记一次新的布局排除重同步任务；新代次会重置已消耗的重试预算。
    pub fn schedule(&mut self, epoch: u64, window_ids: Vec<u32>, reason: Option<String>) {
        if epoch == 0 {
            return;
        }
        self.pending = true;
        self.target_epoch = epoch;
        self.window_ids = window_ids;
        self.attempts = 0;
        self.last_error = reason;
    }

    /// 判断当前是否仍有待执行的有界重试任务。
    pub const fn is_pending(&self) -> bool {
        self.pending && self.attempts < self.max_attempts
    }

    /// 返回当前待重同步的布局代次。
    pub const fn target_epoch(&self) -> u64 {
        self.target_epoch
    }

    /// 返回已执行的重试次数。
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }

    /// 返回配置的最大重试次数。
    pub const fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// 返回最近一次失败原因。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 返回当前需要重同步的窗口 ID 列表。
    pub fn window_ids(&self) -> &[u32] {
        &self.window_ids
    }

    /// 计算下一次重试前的退避等待时长（按指数退避并封顶至 `max_backoff`）。
    pub fn next_backoff(&self) -> Duration {
        let shift = self.attempts.min(16);
        let factor = 1u32 << shift;
        self.base_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }

    /// 记录指定代次重同步成功并清空待重试状态；过期代次调用静默忽略。
    pub fn mark_succeeded(&mut self, epoch: u64) -> bool {
        if !self.pending || epoch != self.target_epoch {
            return false;
        }
        self.pending = false;
        self.attempts = 0;
        self.window_ids.clear();
        self.last_error = None;
        true
    }

    /// 记录指定代次一次重试失败；返回 `true` 表示仍有剩余预算可继续重试，`false` 表示已耗尽预算或代次过期。
    pub fn mark_failed(&mut self, epoch: u64, error: impl Into<String>) -> bool {
        if !self.pending || epoch != self.target_epoch {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.last_error = Some(error.into());
        if self.attempts >= self.max_attempts {
            self.pending = false;
            return false;
        }
        true
    }

    /// 因切换至 `Off`、紧急退出或新事务接管而取消当前待重试任务。
    pub fn cancel(&mut self) {
        self.pending = false;
        self.target_epoch = 0;
        self.attempts = 0;
        self.window_ids.clear();
        self.last_error = None;
    }
}

/// 重建防窥幕布槽位时的初始可见性策略。
///
/// 设计原因：首次开启防窥必须以 `alphaValue = 0.0` 延迟显影，等待 SCK 完成窗口排除后再显影，
/// 避免采集端录到黑幕造成黑屏自锁；而在防窥已显影状态下发生热插拔/拓扑换代时，只有已被
/// 上一代已显影幕布完整覆盖的屏幕可以 `0.0` 延迟切换（无缝覆盖在旧幕布之上），任何未被
/// 旧幕布覆盖的新增或扩容屏幕必须立即 `alphaValue = 1.0` 遮挡并置前，防止同步窗口期内泄密。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CurtainSlotInitialVisibility {
    /// 以 `alphaValue = 0.0` 创建并等待 SCK 排除同步提交后再显影。
    DeferredHidden,
    /// 立即以 `alphaValue = 1.0` 显影并置前遮挡，防止新屏或扩容区域裸露。
    ImmediateOpaque,
}

impl CurtainSlotInitialVisibility {
    /// 返回对应策略的窗口初始透明度（`0.0` 或 `1.0`）。
    pub const fn alpha_value(self) -> f64 {
        match self {
            Self::DeferredHidden => 0.0,
            Self::ImmediateOpaque => 1.0,
        }
    }
}

/// 判定单个重建防窥槽位的初始透明度/可见性策略。
///
/// 约束：
/// - `curtain_already_revealed == false` 表示处于首次开启两阶段准备期，必须全部延迟显影；
/// - `curtain_already_revealed == true` 时，仅当 `previously_covered` 中存在能完整覆盖
///   `screen` 的已显影旧槽位才延迟显影（使用 `DisplayCoverageBounds::by_display_id` 时按
///   display ID 集合匹配，使用完整矩形时联合核验 ID 与包含关系），其余新增或扩容屏幕一律立即置为不透明。
pub fn decide_curtain_slot_initial_visibility(
    curtain_already_revealed: bool,
    previously_covered: &[DisplayCoverageBounds],
    screen: &DisplayCoverageBounds,
) -> CurtainSlotInitialVisibility {
    if !curtain_already_revealed {
        return CurtainSlotInitialVisibility::DeferredHidden;
    }
    if previously_covered.iter().any(|prev| prev.covers(screen)) {
        CurtainSlotInitialVisibility::DeferredHidden
    } else {
        CurtainSlotInitialVisibility::ImmediateOpaque
    }
}

/// 批量规划当前所有物理屏幕的重建防窥槽位初始可见性策略。
pub fn plan_curtain_slot_initial_visibilities(
    curtain_already_revealed: bool,
    previously_covered: &[DisplayCoverageBounds],
    current_screens: &[DisplayCoverageBounds],
) -> Vec<(DisplayCoverageBounds, CurtainSlotInitialVisibility)> {
    current_screens
        .iter()
        .copied()
        .map(|screen| {
            let policy = decide_curtain_slot_initial_visibility(
                curtain_already_revealed,
                previously_covered,
                &screen,
            );
            (screen, policy)
        })
        .collect()
}
