//! Dedicated high priority controller decode pipeline thread (`ViewerMediaRunner`):
//! receives encoded frames without blocking through a bounded `crossbeam-channel`, driving
//! `VideoDecoder` to write into the depth=1 `AtomicLatestFrameSlot`;
//! decode errors, inbound full-queue drops, orphan P frames returning `Ok(None)` after a flush or a
//! failed cross-codec switch immediately trigger `on_idr_needed` to request recovery,
//! it nudges self-healing every `500ms` until an IDR keyframe is really decoded, and >=3
//! consecutive errors hot rebuild the decoder in place automatically.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{FrameFlags, compute_frame_delay_ms};
use tracing::warn;

use crate::{
    codec::{DecoderFactory, annex_b::ParameterSetCache},
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{
        HighResTimerGuard, elevate_current_thread_priority, join_with_deadline,
        viewer_codec_switch::{
            CodecSwitchOutcome, CodecSwitchTracker, SharedCodecSwitchState, ViewerCommand,
            ViewerDecodeRuntime, coalesce_pending_viewer_commands,
        },
        viewer_recovery::ViewerIdrRecoveryState,
    },
};

/// Threshold (>=3) of consecutive decode errors that triggers a hot in-place decoder rebuild.
pub const DECODER_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// Interval (500ms) of automatically nudging `on_idr_needed` once the decode thread enters the
/// `awaiting_idr` wait state.
pub const VIEWER_IDR_STALL_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Decoupled notification callback for when the decoder needs the remote to resend an IDR keyframe
/// (or renegotiate) immediately.
pub type ViewerIdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// Signature of the decoder in-place rebuild closure: takes `(codec, prefer_hardware)` and returns
/// a brand-new decoder instance.
pub type DecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn VideoDecoder>, AppError> + Send>;

/// Controller decode pipeline runtime statistics snapshot (including the per-frame encode+decode
/// microsecond time, for the HUD to compute `ms frm.`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub decoder_rebuilds: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_encode_time_us: u32,
    pub last_decode_time_us: u32,
    /// The codec standard of the actual decoder at the most recent successful decode.
    pub active_codec: Option<VideoCodecKind>,
    /// Whether the current actual decoder runs on the hardware accelerated path.
    pub decoder_hardware: bool,
    /// Chroma subsampling confirmed by the most recent successfully decoded frame.
    pub active_chroma: Option<ChromaSubsampling>,
    /// Bit depth confirmed by the most recent successfully decoded frame (Bit10 for HDR10).
    pub active_color_depth: Option<ColorDepth>,
    /// The actual codec standard of the currently installed decode thread (possibly updated before
    /// the first successful decode).
    pub decoder_codec: Option<VideoCodecKind>,
    /// The hardware decode preference installed when the current runner started/rebuilt, for the
    /// control plane to check whether a preference switch really reached this decoder.
    pub prefer_hardware: bool,
}

impl ViewerMediaStats {
    /// Computes the most recent frame's end-to-end encode+decode processing time `ms frm.`
    /// (milliseconds).
    pub fn frame_delay_ms(&self) -> f32 {
        compute_frame_delay_ms(self.last_encode_time_us, self.last_decode_time_us)
    }
}

pub(crate) struct SharedViewerCounters {
    pub(crate) decoded_frames: AtomicU64,
    pub(crate) decode_errors: AtomicU64,
    pub(crate) decoder_rebuilds: AtomicU64,
    pub(crate) dropped_input_packets: AtomicU64,
    pub(crate) overwritten_decoded_frames: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) last_decode_time_us: AtomicU32,
    /// 0 = not decoded, 1 = H.264, 2 = HEVC, 3 = AV1.
    pub(crate) active_codec: AtomicU32,
    /// The currently installed decoder type (for control plane rebuild decisions, so it is not
    /// confused with the most recently decoded frame).
    pub(crate) installed_codec: AtomicU32,
    pub(crate) decoder_hardware: AtomicBool,
    /// 0 = unknown, 1 = 4:2:0, 2 = 4:4:4.
    pub(crate) active_chroma: AtomicU32,
    pub(crate) active_hdr10: AtomicBool,
    pub(crate) prefer_hardware: AtomicBool,
}

