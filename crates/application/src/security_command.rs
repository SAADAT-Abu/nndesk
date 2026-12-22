//! Host security operation command credentials and global revocation registry.
//!
//! Design: privacy screen and physical input lock calls may be queued on the blocking thread pool /
//! GUI thread / input thread; after an outer timeout or disconnect,
//! merely dropping the `JoinHandle` still lets the late task produce real system side effects. This
//! module assigns each security command an owner,
//! a monotonic generation, a target and a deadline state, and records active/revoked `(owner,
//! generation)` pairs and resource ownership; platform side effects and
//! late compensation must all pass the generation gate, and once a newer generation takes over,
//! stale side effects never run and never overwrite compensation.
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

/// Canonical identifier of the privacy security resource (shared by host command targets and
/// platform resource ownership).
pub const SECURITY_RESOURCE_PRIVACY_SCREEN: &str = "privacy_screen";
/// Canonical identifier of the physical input lock resource.
pub const SECURITY_RESOURCE_INPUT_LOCK: &str = "input_lock";

type ResourceKey = (String, &'static str);

/// Security command credential: clonable across threads, and every late check fails immediately
/// after revocation.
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
    /// Owning session/resource owner.
    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    /// Monotonic generation of this command.
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// Command target label.
    pub fn target(&self) -> &'static str {
        self.inner.target
    }

    /// Whether it was explicitly revoked by timeout/disconnect or has passed its deadline.
    pub fn is_valid(&self) -> bool {
        self.is_valid_at(Instant::now())
    }

    /// Returns whether, at the given time, the credential still belongs to the current active
    /// `(owner, generation)` and may produce system side effects.
    pub fn is_valid_at(&self, now: Instant) -> bool {
        self.can_apply_side_effect_at(now)
    }

    /// Whether it was explicitly revoked.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Reads the revocation reason.
    pub fn cancel_reason(&self) -> Option<String> {
        self.inner
            .reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Revokes this command and registers the recovery responsibility of the revoked `(owner,
    /// generation)`; returns whether it was not revoked before.
    pub fn cancel(&self, reason: &str) -> bool {
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.cancel_entry(&self.inner, reason)
    }

    /// Marks entry into the native side effect call stage.
    pub fn mark_started(&self) {
        self.inner.started.store(true, Ordering::Release);
    }

    /// Marks the command finished (normal, failed or abandoned must all finish) and releases the
    /// active generation slot.
    pub fn mark_finished(&self) {
        self.inner.finished.store(true, Ordering::Release);
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.finish_entry(&self.inner);
    }

    /// Whether the whole security command lifecycle has completed (for deterministic tests waiting
    /// for late timed-out tasks to wrap up).
    pub fn is_finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    /// Whether the native side effect stage has been entered.
    pub fn was_started(&self) -> bool {
        self.inner.started.load(Ordering::Acquire)
    }

    /// Whether the platform actually committed a native OS side effect (to tell "expired before
    /// running" from "completed late, needs compensation").
    pub fn effect_committed(&self) -> bool {
        self.inner.effect_committed.load(Ordering::Acquire)
    }

    /// Whether it is still the current active owner/generation and not timed out; usable as the
    /// gate before platform native side effects.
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

    /// Whether it is still a revoked `(owner, generation)` not taken over by a newer generation
    /// that actually committed OS side effects.
    /// A newer generation that was only registered and never really committed OS side effects must
    /// not strip an older executed request of its compensation eligibility early.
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

    /// Atomically claims compensation eligibility once, so a revoked generation is compensated at
    /// most once.
    fn claim_compensation(&self) -> bool {
        if !self.can_compensate_effect() {
            return false;
        }
        !self.inner.compensation_claimed.swap(true, Ordering::AcqRel)
    }
}

/// Explicit platform execution ticket: carries the credential across CurtainCommand / physical
/// input lock commands / blocking threads,
/// validating the current active or revoked-compensation generation after obtaining serial
/// execution rights and right before calling OS side effects.
/// Also supports owner-bound conditional privacy screen release tickets: validates that the current
/// global ownership still belongs to that owner and no new active owner has taken over.
#[derive(Clone, Debug)]
pub struct SecurityCommandTicket {
    credential: SecurityCommandCredential,
    compensating: bool,
    conditional_privacy_owner: Option<String>,
}

