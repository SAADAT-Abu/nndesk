//! 连接级 ABR 与独立编码器生命周期。
//! @author kongweiguang

use super::*;

impl Session {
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

    /// 先回收旧槽再建新流，防止同一窗口并存两个采集器或向旧槽继续排队。
    pub(super) fn sync(&mut self) {
        self.runners.retain(|slot, runner| {
            if self
                .session
                .catalog()
                .any(|item| item.stream_slot == Some(*slot))
            {
                return true;
            }
            if let Err(error) = runner.shutdown() {
                tracing::error!(%error,"回收窗口流失败");
            }
            self.start.peer.release_display(*slot);
            false
        });
        for item in self.session.catalog() {
            let Some(slot) = item.stream_slot else {
                continue;
            };
            let id = item.window_id;
            let generation = item.generation;
            let mut config = self.start.config.clone();
            (config.bitrate_kbps, config.target_fps) =
                self.session
                    .budget(id, config.bitrate_kbps, config.target_fps);
            (config.width, config.height) = self.session.surface(item);
            if let Some(runner) = self.runners.get(&slot) {
                runner.reconfigure(config);
                continue;
            }
            let Some((window, adapter)) = self.discovery.windows.get(&id) else {
                continue;
            };
            let peer = self.start.peer.clone();
            let events = self.events.clone();
            let cancel = self.start.cancel.clone();
            let codec = self.start.record.negotiated.selected_codec;
            let cpu = self.cpu.contains(&id);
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
                    peer.try_enqueue_video_frame_owned(frame.header, frame.payload, false)
                        .is_ok()
                }),
                status: Box::new(move |status| {
                    let _ = events.send(Event::Media(id, slot, generation, status));
                }),
                allowed: Box::new(move || !cancel.is_cancelled() && desktop().is_ok()),
            };
            match WindowMediaRunner::spawn(spec) {
                Ok(runner) => {
                    self.runners.insert(slot, runner);
                }
                Err(error) => {
                    tracing::warn!(%error,"启动窗口流失败");
                    let _ = self
                        .events
                        .send(Event::Media(id, slot, generation, Status::Failed));
                }
            }
        }
    }
}
