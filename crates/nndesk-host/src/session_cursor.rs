// 共用宿主光标 runner 绑定、确认切屏与平台应用态命令协调。
// @author kongweiguang

/// 确认切屏等待目标帧期间，旧主屏绑定禁止一切新的控制面发布。
fn primary_switch_pending(state: &CursorRegistryState, display_id: u16) -> bool {
    state.primary_display_id == Some(display_id) && state.pending_display_switch.is_some()
}

#[derive(Clone, Copy)]
enum CaptureDecision {
    Wait,
    Reconcile,
    Send(CursorCaptureMode),
}

/// 仅在 revision 不回退时更新平台应用态；runner 替换由生成代次单独隔离。
fn update_applied(stream: &mut CursorStreamState, revision: u64, mode: CursorCaptureMode) {
    if revision >= stream.applied_revision {
        stream.applied_revision = revision;
        stream.applied_mode = mode;
    }
}

impl HostCursorRegistry {
    /// 为尚未提交的重建请求计算目标形态，失败时不写入任何请求状态。
    pub(crate) fn plan_capture_mode_for(
        &self,
        display_id: u16,
        requested_mode: CursorMode,
    ) -> CursorCaptureMode {
        let state = self.lock();
        let Some(stream) = Self::stream_ref(&state, display_id) else {
            return CursorCaptureMode::Excluded;
        };
        stream
            .coordinator
            .plan_capture_mode(requested_mode, state.privacy_active)
            .capture_mode
    }

    /// 只读判断全局 Profile 是否会改变任一流，供热重配事务在成功前保持旧状态。
    pub(crate) fn requested_mode_changed(&self, requested_mode: CursorMode) -> bool {
        let state = self.lock();
        state
            .primary
            .as_ref()
            .is_some_and(|stream| stream.requested_mode != requested_mode)
            || state
                .displays
                .values()
                .any(|stream| stream.requested_mode != requested_mode)
    }

    /// 返回平台最近确认的真实形态，供编码器重建保持实际采集配置。
    pub(crate) fn actual_capture_mode(&self, display_id: u16) -> CursorCaptureMode {
        let state = self.lock();
        Self::stream_ref(&state, display_id)
            .map_or(CursorCaptureMode::Excluded, |stream| stream.applied_mode)
    }

