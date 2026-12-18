//! 宿主安全操作命令凭证与全局撤销登记表。
//!
//! 设计原因：隐私屏与物理输入锁调用可能排队在阻塞线程池/GUI 线程/输入线程中，外层超时或断线
//! 后若仅丢弃 `JoinHandle`，迟到任务仍会产生真实系统副作用。本模块为每条安全命令分配 owner、
//! 单调代次、目标与截止状态，并记录活跃/已撤销 `(owner, generation)` 与资源归属；平台副作用与
//! 迟到补偿均须通过代次闸门，较新代次接管后绝不执行陈旧副作用或覆盖补偿。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_domain::PrivacyScreenMode;

use crate::{AppError, ports::system::HostPowerControlPort};

/// 隐私安全资源规范标识（宿主命令 target 与平台资源归属共用）。
pub const SECURITY_RESOURCE_PRIVACY_SCREEN: &str = "privacy_screen";
/// 物理输入锁资源规范标识。
pub const SECURITY_RESOURCE_INPUT_LOCK: &str = "input_lock";

type ResourceKey = (String, &'static str);

/// 安全命令凭证：可跨线程克隆，撤销后所有迟到检查立即失效。
#[derive(Clone, Debug)]
pub struct SecurityCommandCredential {
    inner: Arc<CredentialInner>,
}

#[derive(Debug)]
struct CredentialInner {
    owner: String,
    generation: u64,
    target: &'static str,
    deadline: Instant,
    cancelled: AtomicBool,
    reason: Mutex<Option<String>>,
    started: AtomicBool,
    finished: AtomicBool,
    effect_committed: AtomicBool,
    compensation_restored_active: AtomicBool,
    compensation_claimed: AtomicBool,
}

impl SecurityCommandCredential {
    /// 所属会话/资源 owner。
    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    /// 本命令单调代次。
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// 命令目标标签。
    pub fn target(&self) -> &'static str {
        self.inner.target
    }

    /// 是否已被超时/断线显式撤销，或已越过截止时间。
    pub fn is_valid(&self) -> bool {
        self.is_valid_at(Instant::now())
    }

    /// 在指定时间判断凭证是否仍属于当前活跃 `(owner, generation)` 且可产生系统副作用。
    pub fn is_valid_at(&self, now: Instant) -> bool {
        self.can_apply_side_effect_at(now)
    }

    /// 是否已显式撤销。
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// 读取撤销原因。
    pub fn cancel_reason(&self) -> Option<String> {
        self.inner
            .reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 撤销本命令并登记被撤销的 `(owner, generation)` 恢复责任；返回是否此前未撤销。
    pub fn cancel(&self, reason: &str) -> bool {
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.cancel_entry(&self.inner, reason)
    }

    /// 标记进入原生副作用调用阶段。
    pub fn mark_started(&self) {
        self.inner.started.store(true, Ordering::Release);
    }

    /// 标记命令结束（正常/失败/放弃都要结束）并释放活跃代次槽位。
    pub fn mark_finished(&self) {
        self.inner.finished.store(true, Ordering::Release);
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.finish_entry(&self.inner);
    }

    /// 是否已完成整个安全命令生命周期（供确定性测试等待超时迟到任务收尾）。
    pub fn is_finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    /// 是否已进入过原生副作用阶段。
    pub fn was_started(&self) -> bool {
        self.inner.started.load(Ordering::Acquire)
    }

    /// 平台是否已实际提交过原生 OS 副作用（用于区分未执行即过期与迟到完成需补偿）。
    pub fn effect_committed(&self) -> bool {
        self.inner.effect_committed.load(Ordering::Acquire)
    }

    /// 是否仍是当前活跃 owner/generation 且未超时，可用于平台原生副作用前闸门。
    fn can_apply_side_effect_at(&self, now: Instant) -> bool {
        if self.inner.cancelled.load(Ordering::Acquire)
            || self.inner.finished.load(Ordering::Acquire)
            || now > self.inner.deadline
        {
            return false;
        }
        let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        let key = resource_key(&self.inner.owner, self.inner.target);
        registry.latest_registered_generation.get(&key) == Some(&self.inner.generation)
            && registry
                .active
                .get(&key)
                .is_some_and(|set| set.contains(&self.inner.generation))
    }

    /// 是否仍属被撤销且未被更新代次实际提交 OS 副作用接管的 `(owner, generation)`。
    /// 仅登记新请求但未真正提交 OS 副作用的新代次，不得提前剥夺旧已执行请求的补偿资格。
    fn can_compensate_effect(&self) -> bool {
        if !self.inner.cancelled.load(Ordering::Acquire)
            || self.inner.finished.load(Ordering::Acquire)
        {
            return false;
        }
        let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        let key = resource_key(&self.inner.owner, self.inner.target);
        let committed = registry
            .committed_owner_generation
            .get(&key)
            .copied()
            .unwrap_or(0);
        committed <= self.inner.generation
    }

    /// 原子认领一次补偿资格，确保被撤销代次最多补偿一次。
    fn claim_compensation(&self) -> bool {
        if !self.can_compensate_effect() {
            return false;
        }
        !self.inner.compensation_claimed.swap(true, Ordering::AcqRel)
    }
}

/// 显式平台执行票据：携带凭证跨越 CurtainCommand / 物理输入锁命令 / 阻塞线程，
/// 在获得串行执行权且真正调用 OS 副作用前校验当前活跃或撤销补偿代次。
/// 同时支持绑定 owner 的隐私屏条件释放票据：校验当前全局归属仍属该 owner 且无新活跃 owner 接管。
#[derive(Clone, Debug)]
pub struct SecurityCommandTicket {
    credential: SecurityCommandCredential,
    compensating: bool,
    conditional_privacy_owner: Option<String>,
}

impl SecurityCommandTicket {
    /// 构造活跃副作用票据：仅凭证仍为当前活跃 (owner, generation) 时允许执行。
    pub fn effect(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: false,
            conditional_privacy_owner: None,
        }
    }

    /// 构造迟到补偿票据：仅凭证仍属被撤销且未被新代次接管的 (owner, generation) 时允许执行。
    pub fn compensation(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: true,
            conditional_privacy_owner: None,
        }
    }

    /// 构造绑定指定会话 owner 的条件隐私屏释放票据，供断线守卫原子校验并关闭隐私屏。
    pub fn conditional_privacy_release(owner: &str) -> Self {
        Self {
            credential: detached_privacy_credential(owner),
            compensating: false,
            conditional_privacy_owner: Some(owner.to_owned()),
        }
    }

    /// 关联的安全命令凭证（条件释放票据返回仅承载 owner 的分离凭证）。
    pub fn credential(&self) -> &SecurityCommandCredential {
        &self.credential
    }

    /// 当前票据是否仍处于补偿模式。
    pub const fn is_compensating(&self) -> bool {
        self.compensating
    }

    /// 当前票据是否为绑定 owner 的隐私屏条件释放票据。
    pub fn is_conditional_privacy_release(&self) -> bool {
        self.conditional_privacy_owner.is_some()
    }

    /// 条件释放票据是否因其他 owner 已接管隐私屏而应无副作用跳过。
    pub fn is_conditional_privacy_release_skipped(&self) -> bool {
        self.conditional_privacy_owner
            .as_deref()
            .is_some_and(|owner| check_privacy_owner_release(owner).is_err())
    }

    /// 在真正执行 OS 副作用前显式校验代次，不依赖调用线程的 thread-local 上下文。
    pub fn check(&self) -> Result<(), AppError> {
        if let Some(owner) = &self.conditional_privacy_owner {
            return check_privacy_owner_release(owner);
        }
        check_credential_allowed(&self.credential, self.compensating)
    }

    /// 原生副作用提交后显式登记真实生效资源归属并标记副作用已真实发生。
    pub fn record_outcome(&self, active: bool) {
        if let Some(owner) = &self.conditional_privacy_owner {
            if !active {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
            }
            return;
        }
        record_effect_for(&self.credential.inner, self.compensating, active);
    }

    /// 同一登记表锁内原子复核票据仍有效并提交 effect_committed 与资源归属；
    /// 返回 false 表示期间已撤销/被替代，调用方必须本地回滚且不得让外层触发补偿。
    pub fn try_commit_effect(&self, active: bool) -> bool {
        if let Some(owner) = &self.conditional_privacy_owner {
            if check_privacy_owner_release(owner).is_err() {
                return false;
            }
            if !active {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
            }
            return true;
        }
        if self.compensating {
            return false;
        }
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.try_commit_effect(self, active)
    }

    /// 补偿成功恢复为原 Active 模式时保留既有资源归属，禁止补偿收尾按 Off 清理。
    pub fn mark_compensation_active_target(&self) {
        if self.compensating {
            self.credential
                .inner
                .compensation_restored_active
                .store(true, Ordering::Release);
        }
    }

    /// 仅标记已真实提交副作用但不改写资源归属（用于多 owner 持有引用解除）。
    pub fn note_effect_committed(&self) {
        if self.conditional_privacy_owner.is_some() {
            return;
        }
        if !self.compensating {
            self.credential
                .inner
                .effect_committed
                .store(true, Ordering::Release);
        }
    }
}

