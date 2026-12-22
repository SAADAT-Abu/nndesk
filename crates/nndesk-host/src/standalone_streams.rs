//! 连接级 ABR 与独立编码器生命周期。

use super::*;

/// 真实视频发送成功后才重置瞬时故障预算的连续计数。
pub(super) const CAPTURE_SUCCESS_STREAK_RESET_THRESHOLD: u32 = 30;

/// 按窗口实例和视频代次计数；媒体终止事件只有清零入口，不能伪造成成功帧。
#[derive(Default)]
pub(super) struct CaptureSuccess {
    streaks: BTreeMap<(u64, u64), u32>,
}

impl CaptureSuccess {
    /// 记录一条当前绑定的真实发送成功帧；达到阈值后返回一次重置信号并重新计数。
    pub(super) fn on_frame(&mut self, window_id: u64, generation: u64) -> bool {
        let streak = self.streaks.entry((window_id, generation)).or_insert(0);
        *streak = streak.saturating_add(1);
        if *streak < CAPTURE_SUCCESS_STREAK_RESET_THRESHOLD {
            return false;
        }
        self.streaks.remove(&(window_id, generation));
        true
    }

    /// 任何故障立即清除该窗口全部代次的成功连续计数。
    pub(super) fn on_fault(&mut self, window_id: u64) {
        self.streaks.retain(|(id, _), _| *id != window_id);
    }
}

/// 下一次媒体重建的attempts与退避；达到上限后返回无延迟的稳定阻塞。
pub(super) fn next_media_retry(attempts: u8) -> (u8, Option<Duration>) {
    let can_retry = window_media_retry_allowed(&Status::Failed, attempts);
    let next = attempts.saturating_add(1);
    let delay = can_retry.then(|| Duration::from_secs(u64::from(attempts + 1).min(2)));
    (next, delay)
}

/// Closed 重扫后的明确处置，区分窗口消失、有界重建和重试耗尽。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosedRecovery {
    Remove,
    Rebuild {
        attempts: u8,
        delay: Option<Duration>,
    },
}

/// 只根据本轮新鲜存活事实和已有尝试次数制定 Closed 恢复计划。
pub(super) fn plan_closed_recovery(alive: bool, attempts: u8) -> ClosedRecovery {
    if !alive {
        return ClosedRecovery::Remove;
    }
    let (attempts, delay) = next_media_retry(attempts);
    ClosedRecovery::Rebuild { attempts, delay }
}

impl Session {
    /// 将本轮 Closed 重扫结果落到重试账本；消失窗口不留任何后续任务。
    pub(super) fn apply_closed_recovery(&mut self, live: &HashSet<u64>) {
        for id in std::mem::take(&mut self.closed_pending) {
            match plan_closed_recovery(
                live.contains(&id),
                self.retry_attempts.get(&id).copied().unwrap_or(0),
            ) {
                ClosedRecovery::Remove => {
                    self.retry.remove(&id);
                    self.retry_attempts.remove(&id);
                    self.cpu.remove(&id);
                    self.capture_success.on_fault(id);
                }
                ClosedRecovery::Rebuild { attempts, delay } => {
                    self.retry_attempts.insert(id, attempts);
                    if let Some(delay) = delay {
                        self.retry.insert(id, Instant::now() + delay);
                    } else {
                        self.retry.remove(&id);
                    }
                }
            }
        }
    }

    /// 立即退休指定槽位，旧 Runner 绝不会在恢复后被重新配置继续使用。
    fn retire_runner(&mut self, slot: u16) {
        let Some(mut runner) = self.runners.remove(&slot) else {
            return;
        };
        if let Err(error) = runner.shutdown() {
            tracing::error!(%error, "Failed to retire the window stream");
        }
        self.start.peer.release_display(slot);
    }

    /// 桌面屏障建立后统一回收全部 Runner，且不创建替代实例。
    pub(super) fn retire_all_runners(&mut self) {
        for (slot, mut runner) in std::mem::take(&mut self.runners) {
            if let Err(error) = runner.shutdown() {
                tracing::error!(%error, "The desktop block failed to reclaim the window stream");
            }
            self.start.peer.release_display(slot);
        }
    }

    /// 终止型媒体事件先退休旧绑定和成功计数，再进入暂停或有界重建流程。
    pub(super) fn retire_media_runner(&mut self, window_id: u64, slot: u16, generation: u64) {
        if self.session.bound(window_id, slot, generation).is_some()
            || self.runners.contains_key(&slot)
        {
            self.retire_runner(slot);
        }
        self.capture_success.on_fault(window_id);
    }

    /// 交互桌面捕获故障使用有界退避；锁屏和安全桌面不进入此入口，不消耗重试额度。
    pub(super) fn schedule_media_retry(&mut self, window_id: u64) {
        let attempts = self.retry_attempts.get(&window_id).copied().unwrap_or(0);
        let (next, delay) = next_media_retry(attempts);
        self.retry_attempts.insert(window_id, next);
        if let Some(delay) = delay {
            self.retry.insert(window_id, Instant::now() + delay);
        } else {
            self.retry.remove(&window_id);
            tracing::warn!(
                window_id,
                attempts = next,
                max_retries = MAX_WINDOW_MEDIA_RETRIES,
                "Window capture rebuild retries reached the limit; entering a stable blocked state waiting for explicit recovery"
            );
        }
    }