    /// 为绕过控制包装层的直接订阅补齐默认流；已有 Profile 绑定绝不被默认值覆盖。
    pub(crate) fn ensure_subordinate_display(&self, display_id: u16) {
        let mut state = self.lock();
        if state.primary_display_id == Some(display_id)
            || Self::stream_ref(&state, display_id).is_some()
        {
            return;
        }
        state.next_binding_generation = state.next_binding_generation.saturating_add(1).max(1);
        let binding_generation = state.next_binding_generation;
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation,
            },
            CursorMode::default(),
            "",
            state.view_only,
            state.peer_supported,
            state.privacy_active,
        );
        state.displays.insert(display_id, stream);
        if state.desired_policy_revision > 0 {
            state.pending_capture_reconcile = true;
            self.reconcile_notify.notify_one();
        }
    }

    /// 读取 Map 权威条目时核对同一 Move 不变身份，避免重复挂载重置已呈现状态。
    pub(crate) fn runner_binding_matches(
        &self,
        display_id: u16,
        generation: u64,
        identity: u64,
    ) -> bool {
        let state = self.lock();
        Self::stream_ref(&state, display_id).is_some_and(|stream| {
            stream.runner_generation == generation && stream.runner_identity == identity
        })
    }

    /// 主副屏共用显式 generation 挂载；同身份同代次仅用于确认切屏，禁止身份回退。
    pub(crate) fn attach_runner_with_generation(
        &self,
        display_id: u16,
        generation: u64,
        snapshot: CursorRunnerSnapshot,
    ) -> bool {
        let mut state = self.lock();
        let Some(current) = Self::stream_ref(&state, display_id) else {
            return false;
        };
        if current.pending_initial_presentation.is_some() {
            return false;
        }
        if generation == 0
            || generation < current.runner_generation
            || (generation == current.runner_generation
                && current.runner_identity != snapshot.identity)
        {
            return false;
        }
        if generation == current.runner_generation {
            return true;
        }
        let forwarded = current
            .publication
            .presentations
            .iter()
            .filter(|pending| {
                pending.wire_frame_seq.is_some() || pending.wire_runner_frame_seq.is_some()
            })
            .count();
        if forwarded >= MAX_PENDING_PRESENTATIONS {
            return false;
        }
        self.install_runner_locked(&mut state, display_id, generation, snapshot);
        self.changed.notify_one();
        true
    }

    /// 原子替换邮箱和 Feed，并只在主屏 generation 被取代时清除待切屏状态。
    fn install_runner_locked(
        &self,
        state: &mut CursorRegistryState,
        display_id: u16,
        generation: u64,
        snapshot: CursorRunnerSnapshot,
    ) {
        let installs_primary = state.primary_display_id == Some(display_id);
        let desired_policy_revision = state.desired_policy_revision;
        let supersedes_primary = installs_primary
            && Self::stream_ref(state, display_id)
                .is_some_and(|stream| stream.runner_generation != generation);
        let boundary = snapshot.boundary_feed.latest();
        let privacy_active = state.privacy_active;
        let Some(stream) = Self::stream_mut(state, display_id) else {
            return;
        };
        // 旧代次的 prepared_wire_* 属于尚未提交的预留，必须先退役，否则永久阻塞新代次帧。
        Self::retire_uncommitted_preparation_locked(stream);
        stream.reconciled_policy_revision = 0;
        stream.applied_revision = snapshot.applied_revision;
        stream.applied_mode = snapshot.applied_mode;
        stream.in_flight = None;
        stream.presented = boundary;
        stream.presented_requested_mode = stream.requested_mode;
        stream.presented_privacy_active = privacy_active;
        stream.presented_wire_frame_seq = 0;
        stream.mailbox = Some(Arc::clone(&snapshot.mailbox));
        stream.boundary_feed = Some(snapshot.boundary_feed.clone());
        stream.runner_identity = snapshot.identity;
        stream.runner_generation = generation;
        stream.last_observation = None;
        stream.cached_shape = None;
        // 仅丢弃尚未转发的非线缆请求；已进入传输的边界必须跨 runner 替换继续出版。
        stream
            .publication
            .presentations
            .retain(|pending| {
                pending.wire_frame_seq.is_some() || pending.wire_runner_frame_seq.is_some()
            });
        if installs_primary {
            // 每一次主屏（含同屏替换）安装都推进策略代次并重新武装，避免旧期望清除后漏审新实例。
            state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
            state.pending_capture_reconcile = true;
            self.reconcile_notify.notify_one();
        } else if desired_policy_revision > 0 {
            state.pending_capture_reconcile = true;
            self.reconcile_notify.notify_one();
        }
        stage_initial_publication_locked(state, display_id, generation, boundary);
        if supersedes_primary {
            state.pending_display_switch = None;
        }
    }

    /// 确认捕获身份后暂存新绑定；真正安装等待携带该 display_id 的编码帧进入传输。
    pub(crate) fn prepare_primary_display_switch(
        &self,
        display_id: u16,
        backend_label: &str,
        generation: u64,
        snapshot: CursorRunnerSnapshot,
    ) -> bool {
        let mut state = self.lock();
        let Some(primary) = state.primary.as_ref() else {
            return false;
        };
        if primary.runner_generation != generation || primary.runner_identity != snapshot.identity {
            return false;
        }
        let previous_backend = primary.backend_label.clone();
        state.next_binding_generation = state.next_binding_generation.saturating_add(1).max(1);
        let binding_generation = state.next_binding_generation;
        state.pending_display_switch = Some(PendingDisplaySwitch {
            display_id,
            backend_label: if backend_label.is_empty() {
                previous_backend
            } else {
                backend_label.to_owned()
            },
            binding_generation,
            runner_generation: generation,
            snapshot,
        });
        self.changed.notify_one();
        true
    }

    /// 视频帧进入传输前拒绝过期 generation；确认切屏目标帧则允许安装新绑定。
    pub(crate) fn accepts_video_frame(&self, display_id: u16, generation: u64) -> bool {
        let state = self.lock();
        if let Some(pending) = state.pending_display_switch.as_ref() {
            if display_id == pending.display_id {
                return pending.runner_generation == generation;
            }
            if state.primary_display_id == Some(display_id) {
                return false;
            }
            // 无关副屏不得被主屏待切屏栅栏阻挡，继续校验自己的绑定代次。
        }
        Self::stream_ref(&state, display_id)
            .is_some_and(|stream| stream.runner_generation == generation && generation != 0)
    }

    /// 周期恢复以真实采集显示器为期望目标，检查待切目标或已安装路由是否偏离。
    pub(crate) fn primary_cursor_route_needs_recovery(&self, target_display_id: u16) -> bool {
        let state = self.lock();
        match state.pending_display_switch.as_ref() {
            Some(pending) => pending.display_id != target_display_id,
            None => state
                .primary_display_id
                .is_some_and(|display_id| display_id != target_display_id),
        }
    }

    /// 在确认切屏的真实编码帧上安装新 Scope，并复用同一 runner 的 Move不变身份。
    fn install_display_switch_locked(
        &self,
        state: &mut CursorRegistryState,
        display_id: u16,
        generation: u64,
        runner_frame_seq: u64,
    ) -> bool {
        if state.primary.as_ref().is_some_and(|stream| {
            stream
                .publication
                .presentations
                .iter()
                .any(|pending| {
                    pending.wire_frame_seq.is_some() || pending.wire_runner_frame_seq.is_some()
                })
        }) {
            return false;
        }
        let Some(pending) = state.pending_display_switch.as_ref() else {
            return false;
        };
        if pending.display_id != display_id
            || pending.runner_generation != generation
            || runner_frame_seq == 0
        {
            return false;
        }
        let Some(pending) = state.pending_display_switch.take() else {
            return false;
        };
        let Some(previous) = state.primary.as_ref() else {
            return false;
        };
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation: pending.binding_generation,
            },
            previous.requested_mode,
            &pending.backend_label,
            state.view_only,
            state.peer_supported,
            state.privacy_active,
        );
        state.primary_display_id = Some(display_id);
        state.primary = Some(stream);
        self.install_runner_locked(state, display_id, generation, pending.snapshot);
        if let Some(stream) = Self::stream_mut(state, display_id)
            && let Some(presentation) = stream.publication.presentations.back_mut()
        {
            presentation.first_runner_frame_seq =
                presentation.first_runner_frame_seq.max(runner_frame_seq);
        }
        true
    }

    /// 比较最新请求与平台已应用态并串行化在途命令；不得用最后呈现值短路。
    fn begin_capture_command(
        state: &mut CursorRegistryState,
        display_id: u16,
        generation: u64,
        applied: (u64, CursorCaptureMode),
    ) -> CaptureDecision {
        if primary_switch_pending(state, display_id) {
            state.pending_capture_reconcile = true;
            return CaptureDecision::Wait;
        }
        let privacy_active = state.privacy_active;
        let desired_policy_revision = state.desired_policy_revision;
        let Some(stream) = Self::stream_mut(state, display_id) else {
            return CaptureDecision::Wait;
        };
        if stream.runner_generation != generation {
            return CaptureDecision::Wait;
        }
        update_applied(stream, applied.0, applied.1);
        if stream.in_flight.is_some() {
            return CaptureDecision::Wait;
        }
        let desired = stream
            .coordinator
            .plan_capture_mode(stream.requested_mode, privacy_active)
            .capture_mode;
        if stream.reconciled_policy_revision >= desired_policy_revision
            || desired == stream.applied_mode
        {
            stage_requested_publication_locked(state, display_id);
            return CaptureDecision::Reconcile;
        }
        stream.in_flight = Some(InFlightCommand {
            target_mode: desired,
        });
        CaptureDecision::Send(desired)
    }

    /// 命令完成后刷新平台应用态；失败只保留最后呈现，等待恢复确认和全新边界。
    fn complete_capture_command(
        state: &mut CursorRegistryState,
        display_id: u16,
        generation: u64,
        applied: (u64, CursorCaptureMode),
        succeeded: bool,
    ) {
        let Some(stream) = Self::stream_mut(state, display_id) else {
            return;
        };
        if stream.runner_generation != generation {
            return;
        }
        let command = stream.in_flight.take();
        update_applied(stream, applied.0, applied.1);
        if succeeded {
            return;
        }
        if let Some(command) = command {
            tracing::warn!(
                target = ?command.target_mode,
                applied = ?applied.1,
                "The cursor capture command was not confirmed as applied; keeping the last presentation and waiting for a fresh boundary"
            );
        }
        // 命令失败只能清理尚未绑定线缆帧的请求；已编码边界必须留待容量恢复后发布。
        if stream.publication.presentations.iter().any(|pending| {
            pending.wire_frame_seq.is_some() || pending.wire_runner_frame_seq.is_some()
        }) {
            return;
        }
        if stream.presented_wire_frame_seq == 0 {
            stream.publication.presentations.clear();
            let boundary = CursorCaptureBoundary {
                revision: stream.applied_revision,
                capture_mode: stream.applied_mode,
                first_runner_frame_seq: stream.presented.first_runner_frame_seq.max(1),
            };
            stage_initial_publication_locked(state, display_id, generation, boundary);
        } else {
            stream.publication.presentations.clear();
        }
    }

    /// 迟到能力变更后强制重发最后呈现和完整快照，饱和时保留耐久状态。
    pub(crate) fn set_peer_supports_cursor_presentation(
        &self,
        supported: bool,
    ) -> Vec<ControlMessage> {
        let mut messages = Vec::new();
        let mut state = self.lock();
        state.peer_supported = supported;
        let ids: Vec<u16> = state
            .primary_display_id
            .into_iter()
            .chain(state.displays.keys().copied())
            .collect();
        for display_id in ids {
            if primary_switch_pending(&state, display_id) {
                continue;
            }
            let Some(stream) = Self::stream_mut(&mut state, display_id) else {
                continue;
            };
            stream
                .coordinator
                .set_peer_supports_cursor_presentation(supported);
            stage_reannounce_locked(&mut state, display_id);
            let _ = flush_publication_locked(&mut state, display_id, &mut messages);
        }
        drop(state);
        self.changed.notify_one();
        messages
    }

    /// Profile 回滚后强制重发所有保留 runner 的最后呈现，epoch 只增不减。
    pub(crate) fn reannounce_all(&self) -> Vec<ControlMessage> {
        let mut messages = Vec::new();
        let mut state = self.lock();
        let ids: Vec<u16> = state
            .primary_display_id
            .into_iter()
            .chain(state.displays.keys().copied())
            .collect();
        for display_id in ids {
            if !primary_switch_pending(&state, display_id) {
                stage_reannounce_locked(&mut state, display_id);
                let _ = flush_publication_locked(&mut state, display_id, &mut messages);
            }
        }
        drop(state);
        self.changed.notify_one();
        messages
    }

    /// 退订只删除副屏状态；主屏确认切屏由专用边界路径处理。
    pub(crate) fn remove_display(&self, display_id: u16) {
        let mut state = self.lock();
        state.displays.remove(&display_id);
        refresh_pending_capture_reconcile_locked(&mut state);
        drop(state);
        self.changed.notify_one();
    }
}