impl SharedViewerCounters {
    /// Creates the zero-initialized set of lock-free controller decode statistics counters.
    fn new(prefer_hardware: bool) -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            decoder_rebuilds: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            last_decode_time_us: AtomicU32::new(0),
            active_codec: AtomicU32::new(0),
            installed_codec: AtomicU32::new(0),
            decoder_hardware: AtomicBool::new(false),
            active_chroma: AtomicU32::new(0),
            active_hdr10: AtomicBool::new(false),
            prefer_hardware: AtomicBool::new(prefer_hardware),
        }
    }

    /// Maps the codec standard to a single atomic code, for lock-free cross-thread reads.
    fn codec_to_u32(codec: VideoCodecKind) -> u32 {
        match codec {
            VideoCodecKind::H264 => 1,
            VideoCodecKind::Hevc => 2,
            VideoCodecKind::Av1 => 3,
        }
    }

    fn u32_to_codec(value: u32) -> Option<VideoCodecKind> {
        match value {
            1 => Some(VideoCodecKind::H264),
            2 => Some(VideoCodecKind::Hevc),
            3 => Some(VideoCodecKind::Av1),
            _ => None,
        }
    }

    /// Records the encoder and frame header color truth after a frame actually decoded
    /// successfully.
    pub(crate) fn record_decoded_format(
        &self,
        codec: VideoCodecKind,
        decoder_hardware: bool,
        is_chroma_444: bool,
        is_hdr10: bool,
    ) {
        self.active_codec
            .store(Self::codec_to_u32(codec), Ordering::Release);
        self.decoder_hardware
            .store(decoder_hardware, Ordering::Release);
        self.active_chroma
            .store(if is_chroma_444 { 2 } else { 1 }, Ordering::Release);
        self.active_hdr10.store(is_hdr10, Ordering::Release);
    }

    /// Records the encoder type currently installed on the decode thread, for the control plane to
    /// decide whether the decoder needs rebuilding,
    /// avoiding tearing down a data plane that already finished switching based only on the codec
    /// of the most recently decoded frame.
    pub(crate) fn record_installed_codec(&self, codec: Option<VideoCodecKind>) {
        self.installed_codec
            .store(codec.map_or(0, Self::codec_to_u32), Ordering::Release);
    }

    /// Samples a lock-free controller statistics snapshot at the current moment.
    fn snapshot(&self) -> ViewerMediaStats {
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            decoder_rebuilds: self.decoder_rebuilds.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
            active_codec: Self::u32_to_codec(self.active_codec.load(Ordering::Acquire)),
            decoder_codec: Self::u32_to_codec(self.installed_codec.load(Ordering::Acquire)),
            decoder_hardware: self.decoder_hardware.load(Ordering::Acquire),
            prefer_hardware: self.prefer_hardware.load(Ordering::Acquire),
            active_chroma: match self.active_chroma.load(Ordering::Acquire) {
                1 => Some(ChromaSubsampling::Yuv420),
                2 => Some(ChromaSubsampling::Yuv444),
                _ => None,
            },
            active_color_depth: Self::u32_to_codec(self.active_codec.load(Ordering::Acquire)).map(
                |_| {
                    if self.active_hdr10.load(Ordering::Acquire) {
                        ColorDepth::Bit10
                    } else {
                        ColorDepth::Bit8
                    }
                },
            ),
        }
    }
}

