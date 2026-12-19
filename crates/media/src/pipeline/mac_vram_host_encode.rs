//! macOS 零拷贝单槽最新帧投递邮箱（覆写立即 `CFRelease` 旧 `IOSurface`）与独立 JIT 2ms 异步硬件编码线程循环。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Sender;
use nndesk_application::ports::media::{CapturedFrame, EncodedFrame, EncoderConfig};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, warn};

use crate::{
    codec::{
        mac_vt_enc::MacVtZeroCopyEncoder,
        mac_vt_ffi::{SendCvPixelBuffer, create_pixel_buffer_from_frame},
        mac_vt_policy::{MacZeroCopySubmitAction, decide_mac_zero_copy_submit},
    },
    pipeline::{
        cursor_mailbox::CursorModeControl,
        host_recovery::{EncoderFailureKind, HostEncoderFailure},
        host_runner::HostBudgetGate,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, dispatch_encoded_packet,
        },
    },
};

/// 连续硬件编码错误触发编码会话原地销毁重建的阈值。
const MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 可选跨层发送积压背压采样闭包（返回 `true` 时暂缓取帧编码，让单槽持续刷新为最新画面）。
pub type MacEncodeBackpressureProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// 单槽待编零拷贝帧载体（独占 `+1` `CFRetain`，被新帧替换析构时立即调用 `CFRelease`）。
pub(super) struct PendingZeroCopySlot {
    pub pixel_buffer: SendCvPixelBuffer,
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub encode_budget_gen: u64,
    pub cursor_capture_epoch: u64,
}

/// 采集线程与独立 JIT 编码线程之间的有界单槽邮箱状态。
struct ZeroCopyMailboxInner {
    pending: Option<PendingZeroCopySlot>,
    force_idr: bool,
    pending_reconfig: Option<EncoderConfig>,
    reset_session: bool,
    closed: bool,
}

/// 跨线程共享的单槽最新帧邮箱与可取消条件变量唤醒器。
pub(super) struct ZeroCopyEncodeMailbox {
    mutex: Mutex<ZeroCopyMailboxInner>,
    pub(super) cv: Condvar,
}