/// 为条件释放票据构造不参与代次登记的分离凭证，仅用于承载 owner/target 元数据。
fn detached_privacy_credential(owner: &str) -> SecurityCommandCredential {
    SecurityCommandCredential {
        inner: Arc::new(CredentialInner {
            owner: owner.to_owned(),
            generation: 0,
            target: SECURITY_RESOURCE_PRIVACY_SCREEN,
            deadline: Instant::now() + Duration::from_secs(86_400),
            cancelled: AtomicBool::new(false),
            reason: Mutex::new(None),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            effect_committed: AtomicBool::new(false),
            compensation_restored_active: AtomicBool::new(false),
            compensation_claimed: AtomicBool::new(false),
        }),
    }
}

fn check_privacy_owner_release(owner: &str) -> Result<(), AppError> {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    // 仅以已真正提交 OS 副作用的当前归属判断接管：仅登记但未提交的新 owner 不算接管，
    // 否则旧 owner 断线释放会被误跳过并留下无人负责的残留幕布。
    if let Some((held_owner, _)) = registry
        .held_resources
        .get(SECURITY_RESOURCE_PRIVACY_SCREEN)
        && held_owner != owner
    {
        return Err(AppError::InvalidState(format!(
            "隐私屏已由其他 owner 接管（请求 owner={owner}，当前 owner={held_owner}）"
        )));
    }
    Ok(())
}