/// Controller dedicated decode OS thread runner.
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    input_drop_flag: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    codec_switch_state: Arc<SharedCodecSwitchState>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// Starts the high priority decode OS thread; after >=3 consecutive decode failures it hot
    /// rebuilds the decoder in place through `DecoderFactory::create` by default.
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// Starts the high priority decode thread with a custom in-place rebuild factory.
    pub fn spawn_with_rebuilder(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let initial_prefer_hardware = decoder.is_hardware();
        Self::spawn_internal(
            Some(decoder),
            initial_prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
        )
    }

    /// Starts a lazily started decode thread with no initial decoder: the decoder is created by the
    /// actual codec standard once the first valid video packet arrives.
    /// Design: when the initial negotiation is HEVC but the local HEVC decoder is unavailable, it
    /// can still wait for H.264 frames after the host degrades instead of disconnecting.
    pub fn spawn_lazy(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_lazy_with_rebuilder(
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// Starts a lazily started decode thread with no initial decoder and a custom rebuild factory.
    pub fn spawn_lazy_with_rebuilder(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(
            None,
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
        )
    }

    /// Unified decode thread startup: allows deferring decoder creation until the first matching
    /// video packet arrives.
    fn spawn_internal(
        decoder: Option<Box<dyn VideoDecoder>>,
        initial_prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::<DecodedFrame>::new());
        let needs_idr = Arc::new(AtomicBool::new(false));
        let input_drop_flag = Arc::new(AtomicBool::new(false));
        let on_idr_needed = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new(initial_prefer_hardware));
        counters.record_installed_codec(decoder.as_ref().map(|decoder| decoder.kind()));
        let codec_switch_state = Arc::new(SharedCodecSwitchState::new());

        let ctx = ViewerLoopContext {
            input_rx,
            input_drop_flag: Arc::clone(&input_drop_flag),
            stop_flag: Arc::clone(&stop_flag),
            runtime: ViewerDecodeRuntime {
                decoder,
                initial_prefer_hardware,
                rebuilder,
                latest_slot: Arc::clone(&latest_slot),
                needs_idr: Arc::clone(&needs_idr),
                on_idr_needed: Arc::clone(&on_idr_needed),
                recycle_pool,
                counters: Arc::clone(&counters),
                codec_switch_state: Arc::clone(&codec_switch_state),
                param_cache: ParameterSetCache::new(),
                idr_guard: ViewerIdrRecoveryState::default(),
                switch_tracker: CodecSwitchTracker::default(),
                consecutive_errors: 0,
                consecutive_none_packets: 0,
                consecutive_none_idrs: 0,
                consecutive_hw_rebuilds: 0,
            },
        };
        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                run_viewer_loop(ctx);
            })
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to start the controller decode thread: {err}"
                ))
            })?;

        Ok(Self {
            input_tx,
            latest_slot,
            needs_idr,
            input_drop_flag,
            on_idr_needed,
            stop_flag,
            counters,
            codec_switch_state,
            join_handle: Some(join_handle),
        })
    }

    /// Registers or updates the notification callback for when decoding needs an IDR; if it was
    /// already waiting for an IDR before binding, it fires once immediately.
    pub fn set_on_idr_needed(&self, callback: ViewerIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        if let Ok(mut guard) = self.on_idr_needed.lock() {
            *guard = Some(callback);
        }
        if self.needs_idr.load(Ordering::Acquire) {
            immediate();
        }
    }

    /// Atomically consumes one "IDR urgently needed / renegotiation self-healing" signal reported
    /// by the decode thread.
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// Queries whether it is currently in the explicit blocking recovery state because a
    /// cross-codec hot switch failed (returning the blocked target codec type).
    pub fn failed_codec_switch(&self) -> Option<VideoCodecKind> {
        self.codec_switch_state.blocked_codec()
    }

    /// Returns the cumulative count of cross-codec switch failures.
    pub fn codec_switch_failures(&self) -> u64 {
        self.codec_switch_state.failure_count()
    }

    /// Delivers one compressed packet to the decode thread without blocking; when the queue is full
    /// it counts a drop and sets the IDR recovery flag.
    pub fn try_submit_encoded(&self, packet: EncodedFrame) -> bool {
        match self.input_tx.try_send(ViewerCommand::Packet(packet)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters
                    .dropped_input_packets
                    .fetch_add(1, Ordering::Relaxed);
                self.input_drop_flag.store(true, Ordering::Release);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Tells the decoder to clear its internal reference frame cache and the latest-frame slot.
    pub fn request_flush(&self) {
        let _ = self.latest_slot.clear();
        let _ = self.input_tx.try_send(ViewerCommand::Flush);
    }

    /// Returns a reference to the shared depth=1 latest decoded frame slot.
    pub fn latest_frame_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedFrame>> {
        Arc::clone(&self.latest_slot)
    }

    /// Returns the current decode statistics snapshot.
    pub fn stats(&self) -> ViewerMediaStats {
        self.counters.snapshot()
    }

    /// Returns the latest frame's real end-to-end encode+decode processing time `ms frm.`
    /// (milliseconds).
    pub fn last_frame_delay_ms(&self) -> f32 {
        self.stats().frame_delay_ms()
    }

    /// Gracefully stops the decode thread within the given `ShutdownDeadline` and reclaims the
    /// hardware decoder.
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    /// Sends the shutdown signal to the decode worker thread and waits for it to join within the
    /// deadline budget.
    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-viewer-media")
    }
}