    /// 只接受当前绑定的真实视频发送成功事件，旧代次迟到回调不能重置故障预算。
    pub(super) fn capture_frame_success(&mut self, window_id: u64, slot: u16, generation: u64) {
        if self.session.bound(window_id, slot, generation).is_none() {
            return;
        }
        if self.capture_success.on_frame(window_id, generation) {
            self.retry_attempts.remove(&window_id);
            self.cpu.remove(&window_id);
        }
    }

    /// 单条链路只采样一次；每次预算变化按实际活跃数量分配。
    pub(super) fn budget(&mut self) {
        let (sample, activity) = self
            .start
            .peer
            .sample_abr_inputs(self.runners.values().all(WindowMediaRunner::idle));
        let decision = self.abr.observe_with_activity(&sample, activity);
        self.start.config.bitrate_kbps = decision.recommended_bitrate_kbps;
        self.start.config.target_fps = decision
            .recommended_fps
            .min(self.start.record.negotiated.target_fps);
        self.start
            .peer
            .set_video_target_bitrate_kbps(self.start.config.bitrate_kbps);
        if decision.should_request_idr {
            for runner in self.runners.values() {
                runner.request_idr();
            }
        }
        self.sync();
    }

    /// 回收失效槽并创建新流；任何路径都先尊重实时桌面屏障，已退出 Runner 绝不重配置。
    pub(super) fn sync(&mut self) {
        // Runner 创建前复核真实桌面，媒体事件、输入暂停和定时扫描共用同一屏障。
        self.reconcile_desktop_blocks(desktop());
        if self.desktop_barrier.is_some() {
            self.retire_all_runners();
            return;
        }
        self.runners.retain(|slot, runner| {
            if self
                .session
                .catalog()
                .any(|item| item.stream_slot == Some(*slot))
            {
                return true;
            }
            if let Err(error) = runner.shutdown() {
                tracing::error!(%error,"Failed to reclaim the window stream");
            }
            self.start.peer.release_display(*slot);
            false
        });
        let catalog: Vec<_> = self.session.catalog().cloned().collect();
        for item in catalog {
            let Some(slot) = item.stream_slot else {
                continue;
            };
            let id = item.window_id;
            let generation = item.generation;
            let mut config = self.start.config.clone();
            (config.bitrate_kbps, config.target_fps) =
                self.session
                    .budget(id, config.bitrate_kbps, config.target_fps);
            (config.width, config.height) = self.session.surface(&item);
            if self
                .runners
                .get(&slot)
                .is_some_and(|runner| !runner.is_finished())
            {
                if let Some(runner) = self.runners.get(&slot) {
                    runner.reconfigure(config);
                }
                continue;
            }
            // 槽位仍被已退出 Runner 占用时先退休，绝不对死线程 reconfigure 后跳过重建。
            if self.runners.contains_key(&slot) {
                self.retire_runner(slot);
            }
            let Some((window, adapter)) = self.discovery.windows.get(&id) else {
                continue;
            };
            let peer = self.start.peer.clone();
            let frame_events = self.events.clone();
            let status_events = self.events.clone();
            let cancel = self.start.cancel.clone();
            let codec = self.start.record.negotiated.selected_codec;
            let cpu = self.cpu.contains(&id);
            // 创建前再次读取实时桌面；中途锁屏时停止本轮并回收已经创建的实例。
            if let Err(reason) = desktop() {
                self.desktop_barrier = Some(reason);
                break;
            }
            let spec = WindowMediaSpec {
                discovery: adapter.clone(),
                target: WindowCaptureTarget {
                    token: window.token.clone(),
                    include_owned_popups: true,
                },
                slot,
                config,
                codec,
                // CPU 回退是一次性降级决策：后续重建不得再次尝试已知失败的硬件候选。
                hardware: self.start.hardware && !cpu,
                vram: self.start.vram && !cpu,
                h264_profile_hint: nndesk_application::resolve_h264_profile_hint(
                    &self.start.record.peer_capabilities,
                ),
                peer_supported_codecs: self.start.record.peer_capabilities.supported_codecs.clone(),
                encoder_override: None,
                send: Box::new(move |frame| {
                    let sent = peer
                        .try_enqueue_video_frame_owned(frame.header, frame.payload, false)
                        .is_ok();
                    if sent {
                        let _ = frame_events.send(Event::Frame(id, slot, generation));
                    }
                    sent
                }),
                status: Box::new(move |status| {
                    let _ = status_events.send(Event::Media(id, slot, generation, status));
                }),
                allowed: Box::new(move || !cancel.is_cancelled() && desktop().is_ok()),
            };
            match WindowMediaRunner::spawn(spec) {
                Ok(runner) => {
                    self.runners.insert(slot, runner);
                }
                Err(error) => {
                    tracing::warn!(%error,"Failed to start the window stream");
                    let _ = self
                        .events
                        .send(Event::Media(id, slot, generation, Status::Failed));
                }
            }
        }
        if self.desktop_barrier.is_some() {
            self.retire_all_runners();
        }
    }
}