fn check_credential_allowed(
    credential: &SecurityCommandCredential,
    compensating: bool,
) -> Result<(), AppError> {
    let allowed = if compensating {
        credential.can_compensate_effect()
    } else {
        credential.can_apply_side_effect_at(Instant::now())
    };
    if allowed {
        Ok(())
    } else {
        Err(AppError::InvalidState(format!(
            "安全命令代次已过期或被更新代次接管（owner={}，generation={}，target={}）",
            credential.owner(),
            credential.generation(),
            credential.target()
        )))
    }
}

fn resource_key(owner: &str, target: &'static str) -> ResourceKey {
    // 隐私屏是进程级全局单例资源：跨 owner 共用同一全局代次槽，避免新会话接管后旧会话仍可操作/补偿。
    if target == SECURITY_RESOURCE_PRIVACY_SCREEN {
        (String::new(), target)
    } else {
        (owner.to_owned(), target)
    }
}

/// 平台迟到补偿回调签名：显式接收补偿票据以跨越阻塞线程复核代次。
pub type SecurityCompensationCallback =
    dyn Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync;

/// 全局命令登记表：记录活跃/被撤销的 `(owner, generation)` 及实际副作用资源归属。
#[derive(Default)]
struct SecurityCommandRegistry {
    next_generation: u64,
    entries: Vec<Weak<CredentialInner>>,
    /// 最新登记的请求代次：用于阻断尚未开始/尚未提交的过期票据副作用。
    latest_registered_generation: HashMap<ResourceKey, u64>,
    /// 最新真正提交过 OS 副作用的代次：用于阻止旧代次覆盖已实际接管的 owner 状态。
    committed_owner_generation: HashMap<ResourceKey, u64>,
    active: HashMap<ResourceKey, BTreeSet<u64>>,
    held_resources: HashMap<&'static str, (String, u64)>,
    recovery_resources: HashMap<&'static str, BTreeSet<String>>,
}

impl SecurityCommandRegistry {
    /// 与注册/撤销/归属更新共用同一登记表锁，原子校验有效代次并提交副作用与归属。
    fn try_commit_effect(&mut self, ticket: &SecurityCommandTicket, active: bool) -> bool {
        let entry = &ticket.credential.inner;
        if entry.cancelled.load(Ordering::Acquire)
            || entry.finished.load(Ordering::Acquire)
            || Instant::now() > entry.deadline
        {
            return false;
        }
        let key = resource_key(&entry.owner, entry.target);
        if self.latest_registered_generation.get(&key) != Some(&entry.generation)
            || !self
                .active
                .get(&key)
                .is_some_and(|set| set.contains(&entry.generation))
        {
            return false;
        }
        let committed = self
            .committed_owner_generation
            .get(&key)
            .copied()
            .unwrap_or(0);
        if entry.generation < committed {
            return false;
        }
        if entry.effect_committed.load(Ordering::Acquire) {
            return true;
        }
        entry.effect_committed.store(true, Ordering::Release);
        self.committed_owner_generation
            .insert(key, entry.generation);
        if active {
            self.held_resources
                .insert(entry.target, (entry.owner.clone(), entry.generation));
            remove_recovery_owner(self, entry.target, &entry.owner);
        } else {
            self.held_resources.remove(entry.target);
            remove_recovery_owner(self, entry.target, &entry.owner);
        }
        true
    }

