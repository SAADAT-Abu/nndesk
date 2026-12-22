// 宿主光标模式控制桥接与切屏后延迟重放围栏。
// @author kongweiguang

/// 媒体层 ScreenCaptureKit 不确定结果标记；该瞬时错误允许退避重试。
const SCK_CURSOR_CONFIG_INDETERMINATE_MARKER: &str = "The ScreenCaptureKit cursor config result is uncertain";

/// 仅超时、媒体瞬时错误与 SCK 不确定结果值得重试；权限或 Portal 永久拒绝不得空转。
pub(crate) fn is_retryable_cursor_capture_error(error: &AppError) -> bool {
    match error {
        AppError::Timeout(_) | AppError::Media(_) => true,
        AppError::InvalidState(message) => {
            message.contains(SCK_CURSOR_CONFIG_INDETERMINATE_MARKER)
        }
        _ => false,
    }
}

impl CursorModeController for HostCursorCommandHandle {
    /// 短锁快照后的独立命令句柄直接驱动真实采集线程，不借用任何宿主互斥锁。
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError> {
        self.set_cursor_capture_mode(mode)
    }

    /// 读取采集线程已确认形态，保持与运行器相同的平台应用态语义。
    fn applied_state(&self) -> (u64, CursorCaptureMode) {
        self.applied_cursor_capture_state()
    }
}

/// 仅按真实挂载运行器的流重算待重放；未挂载的临时项永不阻塞会话收敛。
fn refresh_pending_capture_reconcile_locked(state: &mut CursorRegistryState) {
    let desired = state.desired_policy_revision;
    let live = |stream: &CursorStreamState| {
        stream.runner_identity != 0 && stream.reconciled_policy_revision < desired
    };
    let primary_live = state.primary.as_ref().filter(|stream| stream.runner_identity != 0);
    let converged = primary_live
        .is_none_or(|stream| stream.reconciled_policy_revision >= desired)
        && !state.displays.values().any(live);
    if converged && state.pending_display_switch.is_none() {
        state.pending_capture_reconcile = false;
    }
}

/// 副屏订阅事务守卫；只有真实挂载成功才解除，失败/取消时只回收未挂载临时项。
pub(crate) struct ProvisionalCursorGuard {
    registry: HostCursorRegistry,
    display_id: u16,
    committed: bool,
}

impl ProvisionalCursorGuard {
    /// 为即将执行的副屏预登记建立失败回滚边界。
    pub(crate) fn new(registry: HostCursorRegistry, display_id: u16) -> Self {
        Self {
            registry,
            display_id,
            committed: false,
        }
    }

    /// 订阅已提交且成功挂载运行器后确认事务。
    pub(crate) fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for ProvisionalCursorGuard {
    /// 未提交的任务退出时回收仍无真实运行器身份的临时登记。
    fn drop(&mut self) {
        if !self.committed {
            self.registry.remove_provisional_display(self.display_id);
        }
    }
}

/// 单次捕获策略应用结果；仅 Applied 且代次仍最新时才允许确认消费。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureReconcileOutcome {
    Applied { policy_revision: u64 },
    Deferred,
    Failed,
}

impl CursorModeController for HostMediaRunner {
    /// 委托媒体线程执行命令，并读取 Move 不变的平台确认状态。
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError> {
        self.set_cursor_capture_mode(mode)
    }

    /// 读取平台已应用的 revision 和形态，供快速反转比较而非最后呈现值。
    fn applied_state(&self) -> (u64, CursorCaptureMode) {
        self.applied_cursor_capture_state()
    }
}

impl HostCursorRegistry {
    /// 返回权威物理隐私状态，供监视线程与注册表状态比较而非维护第二份真相。
    pub(crate) fn privacy_active(&self) -> bool {
        self.lock().privacy_active
    }

    /// 延迟捕获重放是否仍未完成；仅真实匹配的运行器执行后才会清除。
    pub(crate) fn has_pending_capture_reconcile(&self) -> bool {
        self.lock().pending_capture_reconcile
    }

    /// 仅供事务回滚：只移除尚未挂载真实运行器的临时副屏，不触碰活绑定。
    pub(crate) fn remove_provisional_display(&self, display_id: u16) {
        let mut state = self.lock();
        let removable = state
            .displays
            .get(&display_id)
            .is_some_and(|stream| stream.runner_identity == 0);
        if removable {
            state.displays.remove(&display_id);
            refresh_pending_capture_reconcile_locked(&mut state);
            drop(state);
            self.changed.notify_one();
        }
    }

    /// 拓扑裁剪无条件清理不再活跃的副屏表项，同时不触碰主屏与仍活跃的临时项。
    pub(crate) fn prune_displays_not_in(&self, active_ids: &HashSet<u16>) {
        let mut state = self.lock();
        let before = state.displays.len();
        state.displays.retain(|display_id, _| active_ids.contains(display_id));
        if state.displays.len() != before {
            refresh_pending_capture_reconcile_locked(&mut state);
            drop(state);
            self.changed.notify_one();
        }
    }

    /// 以实际运行器 ID 与注册绑定双重校验后执行唯一主屏重放入口；
    /// 错配的退役实例不得接收命令，匹配实例处理后才清除待重放标记。
    pub(crate) fn reconcile_primary_capture_with(
        &self,
        display_id: u16,
        generation: u64,
        runner_identity: u64,
        runner: &dyn CursorModeController,
    ) -> bool {
        if !self.has_pending_capture_reconcile()
            || !self
                .runner_binding_matches(display_id, generation, runner_identity)
        {
            return false;
        }
        let (_, outcome) = self.apply_runner_cursor_mode(display_id, generation, runner);
        self.clear_pending_capture_reconcile_after(display_id, generation, runner_identity, outcome)
    }