impl Drop for ViewerMediaRunner {
    /// Drop fallback: makes sure the controller decode thread is closed within a bounded timeout
    /// even when `shutdown` was not called explicitly.
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

struct ViewerLoopContext {
    input_rx: Receiver<ViewerCommand>,
    input_drop_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    runtime: ViewerDecodeRuntime,
}

/// Main event loop of the controller dedicated decode worker thread: merges queue catch-up, blocks
/// heterogeneous codec packets, and drives the decode and IDR self-healing closed loop.
fn run_viewer_loop(ctx: ViewerLoopContext) {
    let ViewerLoopContext {
        input_rx,
        input_drop_flag,
        stop_flag,
        mut runtime,
    } = ctx;

    let mut pending_cmds: VecDeque<ViewerCommand> = VecDeque::with_capacity(16);

    while !stop_flag.load(Ordering::Acquire) {
        if input_drop_flag.swap(false, Ordering::AcqRel) {
            runtime.idr_guard.mark_idr_needed(
                &runtime.needs_idr,
                &runtime.on_idr_needed,
                Instant::now(),
            );
        }
        while let Ok(cmd) = input_rx.try_recv() {
            pending_cmds.push_back(cmd);
        }
        if pending_cmds.is_empty() {
            match input_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => {
                    pending_cmds.push_back(cmd);
                    while let Ok(more) = input_rx.try_recv() {
                        pending_cmds.push_back(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    runtime.idr_guard.poll_periodic_retry(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        coalesce_pending_viewer_commands(&mut pending_cmds);
        let Some(next_cmd) = pending_cmds.pop_front() else {
            continue;
        };
        match next_cmd {
            ViewerCommand::Stop => break,
            ViewerCommand::Flush => runtime.handle_flush(),
            ViewerCommand::Packet(packet) => {
                let pkt_codec = match packet.header.codec_kind() {
                    Ok(kind) => kind,
                    Err(err) => {
                        runtime
                            .counters
                            .decode_errors
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            frame_seq = packet.header.frame_seq,
                            "丢弃未知编码类型帧：{err}"
                        );
                        runtime.idr_guard.mark_idr_needed(
                            &runtime.needs_idr,
                            &runtime.on_idr_needed,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let header_is_key = packet
                    .header
                    .frame_flags()
                    .is_ok_and(FrameFlags::is_key_frame);

                if matches!(
                    runtime.ensure_matching_decoder(pkt_codec, header_is_key),
                    CodecSwitchOutcome::BlockedForeignPacket
                ) {
                    continue;
                }

                let au_summary = runtime
                    .param_cache
                    .inspect_and_update(pkt_codec, &packet.payload);
                let pkt_is_idr = au_summary.has_idr || header_is_key;
                if pkt_is_idr {
                    runtime.idr_guard.saw_idr_since_reset = true;
                    runtime.idr_guard.orphan_none_streak = 0;
                }

                let decode_result = if let Some(pool) = &runtime.recycle_pool {
                    let mut pooled = pool.acquire_reusable_len(0);
                    runtime
                        .decoder
                        .as_mut()
                        .expect("解码器已确保匹配")
                        .decode_into(&packet, pooled.as_vec_mut())
                } else {
                    runtime
                        .decoder
                        .as_mut()
                        .expect("解码器已确保匹配")
                        .decode(&packet)
                };
                if let Some(reason) =
                    runtime.evaluate_decode_result(decode_result, &packet, pkt_is_idr)
                {
                    runtime.clear_streaks();
                    runtime.rebuild_same_codec_on_fault(reason, pkt_codec, &packet, pkt_is_idr);
                }
                if runtime
                    .decoder
                    .as_mut()
                    .is_some_and(|decoder| decoder.take_idr_request())
                {
                    runtime.idr_guard.mark_idr_needed(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                }
                runtime.idr_guard.poll_periodic_retry(
                    &runtime.needs_idr,
                    &runtime.on_idr_needed,
                    Instant::now(),
                );
            }
        }
    }
    runtime.latest_slot.close();
}