    fn register(
        &mut self,
        owner: &str,
        target: &'static str,
        timeout: Duration,
    ) -> SecurityCommandCredential {
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|entry| !entry.finished.load(Ordering::Acquire))
        });
        self.next_generation = self.next_generation.saturating_add(1);
        let generation = self.next_generation;
        let inner = Arc::new(CredentialInner {
            owner: owner.to_owned(),
            generation,
            target,
            deadline: Instant::now() + timeout,
            cancelled: AtomicBool::new(false),
            reason: Mutex::new(None),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            effect_committed: AtomicBool::new(false),
            compensation_restored_active: AtomicBool::new(false),
            compensation_claimed: AtomicBool::new(false),
        });
        let key = resource_key(owner, target);
        self.latest_registered_generation
            .insert(key.clone(), generation);
        self.active
            .entry(key.clone())
            .or_default()
            .insert(generation);
        self.entries.push(Arc::downgrade(&inner));
        SecurityCommandCredential { inner }
    }

    fn cancel_entry(&mut self, entry: &CredentialInner, reason: &str) -> bool {
        let was_new = !entry.cancelled.swap(true, Ordering::AcqRel);
        let mut slot = entry.reason.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(reason.to_owned());
        }
        drop(slot);
        let key = resource_key(&entry.owner, entry.target);
        if let Some(set) = self.active.get_mut(&key) {
            set.remove(&entry.generation);
            if set.is_empty() {
                self.active.remove(&key);
            }
        }
        was_new
    }

    fn finish_entry(&mut self, entry: &CredentialInner) {
        let key = resource_key(&entry.owner, entry.target);
        if let Some(set) = self.active.get_mut(&key) {
            set.remove(&entry.generation);
            if set.is_empty() {
                self.active.remove(&key);
            }
        }
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|item| !item.finished.load(Ordering::Acquire))
        });
        self.reclaim_idle_input_lock_owner(&entry.owner, entry.target);
    }

    /// 当物理输入锁维度的指定会话 owner 满足「无活跃命令、无当前持有者、无待恢复记录、无在途补偿/命令」时，
    /// 回收其 `latest_registered_generation` 与 `committed_owner_generation` 条目，防止长期服务内存单调增长；
    /// 共享隐私屏资源继续保留全局单调代次保护，绝不回收。
    fn reclaim_idle_input_lock_owner(&mut self, owner: &str, target: &'static str) {
        if target != SECURITY_RESOURCE_INPUT_LOCK {
            return;
        }
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|item| !item.finished.load(Ordering::Acquire))
        });
        let key = resource_key(owner, target);
        let has_active = self
            .active
            .get(&key)
            .is_some_and(|generations| !generations.is_empty());
        let is_held_by_owner = self
            .held_resources
            .get(target)
            .is_some_and(|(held_owner, _)| held_owner == owner);
        let has_recovery = self
            .recovery_resources
            .get(target)
            .is_some_and(|owners| owners.contains(owner));
        let has_unfinished_or_inflight =
            self.entries.iter().filter_map(Weak::upgrade).any(|item| {
                item.target == target
                    && item.owner == owner
                    && !item.finished.load(Ordering::Acquire)
            });
        if !has_active && !is_held_by_owner && !has_recovery && !has_unfinished_or_inflight {
            self.latest_registered_generation.remove(&key);
            self.committed_owner_generation.remove(&key);
        }
    }

    fn revoke_owner(&mut self, owner: &str) -> usize {
        let targets: Vec<Arc<CredentialInner>> = self
            .entries
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|entry| entry.owner == owner && !entry.finished.load(Ordering::Acquire))
            .collect();
        let mut revoked = 0usize;
        for entry in targets {
            if self.cancel_entry(&entry, "会话断线/退出撤销待决安全命令") {
                revoked += 1;
            }
        }
        revoked
    }

    fn active_count(&self, owner: &str) -> usize {
        self.entries
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|entry| {
                !entry.finished.load(Ordering::Acquire)
                    && entry.owner == owner
                    && !entry.cancelled.load(Ordering::Acquire)
            })
            .count()
    }
}

fn global_registry() -> &'static Mutex<SecurityCommandRegistry> {
    static REGISTRY: OnceLock<Mutex<SecurityCommandRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(SecurityCommandRegistry::default()))
}

/// 入队前登记一条安全命令，返回带 owner/代次/截止时间的凭证。
pub fn register_security_command(
    owner: &str,
    target: &'static str,
    timeout: Duration,
) -> SecurityCommandCredential {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register(owner, target, timeout)
}