impl SecurityCommandTicket {
    /// Builds an active side effect ticket: allowed to run only while the credential is still the
    /// current active (owner, generation).
    pub fn effect(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: false,
            conditional_privacy_owner: None,
        }
    }

    /// Builds a late compensation ticket: allowed to run only while the credential is still a
    /// revoked (owner, generation) not taken over by a new generation.
    pub fn compensation(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: true,
            conditional_privacy_owner: None,
        }
    }

    /// Builds a conditional privacy screen release ticket bound to the given session owner, for the
    /// disconnect guard to atomically verify and close the privacy screen.
    pub fn conditional_privacy_release(owner: &str) -> Self {
        Self {
            credential: detached_privacy_credential(owner),
            compensating: false,
            conditional_privacy_owner: Some(owner.to_owned()),
        }
    }

    /// The associated security command credential (conditional release tickets return a detached
    /// credential carrying only the owner).
    pub fn credential(&self) -> &SecurityCommandCredential {
        &self.credential
    }

    /// Whether the ticket is still in compensation mode.
    pub const fn is_compensating(&self) -> bool {
        self.compensating
    }

    /// Whether the ticket is an owner-bound conditional privacy screen release ticket.
    pub fn is_conditional_privacy_release(&self) -> bool {
        self.conditional_privacy_owner.is_some()
    }

    /// Whether a conditional release ticket should be skipped without side effects because another
    /// owner has taken over the privacy screen.
    pub fn is_conditional_privacy_release_skipped(&self) -> bool {
        self.conditional_privacy_owner
            .as_deref()
            .is_some_and(|owner| check_privacy_owner_release(owner).is_err())
    }

    /// Explicitly validates the generation right before performing OS side effects, without relying
    /// on the calling thread's thread-local context.
    pub fn check(&self) -> Result<(), AppError> {
        if let Some(owner) = &self.conditional_privacy_owner {
            return check_privacy_owner_release(owner);
        }
        check_credential_allowed(&self.credential, self.compensating)
    }

    /// After a native side effect commits, explicitly registers the real resource ownership and
    /// marks the side effect as really having happened.
    pub fn record_outcome(&self, active: bool) {
        if let Some(owner) = &self.conditional_privacy_owner {
            if !active {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
            }
            return;
        }
        record_effect_for(&self.credential.inner, self.compensating, active);
    }

    /// Atomically rechecks, under the same registry lock, that the ticket is still valid and
    /// commits effect_committed and resource ownership;
    /// returns false when it was revoked/superseded meanwhile, and the caller must roll back
    /// locally without letting the outer layer trigger compensation.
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

    /// When compensation successfully restores the original Active mode, existing resource
    /// ownership is kept, and compensation wrap-up must not clean up as Off.
    pub fn mark_compensation_active_target(&self) {
        if self.compensating {
            self.credential
                .inner
                .compensation_restored_active
                .store(true, Ordering::Release);
        }
    }

    /// Only marks the side effect as really committed without rewriting resource ownership (for
    /// releasing references held by multiple owners).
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

/// Builds a detached credential for conditional release tickets that takes no part in generation
/// registration, only carrying owner/target metadata.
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
    // Takeover is judged only by the current ownership that really committed OS side effects: a new
    // owner that only registered without committing does not count,
    // otherwise the old owner's disconnect release would be skipped by mistake, leaving an unowned
    // leftover curtain.
    if let Some((held_owner, _)) = registry
        .held_resources
        .get(SECURITY_RESOURCE_PRIVACY_SCREEN)
        && held_owner != owner
    {
        return Err(AppError::InvalidState(format!(
            "The privacy screen was taken over by another owner (requested owner={owner}, current owner={held_owner})"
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
            "The security command generation expired or was taken over by a newer generation (owner={}, generation={}, target={})",
            credential.owner(),
            credential.generation(),
            credential.target()
        )))
    }
}