impl ZeroCopyEncodeMailbox {
    /// 创建空单槽编码邮箱。
    pub(super) fn new() -> Self {
        Self {
            mutex: Mutex::new(ZeroCopyMailboxInner {
                pending: None,
                force_idr: false,
                pending_reconfig: None,
                reset_session: false,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// 原子覆写最新待编 `CVPixelBuffer`：若槽内存在尚未送编的旧帧，移出锁外立即析构执行 `CFRelease`。
    pub(super) fn submit_latest(&self, next: PendingZeroCopySlot) {
        let superseded = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.pending.replace(next)
        };
        // 关键内存不变量：在互斥锁外立即释放被覆写的旧帧，瞬时归还 SCK IOSurface 缓冲池槽位。
        drop(superseded);
        self.cv.notify_one();
    }

    /// 将静帧缓存重编任务（可选强制 IDR 或静态保活标记）投递至单槽最新帧邮箱。
    pub(super) fn submit_cached(
        &self,
        cached: &StillZeroCopyCache,
        capture_timestamp_us: u64,
        force_idr: bool,
        is_keepalive: bool,
        encode_budget_gen: u64,
    ) {
        if force_idr {
            self.request_idr();
        }
        self.submit_latest(PendingZeroCopySlot {
            pixel_buffer: cached.pixel_buffer.clone(),
            display_id: cached.display_id,
            capture_timestamp_us,
            is_keepalive,
            encode_budget_gen,
            cursor_capture_epoch: cached.cursor_capture_epoch,
        });
    }

    /// 请求独立编码线程在下一帧强制输出带完整参数集的 IDR 关键帧并立即唤醒可能处于 JIT 等待的线程。
    pub(super) fn request_idr(&self) {
        let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_idr = true;
        drop(guard);
        self.cv.notify_one();
    }

    /// 下发编码器配置热更新（码率/帧率/尺寸）并立即中断任何等待窗口。
    pub(super) fn push_reconfigure(&self, cfg: EncoderConfig) {
        let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_reconfig = Some(cfg);
        drop(guard);
        self.cv.notify_one();
    }

    /// 切屏或 `AccessLost` 时清空尚未送编的旧屏残余帧（立即 `CFRelease`）并通知编码器重置。
    pub(super) fn clear_pending_and_reset(&self) {
        let stale = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            guard.reset_session = true;
            guard.force_idr = true;
            guard.pending.take()
        };
        drop(stale);
        self.cv.notify_one();
    }

    /// 关闭邮箱、立即释放单槽内可能残留的 `CVPixelBuffer` 并唤醒编码线程退出。
    pub(super) fn close_and_drain(&self) {
        let remaining = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.pending.take()
        };
        drop(remaining);
        self.cv.notify_all();
    }
}

/// 单帧静帧重编缓存（覆写时旧 `SendCvPixelBuffer` 自动析构 `CFRelease`）。
pub(super) struct StillZeroCopyCache {
    pub pixel_buffer: SendCvPixelBuffer,
    pub display_id: u16,
    pub cursor_capture_epoch: u64,
}

/// 按当前活跃编解码标准与色度/位深（`420v` / `444v` / `P010`）将首帧兜底快照转换为匹配的 `SendCvPixelBuffer`。
pub(super) fn build_bootstrap_snapshot_buffer(
    snap: &CapturedFrame,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    scratch: &mut Vec<u8>,
) -> Option<SendCvPixelBuffer> {
    let is_hdr10 = codec == VideoCodecKind::Hevc && cfg.color_depth == ColorDepth::Bit10;
    let expect_444 =
        codec == VideoCodecKind::Hevc && !is_hdr10 && cfg.chroma == ChromaSubsampling::Yuv444;
    let cf_pb = create_pixel_buffer_from_frame(snap, is_hdr10, expect_444, scratch).ok()?;
    Some(SendCvPixelBuffer::from_cf_ref(cf_pb))
}

/// 独立 JIT 硬件编码线程启动上下文（避免多参数函数签名，保持状态所有权清晰）。
pub(super) struct MacJitEncodeThreadCtx {
    pub encoder: MacVtZeroCopyEncoder,
    pub mailbox: Arc<ZeroCopyEncodeMailbox>,
    pub encoded_tx: Sender<EncodedFrame>,
    pub stop_flag: Arc<AtomicBool>,
    pub counters: Arc<SharedHostCounters>,
    pub downstream_needs_idr: Arc<AtomicBool>,
    pub encode_disconnected: Arc<AtomicBool>,
    pub backpressure: Option<MacEncodeBackpressureProbe>,
    pub initial_frame_seq: u64,
    pub budget_gate: HostBudgetGate,
    pub cursor_mode: Arc<CursorModeControl>,
    pub encoder_recovery: tokio::sync::watch::Sender<Option<HostEncoderFailure>>,
}

/// 按提交时间戳取出预算代次与 cursor epoch，确保异步回调不会使用回调时刻的新状态错标旧采样。
fn take_submitted_metadata(
    submitted: &mut VecDeque<(u64, u64, u64)>,
    capture_timestamp_us: u64,
) -> Option<(u64, u64)> {
    let index = submitted
        .iter()
        .position(|(timestamp, _, _)| *timestamp == capture_timestamp_us)?;
    submitted
        .remove(index)
        .map(|(_, generation, epoch)| (generation, epoch))
}

/// 独立 JIT 2ms 硬件编码线程主循环：绝不阻塞 SCK 回调，延迟窗口可被新帧、完成或停止信号取消。
/// 异步输出按提交时间戳找回代次，再由 commit_if_generation 原子投递；过期包不推进序号并重新请求 IDR。
pub(super) fn run_mac_jit_encode_thread(mut ctx: MacJitEncodeThreadCtx) {
    let mut frame_seq = ctx.initial_frame_seq;
    let mut pending_idr_reencode = false;
    let mut non_kf_attempts: u8 = 0;
    let mut submitted_generations = VecDeque::new();
    let mut consecutive_errors: u32 = 0;
    let mut local_reset_used = false;
    fn report_persistent(ctx: &MacJitEncodeThreadCtx, errors: u32) {
        let failure = HostEncoderFailure {
            codec: ctx.encoder.kind(),
            consecutive_failures: errors.max(1),
            kind: EncoderFailureKind::EncodeFailed,
        };
        warn!(?failure, "macOS 零拷贝编码器持续失败，上报组合根切换候选");
        let _ = ctx.encoder_recovery.send_replace(Some(failure));
    }

    loop {
        for item in ctx.encoder.drain_completed_outputs() {
            match item {
                Ok(pkt) if !pkt.payload.is_empty() => {
                    let Some((encode_budget_gen, cursor_capture_epoch)) = take_submitted_metadata(
                        &mut submitted_generations,
                        pkt.capture_timestamp_us,
                    ) else {
                        warn!(
                            timestamp_us = pkt.capture_timestamp_us,
                            "macOS 输出缺少编码代次关联，丢弃并重新请求 IDR"
                        );
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    };
                    if cursor_capture_epoch != ctx.cursor_mode.revision() {
                        warn!(
                            timestamp_us = pkt.capture_timestamp_us,
                            cursor_capture_epoch,
                            active_epoch = ctx.cursor_mode.revision(),
                            "macOS 编码回调属于旧 cursor epoch，丢弃并重新请求 IDR"
                        );
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    }
                    if ctx.budget_gate.is_paused()
                        || ctx.budget_gate.generation() != encode_budget_gen
                    {
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    }
                    consecutive_errors = 0;
                    local_reset_used = false;
                    let encoded_tx = ctx.encoded_tx.clone();
                    let counters = Arc::clone(&ctx.counters);
                    let input = PacketDispatchInput {
                        codec: ctx.encoder.kind(),
                        display_id: pkt.display_id,
                        capture_timestamp_us: pkt.capture_timestamp_us,
                        meta: pkt.meta,
                        is_keepalive: pkt.is_keepalive,
                        payload: pkt.payload,
                        cursor_capture_epoch,
                        cursor_mode: Some(ctx.cursor_mode.as_ref()),
                        encoded_tx: &encoded_tx,
                        counters: &counters,
                    };
                    let budget_gate = ctx.budget_gate.clone();
                    let outcome = budget_gate.commit_if_generation(encode_budget_gen, || {
                        dispatch_encoded_packet(
                            &mut frame_seq,
                            &mut pending_idr_reencode,
                            &mut non_kf_attempts,
                            input,
                        )
                    });
                    let Some(outcome) = outcome else {
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    };
                    match outcome {
                        PacketDispatchOutcome::Sent => {}
                        PacketDispatchOutcome::StaleEpochNeedsIdr
                        | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                            ctx.encoder.request_keyframe();
                            ctx.downstream_needs_idr.store(true, Ordering::Release);
                        }
                        PacketDispatchOutcome::Disconnected => {
                            debug!("macOS 零拷贝编码输出通道已关闭，结束编码线程");
                            ctx.encode_disconnected.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    warn!(consecutive_errors, "macOS 零拷贝异步编码回调失败：{err}");
                    if consecutive_errors >= MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD {
                        if local_reset_used {
                            report_persistent(&ctx, consecutive_errors);
                            local_reset_used = false;
                        } else {
                            local_reset_used = true;
                            let _ = ctx.encoder.rebuild_session();
                        }
                        consecutive_errors = 0;
                    }
                    ctx.encoder.request_keyframe();
                    ctx.downstream_needs_idr.store(true, Ordering::Release);
                }
            }
        }

        if ctx.stop_flag.load(Ordering::Acquire) {
            return;
        }

        let is_backpressured = ctx.backpressure.as_ref().is_some_and(|probe| probe());
        let mut guard = ctx.mailbox.mutex.lock().unwrap_or_else(|p| p.into_inner());
        if guard.closed || ctx.stop_flag.load(Ordering::Acquire) {
            return;
        }

        let reset = std::mem::replace(&mut guard.reset_session, false);
        let force_idr = std::mem::replace(&mut guard.force_idr, false);
        let reconfig = guard.pending_reconfig.take();

        let urgent_idr = force_idr || reset || ctx.encoder.has_pending_keyframe_request();
        let mut job: Option<PendingZeroCopySlot> = None;
        let mut wait_us: Option<u64> = None;
        if guard.pending.is_some() {
            match decide_mac_zero_copy_submit(
                is_backpressured,
                urgent_idr,
                ctx.encoder.poll_jit_submission(),
            ) {
                MacZeroCopySubmitAction::SubmitNow => job = guard.pending.take(),
                MacZeroCopySubmitAction::WaitUs(us) => wait_us = Some(us),
            }
        }

        if !reset && !force_idr && reconfig.is_none() && job.is_none() {
            let dur = Duration::from_micros(wait_us.unwrap_or(20_000));
            let _ = ctx.mailbox.cv.wait_timeout(guard, dur);
            continue;
        }
        drop(guard);

        if reset {
            // 会话重置使旧提交不再具备有效输出关联，必须一并失效，避免时间戳碰撞误认旧采样。
            submitted_generations.clear();
            if let Err(err) = ctx.encoder.rebuild_session() {
                warn!("重置 macOS 零拷贝 VideoToolbox 会话失败：{err}");
            }
        }
        if let Some(cfg) = reconfig
            && let Err(err) = ctx.encoder.reconfigure(&cfg)
        {
            warn!("热重配 macOS 零拷贝 VideoToolbox 编码器失败：{err}");
            let failure = HostEncoderFailure {
                codec: ctx.encoder.kind(),
                consecutive_failures: 1,
                kind: EncoderFailureKind::ReconfigureFailed,
            };
            let _ = ctx.encoder_recovery.send_replace(Some(failure));
        }
        if force_idr {
            ctx.encoder.request_keyframe();
        }
        if let Some(slot) = job {
            if slot.cursor_capture_epoch != ctx.cursor_mode.revision() {
                warn!(
                    cursor_capture_epoch = slot.cursor_capture_epoch,
                    active_epoch = ctx.cursor_mode.revision(),
                    "macOS 待编帧属于旧 cursor epoch，提交前丢弃"
                );
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
                continue;
            }
            if ctx.budget_gate.is_paused() || ctx.budget_gate.generation() != slot.encode_budget_gen
            {
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
                continue;
            }
            let capture_timestamp_us = slot.capture_timestamp_us;
            if submitted_generations.len() >= 64 {
                submitted_generations.pop_front();
            }
            submitted_generations.push_back((
                capture_timestamp_us,
                slot.encode_budget_gen,
                slot.cursor_capture_epoch,
            ));
            // SAFETY: `slot.pixel_buffer` 持有有效 `CFRetain` 引用，直至本轮提交完成且 VideoToolbox 自行增持引用计数。
            let submit_result = unsafe {
                ctx.encoder.submit_pixel_buffer(
                    slot.pixel_buffer.as_raw(),
                    slot.display_id,
                    slot.capture_timestamp_us,
                    slot.is_keepalive,
                )
            };
            if let Err(err) = submit_result {
                let _ = take_submitted_metadata(&mut submitted_generations, capture_timestamp_us);
                consecutive_errors = consecutive_errors.saturating_add(1);
                warn!(
                    consecutive_errors,
                    "提交零拷贝 CVPixelBuffer 编码失败：{err}"
                );
                if consecutive_errors >= MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD {
                    if local_reset_used {
                        report_persistent(&ctx, consecutive_errors);
                        local_reset_used = false;
                    } else {
                        local_reset_used = true;
                        let _ = ctx.encoder.rebuild_session();
                    }
                    consecutive_errors = 0;
                }
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
            }
        }
    }
}