/// 撤销指定 owner 全部未完成安全命令（断线/退出必须先调用）。
pub fn revoke_security_commands_for_owner(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .revoke_owner(owner)
}

/// 查询指定 owner 当前仍有效且未完成的安全命令数（诊断与确定性测试）。
pub fn active_security_command_count(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .active_count(owner)
}

/// 平台安全副作用线程上下文：区分正在产生副作用与正在执行迟到补偿。
#[derive(Clone)]
struct ExecutionScopeEntry {
    credential: SecurityCommandCredential,
    compensating: bool,
}

thread_local! {
    static SECURITY_EXECUTION_SCOPES: RefCell<Vec<ExecutionScopeEntry>> =
        const { RefCell::new(Vec::new()) };
}

/// RAII 线程上下文守卫，退出时恢复上一层作用域避免嵌套污染。
struct ExecutionScopeGuard;

impl ExecutionScopeGuard {
    fn enter(credential: SecurityCommandCredential, compensating: bool) -> Self {
        SECURITY_EXECUTION_SCOPES.with(|scopes| {
            scopes.borrow_mut().push(ExecutionScopeEntry {
                credential,
                compensating,
            });
        });
        Self
    }
}

impl Drop for ExecutionScopeGuard {
    fn drop(&mut self) {
        SECURITY_EXECUTION_SCOPES.with(|scopes| {
            scopes.borrow_mut().pop();
        });
    }
}

fn current_execution_scope() -> Option<ExecutionScopeEntry> {
    SECURITY_EXECUTION_SCOPES.with(|scopes| scopes.borrow().last().cloned())
}

/// 平台原生副作用前代次闸门：无作用域（普通非命令调用）放行；
/// 处于安全命令作用域时仅当前活跃代次可执行副作用，仅被撤销且未被接管的代次可执行补偿。
pub fn ensure_platform_security_effect_allowed() -> Result<(), AppError> {
    let Some(scope) = current_execution_scope() else {
        return Ok(());
    };
    check_credential_allowed(&scope.credential, scope.compensating)
}

/// 平台副作用成功后的资源归属登记：记录真实生效资源所属 `(owner, generation)`，
/// 供断线守卫只回收自身会话资源并防止其他会话误清理。
pub fn record_platform_security_effect_outcome(active: bool) {
    let Some(scope) = current_execution_scope() else {
        return;
    };
    record_effect_for(&scope.credential.inner, scope.compensating, active);
}

fn record_effect_for(entry: &CredentialInner, compensating: bool, active: bool) {
    if !compensating {
        entry.effect_committed.store(true, Ordering::Release);
    }
    let key = resource_key(&entry.owner, entry.target);
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    if compensating {
        if !active {
            if registry
                .held_resources
                .get(entry.target)
                .is_some_and(|(owner, generation)| {
                    owner == &entry.owner && *generation == entry.generation
                })
            {
                registry.held_resources.remove(entry.target);
            }
            remove_recovery_owner(&mut registry, entry.target, &entry.owner);
        }
        return;
    }
    let committed = registry
        .committed_owner_generation
        .get(&key)
        .copied()
        .unwrap_or(0);
    if entry.generation < committed {
        // 已有更新代次实际提交 OS 副作用完成接管：迟到旧代次既不得改归属也不得覆盖新状态。
        return;
    }
    registry
        .committed_owner_generation
        .insert(key, entry.generation);
    if active {
        registry
            .held_resources
            .insert(entry.target, (entry.owner.clone(), entry.generation));
        remove_recovery_owner(&mut registry, entry.target, &entry.owner);
    } else {
        registry.held_resources.remove(entry.target);
        remove_recovery_owner(&mut registry, entry.target, &entry.owner);
    }
}

fn remove_recovery_owner(
    registry: &mut SecurityCommandRegistry,
    target: &'static str,
    owner: &str,
) {
    let remove_set = registry
        .recovery_resources
        .get_mut(target)
        .map(|owners| {
            owners.remove(owner);
            owners.is_empty()
        })
        .unwrap_or(false);
    if remove_set {
        registry.recovery_resources.remove(target);
    }
}

fn mark_compensation_recovery(credential: &SecurityCommandCredential) {
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .recovery_resources
        .entry(credential.inner.target)
        .or_default()
        .insert(credential.inner.owner.clone());
}

/// 指定 owner 前缀下的安全命令注册表条目诊断快照（供内存有界回收回归测试验证）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SecurityRegistryDiagnostics {
    pub input_lock_latest_registered_count: usize,
    pub input_lock_committed_owner_count: usize,
    pub input_lock_active_count: usize,
    pub input_lock_recovery_owner_count: usize,
    pub input_lock_unfinished_entry_count: usize,
    pub input_lock_held_by_prefix: bool,
    pub privacy_committed_generation: Option<u64>,
}

