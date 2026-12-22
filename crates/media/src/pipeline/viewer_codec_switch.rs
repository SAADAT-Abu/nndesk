//! Controller decode thread helper module for cross-codec switch protection, the explicit error
//! recovery state machine, queue catch-up merging and same-protocol in-place rebuilds.
//!
//! Design: fixes at the root the defect where the old `ViewerMediaRunner` silently swallowed errors
//! when a rebuild failed during a cross-codec switch (such as `H264 -> Hevc`),
//! keeping feeding heterogeneous `Hevc` packets to the old `H264` decoder, causing an endless error
//! loop and a black screen. After a switch fails it enters an explicit blocking recovery state
//! immediately,
//! strictly forbidding sending heterogeneous packets to the old decoder, incrementing the error
//! count in sync and periodically triggering keyframe/renegotiation callbacks until the switch
//! succeeds or the remote switches back to a compatible codec.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Instant,
};

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::FrameFlags;
use tracing::{error, info, warn};

use crate::{
    codec::annex_b::ParameterSetCache,
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{
        DECODER_REBUILD_ERROR_THRESHOLD, VIEWER_IDR_STALL_RETRY_INTERVAL,
        viewer_recovery::{
            DECODER_SILENT_STALL_IDR_THRESHOLD, DECODER_SILENT_STALL_PACKET_THRESHOLD,
            ORPHAN_NONE_STREAK_THRESHOLD, ViewerIdrRecoveryState, prime_rebuilt_decoder,
            publish_decoded_frame, rebuild_hardware_preference_order,
        },
        viewer_runner::{DecoderRebuilder, SharedViewerCounters, ViewerIdrNeededCallback},
    },
};

pub(crate) enum ViewerCommand {
    Packet(EncodedFrame),
    Flush,
    Stop,
}

/// Exposes the current cross-codec switch failure recovery state lock-free across threads
/// (`0 = normal`, `1..=3 = the blocked target codec`).
pub(crate) struct SharedCodecSwitchState {
    blocked_codec: AtomicU8,
    switch_failures: AtomicU64,
}

impl SharedCodecSwitchState {
    /// Creates the cross-thread switch recovery tracking state, starting in the normal unblocked
    /// state.
    pub(crate) fn new() -> Self {
        Self {
            blocked_codec: AtomicU8::new(0),
            switch_failures: AtomicU64::new(0),
        }
    }

    /// Atomically updates the heterogeneous target codec type currently explicitly blocked (`None`
    /// means unblocked).
    pub(crate) fn set_blocked(&self, codec: Option<VideoCodecKind>) {
        let code = match codec {
            None => 0,
            Some(VideoCodecKind::H264) => 1,
            Some(VideoCodecKind::Hevc) => 2,
            Some(VideoCodecKind::Av1) => 3,
        };
        self.blocked_codec.store(code, Ordering::Release);
    }

    /// Records one failed cross-protocol hot switch and marks the target codec as being in the
    /// blocking recovery state.
    pub(crate) fn record_failure(&self, codec: VideoCodecKind) {
        self.switch_failures.fetch_add(1, Ordering::Relaxed);
        self.set_blocked(Some(codec));
    }

    /// Reads the target codec type currently blocked because a cross-protocol switch failed.
    pub(crate) fn blocked_codec(&self) -> Option<VideoCodecKind> {
        match self.blocked_codec.load(Ordering::Acquire) {
            1 => Some(VideoCodecKind::H264),
            2 => Some(VideoCodecKind::Hevc),
            3 => Some(VideoCodecKind::Av1),
            _ => None,
        }
    }

    /// Reads the cumulative count of cross-codec switch failures.
    pub(crate) fn failure_count(&self) -> u64 {
        self.switch_failures.load(Ordering::Relaxed)
    }
}

/// Cross-codec consistency check result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodecSwitchOutcome {
    /// The current decoder fully matches the inbound packet's protocol, so it can be decoded
    /// safely.
    Ready { switched: bool },
    /// A cross-codec switch failure is in the explicit recovery state: the current heterogeneous
    /// packet must be dropped while keeping the renegotiation/keyframe requests going.
    BlockedForeignPacket,
}

/// Decode thread local cross-protocol switch backoff tracker, avoiding reinitializing hardware for
/// every non-keyframe while the switch is failing.
#[derive(Default)]
pub(crate) struct CodecSwitchTracker {
    failed_target: Option<VideoCodecKind>,
    last_attempt_at: Option<Instant>,
}