fn resource_key(owner: &str, target: &'static str) -> ResourceKey {
    // The privacy screen is a process-wide global singleton: all owners share one global generation
    // slot, so an old session cannot still operate/compensate after a new session takes over.
    if target == SECURITY_RESOURCE_PRIVACY_SCREEN {
        (String::new(), target)
    } else {
        (owner.to_owned(), target)
    }
}

/// Signature of the platform late compensation callback: explicitly receives the compensation
/// ticket to recheck the generation across blocking threads.
pub type SecurityCompensationCallback =
    dyn Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync;

/// Global command registry: records active/revoked `(owner, generation)` pairs and the actual side
/// effect resource ownership.
#[derive(Default)]
struct SecurityCommandRegistry {
    next_generation: u64,
    entries: Vec<Weak<CredentialInner>>,
    /// Latest registered request generation: used to block side effects of expired tickets not yet
    /// started/committed.
    latest_registered_generation: HashMap<ResourceKey, u64>,
    /// Latest generation that really committed OS side effects: used to stop old generations
    /// overwriting owner state already taken over.
    committed_owner_generation: HashMap<ResourceKey, u64>,
    active: HashMap<ResourceKey, BTreeSet<u64>>,
    held_resources: HashMap<&'static str, (String, u64)>,
    recovery_resources: HashMap<&'static str, BTreeSet<String>>,
}

impl SecurityCommandRegistry {
    /// Shares the same registry lock with registration/revocation/ownership updates, atomically
    /// validating the effective generation and committing side effects and ownership.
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