/// 统计指定 `owner_prefix` 在物理输入锁维度的注册表驻留条目数，以及共享隐私屏全局代次水位。
pub fn security_registry_diagnostics_for_owner_prefix(
    owner_prefix: &str,
) -> SecurityRegistryDiagnostics {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    let matches_input_lock_key = |(owner, target): &ResourceKey| -> bool {
        *target == SECURITY_RESOURCE_INPUT_LOCK && owner.starts_with(owner_prefix)
    };
    let input_lock_latest_registered_count = registry
        .latest_registered_generation
        .keys()
        .filter(|key| matches_input_lock_key(key))
        .count();
    let input_lock_committed_owner_count = registry
        .committed_owner_generation
        .keys()
        .filter(|key| matches_input_lock_key(key))
        .count();
    let input_lock_active_count = registry
        .active
        .iter()
        .filter(|(key, set)| matches_input_lock_key(key) && !set.is_empty())
        .count();
    let input_lock_recovery_owner_count = registry
        .recovery_resources
        .get(SECURITY_RESOURCE_INPUT_LOCK)
        .map(|owners| {
            owners
                .iter()
                .filter(|owner| owner.starts_with(owner_prefix))
                .count()
        })
        .unwrap_or(0);
    let input_lock_unfinished_entry_count = registry
        .entries
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|entry| {
            entry.target == SECURITY_RESOURCE_INPUT_LOCK
                && entry.owner.starts_with(owner_prefix)
                && !entry.finished.load(Ordering::Acquire)
        })
        .count();
    let input_lock_held_by_prefix = registry
        .held_resources
        .get(SECURITY_RESOURCE_INPUT_LOCK)
        .is_some_and(|(held_owner, _)| held_owner.starts_with(owner_prefix));
    let privacy_key = resource_key("", SECURITY_RESOURCE_PRIVACY_SCREEN);
    let privacy_committed_generation = registry
        .committed_owner_generation
        .get(&privacy_key)
        .copied();
    SecurityRegistryDiagnostics {
        input_lock_latest_registered_count,
        input_lock_committed_owner_count,
        input_lock_active_count,
        input_lock_recovery_owner_count,
        input_lock_unfinished_entry_count,
        input_lock_held_by_prefix,
        privacy_committed_generation,
    }
}

/// 查询指定规范资源是否仍实际归属该会话 owner（仅用于断线守卫自身资源判定）。
pub fn security_resource_owned_by(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .held_resources
        .get(target)
        .is_some_and(|(held_owner, _)| held_owner == owner)
}

/// 查询资源当前是否有明确归属 owner（区分旧测试桩无归属记录与已被其他会话接管）。
pub fn security_resource_has_owner(target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry.held_resources.contains_key(target)
}

/// 查询指定会话 owner 是否仍有失败的补偿恢复责任。
pub fn security_resource_recovery_pending_for_owner(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .recovery_resources
        .get(target)
        .is_some_and(|owners| owners.contains(owner))
}

/// 守卫确认自身资源已恢复后清除归属与恢复责任（不得影响其他会话）。
/// 隐私屏为进程级全局单例：只要当前没有其他 owner 持有 held_resources（为空或持有者就是本 owner），
/// 以其他会话最早活跃代次为上限推进 `committed_owner_generation`，令断线前任何迟到补偿票据失效而不误伤已登记的新会话；
/// 若当前不存在其他会话的活跃命令，则同步推进 `next_generation` 保证未来新会话获得严格更大的代次。
pub fn clear_security_resource_ownership(owner: &str, target: &'static str) {
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    let clear_held = registry
        .held_resources
        .get(target)
        .is_some_and(|(held_owner, _)| held_owner == owner);
    if clear_held {
        registry.held_resources.remove(target);
    }
    if target == SECURITY_RESOURCE_PRIVACY_SCREEN {
        let held_by_other = registry
            .held_resources
            .get(target)
            .is_some_and(|(held_owner, _)| held_owner != owner);
        if !held_by_other {
            let key = resource_key(owner, target);
            // 共享隐私屏全部会话复用同一 key，须从凭证项反查是否存在其他会话的活跃命令。
            let active = registry.active.get(&key);
            let min_other_gen = registry
                .entries
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|entry| {
                    entry.target == target
                        && entry.owner != owner
                        && active.is_some_and(|set| set.contains(&entry.generation))
                })
                .map(|entry| entry.generation)
                .min();
            let advanced = min_other_gen.unwrap_or_else(|| {
                registry.next_generation = registry.next_generation.saturating_add(1);
                registry.next_generation
            });
            let entry = registry.committed_owner_generation.entry(key).or_insert(0);
            if *entry < advanced {
                *entry = advanced;
            }
        }
    }
    remove_recovery_owner(&mut registry, target, owner);
    registry.reclaim_idle_input_lock_owner(owner, target);
}

