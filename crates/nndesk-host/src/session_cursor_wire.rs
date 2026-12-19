// 共用宿主光标线缆帧的 FIFO 预留、失败回收与成功提交。
// @author kongweiguang

/// 单帧准备结果：拒绝与可随发布器容量恢复重试必须区分，避免无效帧无限等待。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrepareWireFrame {
    Ready,
    RetryCapacity,
    Reject,
}

/// 旧主屏仍有已转发边界时先同步刷新，只有发布器实满才允许目标帧等待容量恢复。
fn prepare_display_switch_frame_locked(
    state: &mut CursorRegistryState,
    display_id: u16,
    generation: u64,
    runner_frame_seq: u64,
) -> PrepareWireFrame {
    let Some(pending) = state.pending_display_switch.as_ref() else {
        return PrepareWireFrame::Reject;
    };
    if pending.display_id != display_id
        || pending.runner_generation != generation
        || runner_frame_seq == 0
    {
        return PrepareWireFrame::Reject;
    }
    let Some(previous) = state.primary_display_id else {
        return PrepareWireFrame::Reject;
    };
    let forwarded = |state: &CursorRegistryState| {
        HostCursorRegistry::stream_ref(state, previous).is_some_and(|stream| {
            stream.publication.presentations.iter().any(|presentation| {
                presentation.wire_frame_seq.is_some()
                    || presentation.wire_runner_frame_seq.is_some()
            })
        })
    };
    if state.publisher.is_none() {
        return if forwarded(state) {
            PrepareWireFrame::Reject
        } else {
            PrepareWireFrame::Ready
        };
    }
    let mut messages = Vec::new();
    let flush = flush_publication_locked(state, previous, &mut messages);
    if !forwarded(state) {
        return PrepareWireFrame::Ready;
    }
    if flush == FlushOutcome::Backpressured {
        PrepareWireFrame::RetryCapacity
    } else {
        PrepareWireFrame::Reject
    }
}

/// 在状态锁内为普通帧预留边界；先非破坏性核对容量，再原子排空并暂存本帧边界，
/// 失败或取消时归还暂存项，确保同一迁移的下一真实转发帧仍能附着边界。
fn prepare_wire_frame_locked(
    state: &mut CursorRegistryState,
    display_id: u16,
    generation: u64,
    runner_frame_seq: u64,
) -> PrepareWireFrame {
    if state
        .pending_display_switch
        .as_ref()
        .is_some_and(|pending| pending.display_id == display_id)
    {
        return prepare_display_switch_frame_locked(
            state,
            display_id,
            generation,
            runner_frame_seq,
        );
    }
    {
        let Some(stream) = HostCursorRegistry::stream_ref(state, display_id) else {
            return PrepareWireFrame::Reject;
        };
        if generation == 0
            || stream.runner_generation != generation
            || stream.prepared_wire_frame_seq.is_some()
        {
            return PrepareWireFrame::Reject;
        }
    }
    if let Some(stream) = HostCursorRegistry::stream_mut(state, display_id) {
        promote_pending_initial_locked(stream);
    }
    let (feed, remaining, boundaries) = {
        let Some(stream) = HostCursorRegistry::stream_ref(state, display_id) else {
            return PrepareWireFrame::Reject;
        };
        let reserved_initial = usize::from(stream.pending_initial_presentation.is_some());
        let remaining = MAX_PENDING_PRESENTATIONS
            .saturating_sub(stream.publication.presentations.len() + reserved_initial);
        let Some(feed) = stream.boundary_feed.clone() else {
            let Some(stream) = HostCursorRegistry::stream_mut(state, display_id) else {
                return PrepareWireFrame::Reject;
            };
            stream.prepared_wire_frame_seq = Some(runner_frame_seq);
            stream.prepared_wire_generation = generation;
            stream.prepared_wire_boundaries.clear();
            return PrepareWireFrame::Ready;
        };
        let peeked = feed.peek_up_to(runner_frame_seq);
        if peeked.len() > remaining {
            return PrepareWireFrame::Reject;
        }
        (feed, remaining, peeked)
    };
    let drained = feed.drain_up_to(runner_frame_seq);
    if drained.len() > remaining {
        feed.requeue_front(drained);
        return PrepareWireFrame::Reject;
    }
    debug_assert_eq!(drained, boundaries);
    let staged = {
        let Some(stream) = HostCursorRegistry::stream_mut(state, display_id) else {
            feed.requeue_front(drained);
            return PrepareWireFrame::Reject;
        };
        let start = stream.publication.presentations.len();
        let mut staged = true;
        for boundary in &drained {
            if !stage_boundary_locked(
                state,
                display_id,
                generation,
                *boundary,
                runner_frame_seq,
            ) {
                staged = false;
                break;
            }
        }
        if staged {
            let Some(stream) = HostCursorRegistry::stream_mut(state, display_id) else {
                return PrepareWireFrame::Reject;
            };
            stream.prepared_wire_frame_seq = Some(runner_frame_seq);
            stream.prepared_wire_generation = generation;
            stream.prepared_wire_boundaries = drained;
        } else {
            if let Some(stream) = HostCursorRegistry::stream_mut(state, display_id) {
                stream.publication.presentations.truncate(start);
            }
            feed.requeue_front(drained);
        }
        staged
    };
    if staged {
        PrepareWireFrame::Ready
    } else {
        PrepareWireFrame::Reject
    }
}