impl CodecSwitchTracker {
    /// Clears the local switch backoff timer and lifts the cross-thread blocking flag in sync.
    pub(crate) fn reset(&mut self, shared: &SharedCodecSwitchState) {
        self.failed_target = None;
        self.last_attempt_at = None;
        shared.set_blocked(None);
    }
}

/// Merges the decode thread's pending instruction queue, achieving a 0ms catch-up strictly without
/// breaking the P frame reference chain.
pub(crate) fn coalesce_pending_viewer_commands(pending: &mut VecDeque<ViewerCommand>) {
    if pending.len() <= 1 {
        return;
    }
    if pending.iter().any(|cmd| matches!(cmd, ViewerCommand::Stop)) {
        pending.clear();
        pending.push_back(ViewerCommand::Stop);
        return;
    }
    let start_offset = if let Some(last_flush) = pending
        .iter()
        .rposition(|cmd| matches!(cmd, ViewerCommand::Flush))
    {
        if last_flush > 0 {
            pending.drain(..last_flush);
        }
        1usize
    } else {
        0usize
    };
    if let Some(last_idr) = pending
        .iter()
        .enumerate()
        .skip(start_offset)
        .rev()
        .find_map(|(idx, cmd)| match cmd {
            ViewerCommand::Packet(pkt) if (pkt.header.flags & FrameFlags::KEY_FRAME) != 0 => {
                Some(idx)
            }
            _ => None,
        })
        && last_idr > start_offset
    {
        pending.drain(start_offset..last_idr);
    }
}

/// Aggregate of the controller decode thread's runtime mutable context and shared state, removing
/// long parameter lists and keeping state machine transitions cohesive.
pub(crate) struct ViewerDecodeRuntime {
    pub(crate) decoder: Option<Box<dyn VideoDecoder>>,
    pub(crate) initial_prefer_hardware: bool,
    pub(crate) rebuilder: DecoderRebuilder,
    pub(crate) latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    pub(crate) needs_idr: Arc<AtomicBool>,
    pub(crate) on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    pub(crate) recycle_pool: Option<FrameBufferPool>,
    pub(crate) counters: Arc<SharedViewerCounters>,
    pub(crate) codec_switch_state: Arc<SharedCodecSwitchState>,
    pub(crate) param_cache: ParameterSetCache,
    pub(crate) idr_guard: ViewerIdrRecoveryState,
    pub(crate) switch_tracker: CodecSwitchTracker,
    pub(crate) consecutive_errors: u32,
    pub(crate) consecutive_none_packets: u32,
    pub(crate) consecutive_none_idrs: u32,
    pub(crate) consecutive_hw_rebuilds: u32,
}

impl ViewerDecodeRuntime {
    /// Resets the consecutive error and consecutive empty output counts.
    pub(crate) fn clear_streaks(&mut self) {
        self.consecutive_errors = 0;
        self.consecutive_none_packets = 0;
        self.consecutive_none_idrs = 0;
    }