/// 补偿执行结果：跳过表示已被更新代次接管，必须保留新代次状态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCompensationOutcome {
    /// 当前代次不再持有撤销补偿责任，未执行补偿。
    SkippedSuperseded,
    /// 补偿执行成功。
    Applied,
    /// 补偿执行失败（已登记会话恢复责任）。
    Failed(String),
}

/// 在阻塞线程中执行一次代次受控的迟到补偿；仅当仍属被撤销且未被接管的 `(owner, generation)` 才调用。
pub fn compensate_security_command_if_revoked<C>(
    credential: &SecurityCommandCredential,
    compensate: C,
) -> SecurityCompensationOutcome
where
    C: FnOnce() -> Result<(), AppError>,
{
    compensate_security_command_if_revoked_with_ticket(credential, |_ticket| compensate())
}

/// 带显式补偿票据的迟到补偿执行入口：票据随平台执行队列传递并在 OS 副作用前复核。
pub fn compensate_security_command_if_revoked_with_ticket<C>(
    credential: &SecurityCommandCredential,
    compensate: C,
) -> SecurityCompensationOutcome
where
    C: FnOnce(&SecurityCommandTicket) -> Result<(), AppError>,
{
    if !credential.claim_compensation() {
        return SecurityCompensationOutcome::SkippedSuperseded;
    }
    let ticket = SecurityCommandTicket::compensation(credential);
    let _scope = ExecutionScopeGuard::enter(credential.clone(), true);
    match compensate(&ticket) {
        Ok(()) => {
            if !credential
                .inner
                .compensation_restored_active
                .load(Ordering::Acquire)
            {
                clear_security_resource_ownership(&credential.inner.owner, credential.inner.target);
            }
            SecurityCompensationOutcome::Applied
        }
        Err(err) => {
            mark_compensation_recovery(credential);
            SecurityCompensationOutcome::Failed(err.to_string())
        }
    }
}

/// 外层隐私屏迟到补偿目标：仅原模式为 Off 时关闭，否则回退恢复原 Active 模式并保留归属。
pub fn compensate_privacy_mode_to_prior_mode(
    system_control: &dyn HostPowerControlPort,
    prior_mode: PrivacyScreenMode,
    ticket: &SecurityCommandTicket,
) -> Result<(), AppError> {
    if prior_mode == PrivacyScreenMode::Off {
        system_control.set_privacy_mode_with_ticket(PrivacyScreenMode::Off, ticket)
    } else {
        system_control.set_privacy_mode_with_ticket(prior_mode, ticket)?;
        ticket.mark_compensation_active_target();
        Ok(())
    }
}

/// 安全命令最终观测结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCommandOutcome {
    /// 凭证有效且原生操作成功。
    Applied,
    /// 执行前发现凭证已撤销/过期/被新代次接管，未产生任何系统副作用。
    AbortedBeforeEffect,
    /// 原生调用后确认凭证已撤销/过期，并已按代次执行补偿恢复（被新代次接管时跳过补偿）。
    RevokedAfterEffect {
        op_error: Option<String>,
        compensation_error: Option<String>,
    },
    /// 凭证仍有效但原生操作失败。
    Failed(String),
    /// 外层超时已撤销凭证；迟到阻塞任务若已产生副作用会自行按代次补偿。
    TimedOut,
}

fn compensation_error_from_outcome(outcome: SecurityCompensationOutcome) -> Option<String> {
    match outcome {
        SecurityCompensationOutcome::Failed(err) => Some(err),
        SecurityCompensationOutcome::Applied | SecurityCompensationOutcome::SkippedSuperseded => {
            None
        }
    }
}

async fn compensate_outer_async<C>(
    credential: &SecurityCommandCredential,
    compensate: Arc<C>,
) -> Option<String>
where
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
{
    let credential_for_task = credential.clone();
    match tokio::task::spawn_blocking(move || {
        compensate_security_command_if_revoked_with_ticket(&credential_for_task, |ticket| {
            compensate(ticket)
        })
    })
    .await
    {
        Ok(outcome) => compensation_error_from_outcome(outcome),
        Err(err) => Some(format!("补偿阻塞任务异常终止：{err}")),
    }
}