/// 判断一个待呈现项是否归属于当前准备转发的 runner 帧；
/// 同时覆盖首个运行器的 initial 呈现与后续显式边界/请求项。
pub(crate) fn is_presentation_eligible_for_prepared_frame(
    pending: &PendingPresentation,
    runner_frame_seq: u64,
) -> bool {
    pending.wire_frame_seq.is_none()
        && (pending.wire_runner_frame_seq == Some(runner_frame_seq)
            || (pending.wire_runner_frame_seq.is_none()
                && runner_frame_seq >= pending.first_runner_frame_seq))
}

/// 旧代次已成功传输的预留回调晚于新代次安装时，按线缆序号插回耐久 FIFO 并冲刷。
fn commit_superseded_preparation_locked(
    state: &mut CursorRegistryState,
    display_id: u16,
    generation: u64,
    runner_frame_seq: u64,
    wire_frame_seq: u64,
    messages: &mut Vec<ControlMessage>,
) -> Option<bool> {
    let index = {
        let stream = HostCursorRegistry::stream_ref(state, display_id)?;
        stream.superseded_preparations.iter().position(|reservation| {
            reservation.runner_generation == generation
                && reservation.runner_frame_seq == runner_frame_seq
        })?
    };
    {
        let stream = HostCursorRegistry::stream_mut(state, display_id)?;
        let mut reservation = stream.superseded_preparations.remove(index);
        for pending in &mut reservation.presentations {
            pending.wire_frame_seq = Some(wire_frame_seq);
        }
        let insert_at = stream
            .publication
            .presentations
            .iter()
            .position(|pending| match pending.wire_frame_seq {
                Some(seq) => seq > wire_frame_seq,
                None => true,
            })
            .unwrap_or(stream.publication.presentations.len());
        for (offset, pending) in reservation.presentations.into_iter().enumerate() {
            stream
                .publication
                .presentations
                .insert(insert_at + offset, pending);
        }
    }
    Some(flush_publication_locked(state, display_id, messages) == FlushOutcome::Backpressured)
}