    /// 在一次锁内核对应用结果、策略代次、运行器 binding 与切屏待办，全部匹配才消费重放标记。
    pub(crate) fn clear_pending_capture_reconcile_after(
        &self,
        display_id: u16,
        generation: u64,
        runner_identity: u64,
        outcome: CaptureReconcileOutcome,
    ) -> bool {
        let CaptureReconcileOutcome::Applied { policy_revision } = outcome else {
            return false;
        };
        let mut state = self.lock();
        if !state.pending_capture_reconcile
            || state.pending_display_switch.is_some()
            || state.desired_policy_revision != policy_revision
        {
            return false;
        }
        let matches = Self::stream_mut(&mut state, display_id).is_some_and(|stream| {
            if stream.runner_generation != generation || stream.runner_identity != runner_identity {
                return false;
            }
            stream.reconciled_policy_revision =
                stream.reconciled_policy_revision.max(policy_revision);
            true
        });
        if matches {
            refresh_pending_capture_reconcile_locked(&mut state);
        }
        matches
    }
}

impl HostCursorRegistry {
    /// 串行执行有界命令；成功（含后端确认的降级回退）或永久拒绝按当前策略代次结算，
    /// 仅瞬时错误保持待重试，且只有命令在途期间出现新策略代次才继续纠正。
    pub(crate) fn apply_runner_cursor_mode(
        &self,
        display_id: u16,
        generation: u64,
        runner: &dyn CursorModeController,
    ) -> (Vec<ControlMessage>, CaptureReconcileOutcome) {
        let mut outcome = CaptureReconcileOutcome::Failed;
        for _ in 0..8 {
            let (decision, policy_revision) = {
                let mut state = self.lock();
                let policy_revision = state.desired_policy_revision;
                let decision = Self::begin_capture_command(
                    &mut state,
                    display_id,
                    generation,
                    runner.applied_state(),
                );
                (decision, policy_revision)
            };
            match decision {
                CaptureDecision::Wait => {
                    outcome = CaptureReconcileOutcome::Deferred;
                    break;
                }
                CaptureDecision::Reconcile => {
                    outcome = CaptureReconcileOutcome::Applied { policy_revision };
                    break;
                }
                CaptureDecision::Send(mode) => match runner.set_mode(mode) {
                    Ok(actual) => {
                        let (observed_revision, observed_mode) = runner.applied_state();
                        // Ok(actual) 是后端权威结果；即使与请求不同也记录为真实已应用回退。
                        let applied = if observed_mode == actual {
                            (observed_revision, actual)
                        } else {
                            (observed_revision.saturating_add(1), actual)
                        };
                        let current_revision = {
                            let mut state = self.lock();
                            Self::complete_capture_command(
                                &mut state,
                                display_id,
                                generation,
                                applied,
                                true,
                            );
                            state.desired_policy_revision
                        };
                        self.changed.notify_one();
                        if current_revision == policy_revision {
                            outcome = CaptureReconcileOutcome::Applied { policy_revision };
                            break;
                        }
                    }
                    Err(error) if is_retryable_cursor_capture_error(&error) => {
                        let applied = runner.applied_state();
                        let mut state = self.lock();
                        Self::complete_capture_command(
                            &mut state,
                            display_id,
                            generation,
                            applied,
                            false,
                        );
                        drop(state);
                        self.changed.notify_one();
                        outcome = CaptureReconcileOutcome::Failed;
                        break;
                    }
                    Err(error) => {
                        // 永久拒绝保留当前已确认呈现，但清空在途并在本策略代次结算以免空转。
                        tracing::warn!(
                            display_id,
                            error = %error,
                            "The cursor capture backend permanently refuses runtime hot switching; keeping the current presentation and settling the policy generation"
                        );
                        let applied = runner.applied_state();
                        let mut state = self.lock();
                        Self::complete_capture_command(
                            &mut state,
                            display_id,
                            generation,
                            applied,
                            true,
                        );
                        drop(state);
                        self.changed.notify_one();
                        outcome = CaptureReconcileOutcome::Applied { policy_revision };
                        break;
                    }
                },
            }
        }
        (Vec::new(), outcome)
    }
}

/// 所有宿主共用的隐私同步与捕获策略重试循环；启动首拍即同步权威隐私状态，
/// 待重放标记失败时按有界指数退避自动重试，并可被新策略事件或取消立即唤醒。
pub(crate) async fn run_capture_reconciliation_worker<P, R>(
    cursor: HostCursorRegistry,
    privacy_active: P,
    reconcile: R,
    cancel: CancellationToken,
    initial_backoff: Duration,
) where
    P: Fn() -> bool + Send + 'static,
    R: Fn() + Send + Sync + 'static,
{
    let initial = initial_backoff.max(Duration::from_millis(1));
    let reconcile = Arc::new(reconcile);
    let max_backoff = Duration::from_secs(1);
    let mut backoff = initial;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let observed = privacy_active();
        if observed != cursor.privacy_active() {
            let _ = cursor.set_privacy_active(observed);
        }
        if cursor.has_pending_capture_reconcile() {
            // 同步模式切换可能阻塞在平台锁上，必须移出 Tokio 工作线程并保持最多一次在途。
            let action = Arc::clone(&reconcile);
            let blocking = tokio::task::spawn_blocking(move || action());
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = blocking => {},
            }
        }
        let wait = if cursor.has_pending_capture_reconcile() {
            let current = backoff;
            backoff = backoff.saturating_mul(2).min(max_backoff);
            current
        } else {
            backoff = initial;
            initial
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = cursor.reconcile_notify.notified() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}