/// 在阻塞任务中执行安全命令：进入副作用前与原生调用后均校验活跃 `(owner, generation)`；
/// 超时立即撤销凭证，迟到完成若仍属被撤销代次则通过 `spawn_blocking` 执行补偿恢复。
pub async fn run_security_command<F, C>(
    credential: SecurityCommandCredential,
    timeout: Duration,
    op: F,
    compensate: C,
) -> SecurityCommandOutcome
where
    F: FnOnce(&SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
{
    run_security_command_with_cancel(credential, timeout, op, compensate, || false).await
}

/// 带外部取消谓词的安全命令执行器：在释放 `finished` 标记前复核会话级取消信号，
/// 确保“副作用刚完成同时会话断开”场景能真实触发撤销补偿而非因提前 `mark_finished` 变成死路径。
pub async fn run_security_command_with_cancel<F, C, S>(
    credential: SecurityCommandCredential,
    timeout: Duration,
    op: F,
    compensate: C,
    should_cancel: S,
) -> SecurityCommandOutcome
where
    F: FnOnce(&SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
    S: Fn() -> bool + Send + Sync + 'static,
{
    let compensate = Arc::new(compensate);
    let should_cancel = Arc::new(should_cancel);
    let worker_credential = credential.clone();
    let worker_compensate = Arc::clone(&compensate);
    let worker_should_cancel = Arc::clone(&should_cancel);
    let mut handle = tokio::task::spawn_blocking(move || {
        if worker_should_cancel() {
            let _ = worker_credential.cancel("会话已断开");
            revoke_security_commands_for_owner(&worker_credential.inner.owner);
            worker_credential.mark_finished();
            return SecurityCommandOutcome::AbortedBeforeEffect;
        }
        if !worker_credential.can_apply_side_effect_at(Instant::now()) {
            worker_credential.mark_finished();
            return SecurityCommandOutcome::AbortedBeforeEffect;
        }
        worker_credential.mark_started();
        let op_result = {
            let _scope = ExecutionScopeGuard::enter(worker_credential.clone(), false);
            let ticket = SecurityCommandTicket::effect(&worker_credential);
            op(&ticket)
        };
        let cancelled_during_op = worker_should_cancel();
        if cancelled_during_op || !worker_credential.can_apply_side_effect_at(Instant::now()) {
            if cancelled_during_op {
                let _ = worker_credential.cancel("会话已断开");
                revoke_security_commands_for_owner(&worker_credential.inner.owner);
            } else if !worker_credential.is_cancelled() {
                let _ = worker_credential.cancel("安全命令执行超过截止时间");
            }
            if op_result.is_err() && !worker_credential.effect_committed() {
                worker_credential.mark_finished();
                return SecurityCommandOutcome::AbortedBeforeEffect;
            }
            let compensation_error = compensation_error_from_outcome(
                compensate_security_command_if_revoked_with_ticket(&worker_credential, |ticket| {
                    worker_compensate(ticket)
                }),
            );
            worker_credential.mark_finished();
            return SecurityCommandOutcome::RevokedAfterEffect {
                op_error: op_result.err().map(|err| err.to_string()),
                compensation_error,
            };
        }
        match op_result {
            Ok(()) => SecurityCommandOutcome::Applied,
            Err(err) => {
                worker_credential.mark_finished();
                SecurityCommandOutcome::Failed(err.to_string())
            }
        }
    });
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(SecurityCommandOutcome::Applied)) => {
            let caller_cancelled = should_cancel();
            if !caller_cancelled && credential.can_apply_side_effect_at(Instant::now()) {
                credential.mark_finished();
                SecurityCommandOutcome::Applied
            } else {
                if caller_cancelled {
                    let _ = credential.cancel("会话已断开");
                    revoke_security_commands_for_owner(&credential.inner.owner);
                } else if !credential.is_cancelled() {
                    let _ = credential.cancel("安全命令超过截止时间");
                }
                let compensation_error = compensate_outer_async(&credential, compensate).await;
                credential.mark_finished();
                SecurityCommandOutcome::RevokedAfterEffect {
                    op_error: None,
                    compensation_error,
                }
            }
        }
        Ok(Ok(outcome)) => {
            credential.mark_finished();
            outcome
        }
        Ok(Err(join_err)) => {
            credential.mark_finished();
            SecurityCommandOutcome::Failed(format!("安全命令阻塞任务异常终止：{join_err}"))
        }
        Err(_) => {
            let _ = credential.cancel("安全命令执行超时");
            let watcher_credential = credential.clone();
            let watcher_compensate = Arc::clone(&compensate);
            tokio::spawn(async move {
                if let Ok(SecurityCommandOutcome::Applied) = handle.await {
                    let _ = compensate_outer_async(&watcher_credential, watcher_compensate).await;
                }
                watcher_credential.mark_finished();
            });
            SecurityCommandOutcome::TimedOut
        }
    }
}