impl HostCursorRegistry {
    /// 视频转发前预留 FIFO 槽位；确认切屏的目标帧在发布器饱和时阻塞等待容量
    /// 回收（有界两秒），不提前转发未绑定新 Scope 的视频，也不丢弃当前帧。
    pub(crate) fn prepare_wire_frame(
        &self,
        display_id: u16,
        generation: u64,
        runner_frame_seq: u64,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (outcome, publisher, observed) = {
                let mut state = self.lock();
                let wants_switch = state
                    .pending_display_switch
                    .as_ref()
                    .is_some_and(|pending| pending.display_id == display_id);
                // 在持有状态锁并尝试冲刷前捕获代次；回收方必须先冲刷再递增代次，
                // 因此本次失败后等待到的通知一定对应状态已推进的事件。
                let publisher = wants_switch.then(|| state.publisher.clone()).flatten();
                let observed = publisher.as_ref().map(CursorPublisher::capacity_epoch);
                let outcome = prepare_wire_frame_locked(
                    &mut state,
                    display_id,
                    generation,
                    runner_frame_seq,
                );
                (outcome, publisher, observed)
            };
            match outcome {
                PrepareWireFrame::Ready => return true,
                PrepareWireFrame::Reject => return false,
                PrepareWireFrame::RetryCapacity => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return false;
                    };
                    let (Some(publisher), Some(observed)) = (publisher, observed) else {
                        return false;
                    };
                    if !publisher.wait_for_capacity_blocking(remaining, observed) {
                        return false;
                    }
                }
            }
        }
    }

    /// 发布器回收槽位时冲刷所有流的耐久队列；独立于被切屏取消的旧屏泵，
    /// 确保旧主屏边界先进入 FIFO，再允许目标屏帧与 cursor 泵安装。
    pub(crate) fn flush_capacity_recovery(state: &Arc<Mutex<CursorRegistryState>>) {
        let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
        if state.publisher.is_none() {
            return;
        }
        let mut displays = Vec::new();
        if let Some(primary) = state.primary_display_id {
            displays.push(primary);
        }
        displays.extend(state.displays.keys().copied());
        let mut messages = Vec::new();
        for display_id in displays {
            messages.clear();
            let _ = flush_publication_locked(&mut state, display_id, &mut messages);
        }
    }

    /// 传输失败或主动丢帧时只回收本帧新增项，之前已转发帧的边界保持原顺序。
    pub(crate) fn cancel_wire_frame(
        &self,
        display_id: u16,
        generation: u64,
        runner_frame_seq: u64,
    ) {
        let mut state = self.lock();
        let mut requeue = None;
        let mut removed_superseded = false;
        let Some(stream) = Self::stream_mut(&mut state, display_id) else {
            return;
        };
        if stream.runner_generation == generation
            && stream.prepared_wire_generation == generation
            && stream.prepared_wire_frame_seq == Some(runner_frame_seq)
        {
            stream.publication.presentations.retain(|pending| {
                pending.runner_generation != generation
                    || pending.wire_runner_frame_seq != Some(runner_frame_seq)
                    || pending.wire_frame_seq.is_some()
            });
            stream.prepared_wire_frame_seq = None;
            stream.prepared_wire_generation = 0;
            let drained = std::mem::take(&mut stream.prepared_wire_boundaries);
            requeue = Some((stream.boundary_feed.clone(), drained));
        } else if let Some(index) = stream
            .superseded_preparations
            .iter()
            .position(|reservation| {
                reservation.runner_generation == generation
                    && reservation.runner_frame_seq == runner_frame_seq
            })
        {
            // 已被替换代次的失败/抑制帧只丢弃自身未提交项，不触碰新代次活动预留。
            stream.superseded_preparations.remove(index);
            removed_superseded = true;
        } else {
            return;
        }
        drop(state);
        let requeued = requeue.is_some();
        if let Some((feed, drained)) = requeue
            && let Some(feed) = feed
        {
            feed.requeue_front(drained);
        }
        if requeued || removed_superseded {
            self.changed.notify_one();
        }
    }

    /// 传输成功后写入最终线缆序号并按 FIFO 出版；普通帧必须先完成预留。
    pub(crate) fn on_wire_frame(
        &self,
        display_id: u16,
        generation: u64,
        runner_frame_seq: u64,
        wire_frame_seq: u64,
    ) -> CursorWireOutcome {
        let mut outcome = CursorWireOutcome::default();
        let mut state = self.lock();
        if state.pending_display_switch.is_some() {
            // 旧 Scope 的已转发边界必须先于新 Scope 出版；饱和时保留待切屏状态重试。
            let previous = state.primary_display_id.filter(|previous| {
                Self::stream_ref(&state, *previous).is_some_and(|stream| {
                    stream
                        .publication
                        .presentations
                        .iter()
                        .any(|pending| {
                            pending.wire_frame_seq.is_some()
                                || pending.wire_runner_frame_seq.is_some()
                        })
                })
            });
            if let Some(previous) = previous {
                let flush =
                    flush_publication_locked(&mut state, previous, &mut outcome.messages);
                outcome.backpressured |= flush == FlushOutcome::Backpressured;
            }
            outcome.display_switched = self.install_display_switch_locked(
                &mut state,
                display_id,
                generation,
                runner_frame_seq,
            );
        }
        if outcome.display_switched {
            // 标记保留到真实匹配的新运行器执行重放后才清除，避免首帧早于 runner 槽发布而丢失。
            outcome.needs_capture_reconcile = state.pending_capture_reconcile;
            // 新流的 initial 已包含最新真实边界；排空旧 Feed，避免同一迁移重复出版。
            if let Some(stream) = Self::stream_mut(&mut state, display_id) {
                let _ = stream
                    .boundary_feed
                    .as_ref()
                    .map(|feed| feed.drain_up_to(runner_frame_seq));
            }
        } else {
            let prepared = Self::stream_ref(&state, display_id).is_some_and(|stream| {
                stream.prepared_wire_generation == generation
                    && stream.prepared_wire_frame_seq == Some(runner_frame_seq)
            });
            if !prepared {
                if let Some(backpressured) = commit_superseded_preparation_locked(
                    &mut state,
                    display_id,
                    generation,
                    runner_frame_seq,
                    wire_frame_seq,
                    &mut outcome.messages,
                ) {
                    outcome.backpressured |= backpressured;
                    drop(state);
                    self.changed.notify_one();
                    return outcome;
                }
                outcome.backpressured = true;
                drop(state);
                self.changed.notify_one();
                return outcome;
            }
        }
        if let Some(stream) = Self::stream_mut(&mut state, display_id) {
            let matches_frame = |pending: &PendingPresentation| {
                pending.runner_generation == generation
                    && is_presentation_eligible_for_prepared_frame(pending, runner_frame_seq)
            };
            for pending in &mut stream.publication.presentations {
                if matches_frame(pending) {
                    pending.wire_frame_seq = Some(wire_frame_seq);
                }
            }
            if let Some(initial) = stream.pending_initial_presentation.as_mut()
                && matches_frame(initial)
            {
                initial.wire_frame_seq = Some(wire_frame_seq);
            }
            if stream.prepared_wire_generation == generation
                && stream.prepared_wire_frame_seq == Some(runner_frame_seq)
            {
                stream.prepared_wire_frame_seq = None;
                stream.prepared_wire_generation = 0;
                stream.prepared_wire_boundaries.clear();
            }
        }
        let had_pending = Self::stream_ref(&state, display_id).is_some_and(|stream| {
            !stream.publication.presentations.is_empty()
                || stream.publication.needs_forced_snapshot
        });
        let flush = flush_publication_locked(&mut state, display_id, &mut outcome.messages);
        outcome.backpressured |= flush == FlushOutcome::Backpressured;
        drop(state);
        if had_pending || outcome.display_switched || outcome.backpressured {
            self.changed.notify_one();
        }
        if outcome.display_switched && outcome.needs_capture_reconcile {
            self.reconcile_notify.notify_one();
        }
        outcome
    }
}