    /// Flushes the decoder, resets the recovery state and returns old buffers in the latest-frame
    /// slot to the reuse pool.
    pub(crate) fn handle_flush(&mut self) {
        self.clear_streaks();
        self.switch_tracker.reset(&self.codec_switch_state);
        self.idr_guard.on_flush(Instant::now());
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.flush();
        }
        if let Some(old) = self.latest_slot.clear()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(old.data);
        }
    }

    /// Checks the inbound packet's `pkt_codec` against the current `decoder.kind()`: if
    /// heterogeneous or no decoder is installed yet, it tries to create/hot switch;
    /// on failure it enters the explicit error recovery state, strictly forbidding heterogeneous
    /// packets from reaching the old decoder.
    pub(crate) fn ensure_matching_decoder(
        &mut self,
        pkt_codec: VideoCodecKind,
        pkt_is_keyframe: bool,
    ) -> CodecSwitchOutcome {
        let now = Instant::now();
        let current_kind = self.decoder.as_ref().map(|decoder| decoder.kind());
        if current_kind == Some(pkt_codec) {
            if self.switch_tracker.failed_target.is_some() {
                info!(
                    ?pkt_codec,
                    "远端已重协商切回当前兼容编解码器，退出跨协议恢复态"
                );
                self.switch_tracker.reset(&self.codec_switch_state);
            }
            return CodecSwitchOutcome::Ready { switched: false };
        }

        let should_attempt = self.switch_tracker.failed_target != Some(pkt_codec)
            || pkt_is_keyframe
            || self.switch_tracker.last_attempt_at.is_none_or(|t| {
                now.saturating_duration_since(t) >= VIEWER_IDR_STALL_RETRY_INTERVAL
            });

        let from_kind = current_kind;
        if should_attempt {
            let first_pref = self
                .decoder
                .as_ref()
                .map_or(self.initial_prefer_hardware, |decoder| {
                    decoder.is_hardware()
                });
            let candidate = (self.rebuilder)(pkt_codec, first_pref)
                .or_else(|_| (self.rebuilder)(pkt_codec, !first_pref))
                .and_then(|built| {
                    if built.kind() == pkt_codec {
                        Ok(built)
                    } else {
                        Err(AppError::Media(format!(
                            "The decoder rebuild returned a mismatched type {:?} != {:?}",
                            built.kind(),
                            pkt_codec
                        )))
                    }
                });
            match candidate {
                Ok(switched) => {
                    info!(
                        from = ?from_kind,
                        to = ?pkt_codec,
                        hardware = switched.is_hardware(),
                        "主控端解码器就绪/跨编解码器热切换成功"
                    );
                    self.decoder = Some(switched);
                    self.counters.record_installed_codec(Some(pkt_codec));
                    self.param_cache.clear();
                    self.idr_guard.saw_idr_since_reset = false;
                    self.idr_guard.orphan_none_streak = 0;
                    self.counters
                        .decoder_rebuilds
                        .fetch_add(1, Ordering::Relaxed);
                    self.switch_tracker.reset(&self.codec_switch_state);
                    self.clear_streaks();
                    self.consecutive_hw_rebuilds = 0;
                    return CodecSwitchOutcome::Ready { switched: true };
                }
                Err(err) => {
                    if self.switch_tracker.failed_target != Some(pkt_codec) {
                        if let Some(decoder) = self.decoder.as_mut() {
                            decoder.flush();
                        }
                        self.param_cache.clear();
                        self.idr_guard.saw_idr_since_reset = false;
                        self.idr_guard.orphan_none_streak = 0;
                    }
                    self.switch_tracker.failed_target = Some(pkt_codec);
                    self.switch_tracker.last_attempt_at = Some(now);
                    self.codec_switch_state.record_failure(pkt_codec);
                    error!(
                        active_decoder = ?from_kind,
                        incoming_codec = ?pkt_codec,
                        "主控端跨编解码器切换失败，已阻断异构包解码并请求重协商/关键帧：{err}"
                    );
                }
            }
        }

        self.counters.decode_errors.fetch_add(1, Ordering::Relaxed);
        self.idr_guard
            .mark_idr_needed(&self.needs_idr, &self.on_idr_needed, now);
        self.idr_guard
            .poll_periodic_retry(&self.needs_idr, &self.on_idr_needed, now);
        CodecSwitchOutcome::BlockedForeignPacket
    }

    /// Closed loop of in-place rebuild and parameter set prewarming when same-protocol consecutive
    /// errors or silent hangs reach the threshold.
    pub(crate) fn rebuild_same_codec_on_fault(
        &mut self,
        reason: &'static str,
        pkt_codec: VideoCodecKind,
        packet: &EncodedFrame,
        pkt_is_idr: bool,
    ) {
        let prefs = rebuild_hardware_preference_order(
            self.decoder
                .as_ref()
                .is_some_and(|decoder| decoder.is_hardware()),
            self.consecutive_hw_rebuilds,
        );
        let rebuilt = (self.rebuilder)(pkt_codec, prefs[0]).or_else(|first_err| {
            if prefs[1] != prefs[0] {
                (self.rebuilder)(pkt_codec, prefs[1])
            } else {
                Err(first_err)
            }
        });
        match rebuilt {
            Ok(new_dec) if new_dec.kind() == pkt_codec => {
                let new_is_hw = new_dec.is_hardware();
                self.decoder = Some(new_dec);
                self.counters.record_installed_codec(Some(pkt_codec));
                self.consecutive_hw_rebuilds = if new_is_hw {
                    self.consecutive_hw_rebuilds.saturating_add(1)
                } else {
                    0
                };
                self.counters
                    .decoder_rebuilds
                    .fetch_add(1, Ordering::Relaxed);
                info!(
                    ?pkt_codec,
                    reason,
                    hardware = new_is_hw,
                    "已完成解码器原地重建并注入缓存参数集"
                );
                if let Some(recovered) = self.decoder.as_mut().and_then(|decoder| {
                    prime_rebuilt_decoder(
                        decoder.as_mut(),
                        pkt_codec,
                        &self.param_cache,
                        packet,
                        pkt_is_idr,
                    )
                }) {
                    self.consecutive_hw_rebuilds = 0;
                    if pkt_is_idr {
                        self.idr_guard.on_idr_decoded(&self.needs_idr);
                    }
                    if let Some(decoder) = self.decoder.as_ref() {
                        let flags = packet.header.frame_flags().unwrap_or_default();
                        self.counters.record_decoded_format(
                            decoder.kind(),
                            decoder.is_hardware(),
                            flags.is_chroma_444(),
                            flags.is_hdr10(),
                        );
                    }
                    publish_decoded_frame(
                        recovered,
                        packet.header.encode_time_us,
                        &self.latest_slot,
                        self.recycle_pool.as_ref(),
                        &self.counters,
                    );
                }
            }
            Ok(_) => {
                warn!("原地重建解码器返回异构编码类型（{reason}），保持原实例并 flush");
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.flush();
                }
            }
            Err(rebuild_err) => {
                warn!("原地重建解码器失败（{reason}），回退 flush 清空 DPB：{rebuild_err}");
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.flush();
                }
            }
        }
    }

    /// Single-frame decode result judgment: publishes the image or counts silent swallowed
    /// packets/errors and decides whether to trigger a same-protocol in-place rebuild.
    pub(crate) fn evaluate_decode_result(
        &mut self,
        decode_result: Result<Option<DecodedFrame>, AppError>,
        packet: &EncodedFrame,
        pkt_is_idr: bool,
    ) -> Option<&'static str> {
        match decode_result {
            Ok(Some(decoded)) => {
                self.clear_streaks();
                self.consecutive_hw_rebuilds = 0;
                self.idr_guard.orphan_none_streak = 0;
                self.idr_guard.post_flush_deadline = None;
                if pkt_is_idr {
                    self.idr_guard.on_idr_decoded(&self.needs_idr);
                }
                if let Some(decoder) = self.decoder.as_ref() {
                    let flags = packet.header.frame_flags().unwrap_or_default();
                    self.counters.record_decoded_format(
                        decoder.kind(),
                        decoder.is_hardware(),
                        flags.is_chroma_444(),
                        flags.is_hdr10(),
                    );
                }
                publish_decoded_frame(
                    decoded,
                    packet.header.encode_time_us,
                    &self.latest_slot,
                    self.recycle_pool.as_ref(),
                    &self.counters,
                );
                None
            }
            Ok(None) => {
                self.consecutive_errors = 0;
                if packet.header.frame_seq > 0 && !packet.payload.is_empty() {
                    if !pkt_is_idr && !self.idr_guard.saw_idr_since_reset {
                        self.idr_guard.orphan_none_streak =
                            self.idr_guard.orphan_none_streak.saturating_add(1);
                        if self.idr_guard.orphan_none_streak >= ORPHAN_NONE_STREAK_THRESHOLD {
                            self.idr_guard.mark_idr_needed(
                                &self.needs_idr,
                                &self.on_idr_needed,
                                Instant::now(),
                            );
                        }
                    } else {
                        self.consecutive_none_packets =
                            self.consecutive_none_packets.saturating_add(1);
                        if pkt_is_idr {
                            self.consecutive_none_idrs =
                                self.consecutive_none_idrs.saturating_add(1);
                        }
                        if self.consecutive_none_idrs >= DECODER_SILENT_STALL_IDR_THRESHOLD
                            || self.consecutive_none_packets
                                >= DECODER_SILENT_STALL_PACKET_THRESHOLD
                        {
                            warn!(
                                none_packets = self.consecutive_none_packets,
                                none_idrs = self.consecutive_none_idrs,
                                frame_seq = packet.header.frame_seq,
                                "主控端解码器连续吞包无输出，触发重建与 IDR 自愈"
                            );
                            self.idr_guard.mark_idr_needed(
                                &self.needs_idr,
                                &self.on_idr_needed,
                                Instant::now(),
                            );
                            return Some("Silent stall reached the threshold");
                        }
                    }
                }
                None
            }
            Err(err) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                self.counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                warn!(
                    errors = self.consecutive_errors,
                    frame_seq = packet.header.frame_seq,
                    "主控端单帧解码失败：{err}"
                );
                self.idr_guard.mark_idr_needed(
                    &self.needs_idr,
                    &self.on_idr_needed,
                    Instant::now(),
                );
                (self.consecutive_errors >= DECODER_REBUILD_ERROR_THRESHOLD)
                    .then_some("Consecutive decode errors reached the threshold")
            }
        }
    }
}