    /// When a session owner in the physical input lock dimension has "no active command, no current
    /// holder, no pending recovery record and no in-flight compensation/command",
    /// its `latest_registered_generation` and `committed_owner_generation` entries are reclaimed,
    /// so memory does not grow monotonically in a long-running service;
    /// the shared privacy screen resource keeps its global monotonic generation protection and is
    /// never reclaimed.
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
            if self.cancel_entry(
                &entry,
                "Session disconnect/exit revoked the pending security command",
            ) {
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

/// Registers a security command before enqueueing, returning a credential with
/// owner/generation/deadline.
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

/// Revokes every unfinished security command of the given owner (must be called first on
/// disconnect/exit).
pub fn revoke_security_commands_for_owner(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .revoke_owner(owner)
}

/// Queries the number of still valid, unfinished security commands of the given owner (for
/// diagnostics and deterministic tests).
pub fn active_security_command_count(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .active_count(owner)
}

/// Platform security side effect thread context: distinguishes producing side effects from running
/// late compensation.
#[derive(Clone)]
struct ExecutionScopeEntry {
    credential: SecurityCommandCredential,
    compensating: bool,
}

thread_local! {
    static SECURITY_EXECUTION_SCOPES: RefCell<Vec<ExecutionScopeEntry>> =
        const { RefCell::new(Vec::new()) };
}

/// RAII thread context guard that restores the outer scope on exit, avoiding nested contamination.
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

/// Generation gate before platform native side effects: allowed without a scope (ordinary
/// non-command calls);
/// inside a security command scope only the current active generation may produce side effects, and
/// only a revoked, not taken over generation may compensate.
pub fn ensure_platform_security_effect_allowed() -> Result<(), AppError> {
    let Some(scope) = current_execution_scope() else {
        return Ok(());
    };
    check_credential_allowed(&scope.credential, scope.compensating)
}

/// Resource ownership registration after a successful platform side effect: records the `(owner,
/// generation)` owning the resource that really took effect,
/// so the disconnect guard only reclaims its own session's resources and other sessions cannot
/// clean them up by mistake.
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
        // A newer generation has actually committed OS side effects and taken over: a late old
        // generation may neither change ownership nor overwrite the new state.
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

/// Diagnostic snapshot of security command registry entries under a given owner prefix (for
/// regression tests verifying bounded memory reclamation).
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

/// Counts the registry entries resident in the physical input lock dimension for the given
/// `owner_prefix`, and the shared privacy screen global generation watermark.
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

/// Queries whether the given canonical resource still actually belongs to that session owner (only
/// for the disconnect guard's own resource decision).
pub fn security_resource_owned_by(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .held_resources
        .get(target)
        .is_some_and(|(held_owner, _)| held_owner == owner)
}

/// Queries whether the resource currently has an explicit owner (distinguishing old test stubs
/// without ownership records from takeover by another session).
pub fn security_resource_has_owner(target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry.held_resources.contains_key(target)
}

/// Queries whether the given session owner still has failed compensation recovery responsibility.
pub fn security_resource_recovery_pending_for_owner(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .recovery_resources
        .get(target)
        .is_some_and(|owners| owners.contains(owner))
}

/// Clears ownership and recovery responsibility once the guard confirms its own resources are
/// restored (must not affect other sessions).
/// The privacy screen is a process-wide global singleton: as long as no other owner holds
/// held_resources (empty, or the holder is this owner),
/// `committed_owner_generation` is advanced up to the earliest active generation of other sessions,
/// invalidating any late compensation tickets from before the disconnect without harming registered
/// new sessions;
/// if no other session has an active command, `next_generation` is advanced too so future sessions
/// get a strictly larger generation.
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
            // All sessions of the shared privacy screen reuse the same key, so the credential
            // entries must be searched for active commands from other sessions.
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

/// Compensation result: skipped means a newer generation took over and the new generation's state
/// must be kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCompensationOutcome {
    /// The current generation no longer holds revocation compensation responsibility; compensation
    /// was not run.
    SkippedSuperseded,
    /// Compensation succeeded.
    Applied,
    /// Compensation failed (session recovery responsibility was registered).
    Failed(String),
}

/// Runs one generation-gated late compensation on a blocking thread; only called while it is still
/// a revoked, not taken over `(owner, generation)`.
pub fn compensate_security_command_if_revoked<C>(
    credential: &SecurityCommandCredential,
    compensate: C,
) -> SecurityCompensationOutcome
where
    C: FnOnce() -> Result<(), AppError>,
{
    compensate_security_command_if_revoked_with_ticket(credential, |_ticket| compensate())
}

/// Late compensation entry point with an explicit compensation ticket: the ticket travels with the
/// platform execution queue and is rechecked before OS side effects.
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

/// Outer privacy screen late compensation target: only closes when the original mode was Off,
/// otherwise falls back to restoring the original Active mode and keeps ownership.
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

/// Final observed result of a security command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCommandOutcome {
    /// Credential valid and the native operation succeeded.
    Applied,
    /// The credential was found revoked/expired/taken over by a new generation before running; no
    /// system side effect was produced.
    AbortedBeforeEffect,
    /// The credential was confirmed revoked/expired after the native call, and compensation
    /// recovery ran per generation (skipped when taken over by a new generation).
    RevokedAfterEffect {
        op_error: Option<String>,
        compensation_error: Option<String>,
    },
    /// The credential is still valid but the native operation failed.
    Failed(String),
    /// The outer timeout revoked the credential; a late blocking task that already produced side
    /// effects compensates itself per generation.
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
        Err(err) => Some(format!(
            "The compensation blocking task terminated abnormally: {err}"
        )),
    }
}

/// Runs a security command in a blocking task: the active `(owner, generation)` is validated both
/// before the side effect and after the native call;
/// a timeout revokes the credential immediately, and a late completion still belonging to a revoked
/// generation runs compensation recovery via `spawn_blocking`.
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

/// Security command runner with an external cancellation predicate: rechecks the session-level
/// cancel signal before releasing the `finished` marker,
/// so the "side effect just completed while the session disconnected" case really triggers
/// revocation compensation instead of becoming a dead path through an early `mark_finished`.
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
            let _ = worker_credential.cancel("The session disconnected");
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
                let _ = worker_credential.cancel("The session disconnected");
                revoke_security_commands_for_owner(&worker_credential.inner.owner);
            } else if !worker_credential.is_cancelled() {
                let _ = worker_credential.cancel("The security command exceeded its deadline");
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
                    let _ = credential.cancel("The session disconnected");
                    revoke_security_commands_for_owner(&credential.inner.owner);
                } else if !credential.is_cancelled() {
                    let _ = credential.cancel("The security command exceeded the deadline");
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
            SecurityCommandOutcome::Failed(format!(
                "The security command blocking task terminated abnormally: {join_err}"
            ))
        }
        Err(_) => {
            let _ = credential.cancel("The security command timed out");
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
