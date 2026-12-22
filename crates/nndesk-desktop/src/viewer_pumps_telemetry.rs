//! 主控端副屏独立解码器懒启动路由、精确编码耗时提取、`800ms` 交互无帧看门狗与 `500ms` 遥测采样循环子模块。
//!
//! @author kongweiguang

#[path = "viewer_pumps_telemetry_loop.rs"]
mod telemetry_loop;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, IdrReason,
    ports::{media::EncodedFrame, transport::IncomingVideoFrame},
};

use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use nndesk_protocol::FrameFlags;
use nndesk_transport::VideoRecvEvent;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub use telemetry_loop::{
    H264FallbackGate, build_h264_fallback_profile, resolve_measured_rtt_ms,
    update_telemetry_ewma_ms,
};
pub(super) use telemetry_loop::{TelemetryTaskArgs, spawn_telemetry_and_watchdog_task};

use super::VIEWER_DECODE_QUEUE_DEPTH;
use crate::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::LiveViewerSession,
};

/// 主控端参考链断链保护门控输出决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRecoveryDecision {
    pub submit_to_decoder: bool,
    pub request_idr: bool,
}

/// 主控端 `awaiting_idr` 参考链守卫状态机：遇到序号跳变、流重置或解码丢帧时冻结上一张清晰画面并按 RTT 冷却请求 IDR。
#[derive(Debug, Default)]
pub struct ViewerFrameRecoveryGate {
    last_seq: Option<u64>,
    awaiting_idr: bool,
    last_idr_req_at: Option<Instant>,
}

impl ViewerFrameRecoveryGate {
    /// 创建初始就绪态的参考链守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否正在等待干净 IDR 关键帧恢复参考链。
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 评估即将进入解码器的帧（序号、是否关键帧、当前 RTT 毫秒、采样时间）。
    pub fn on_incoming_frame(
        &mut self,
        frame_seq: u64,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        let seq_gap = self
            .last_seq
            .is_some_and(|prev| frame_seq > prev.saturating_add(1));
        self.last_seq = Some(frame_seq);

        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }
        if self.awaiting_idr || seq_gap {
            self.awaiting_idr = true;
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 在单连接多屏复用场景下根据连接级丢包标记与关键帧标志评估解码准入。
    pub fn on_multiplexed_frame(
        &mut self,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }
        if self.awaiting_idr {
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 标记连接级视频序号发生跳变，使非关键帧进入等待 IDR 保护态。
    pub fn mark_wire_gap(&mut self) {
        self.awaiting_idr = true;
    }

    /// 当入站视频流遭遇 `StreamReset`、解码出错或输入队列满时切入 `awaiting_idr` 并按冷却门控决定是否索要 IDR。
    pub fn on_submit_dropped(&mut self, rtt_ms: u64, now: Instant) -> bool {
        self.awaiting_idr = true;
        self.should_send_idr_request(rtt_ms, now)
    }

    /// 编解码器热重建后重置参考链状态。
    pub fn reset_awaiting_idr(&mut self) {
        self.last_seq = None;
        self.awaiting_idr = true;
        self.last_idr_req_at = None;
    }

    fn should_send_idr_request(&mut self, rtt_ms: u64, now: Instant) -> bool {
        let cooldown = Duration::from_millis((rtt_ms.saturating_mul(3)).clamp(250, 2_500));
        let cooled_down = self
            .last_idr_req_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown);
        if cooled_down {
            self.last_idr_req_at = Some(now);
            true
        } else {
            false
        }
    }
}

/// 用户发生键鼠交互后若连续 `800ms` 无新帧解码落槽，自动触发一次 `RequestIdr` 自愈。
pub(super) const INTERACTIVE_NO_FRAME_WATCHDOG_US: u64 = 800_000;

/// 首帧未解码前周期补发 `RequestIdr` 的最大退避间隔（1s → 2s → … → 5s 封顶），
/// 既避免高频空转，又确保首帧丢失或建链竞态可在固定上限内自愈。
pub const FIRST_FRAME_IDR_RETRY_CAP: Duration = Duration::from_secs(5);

/// 计算第 `attempt` 次首帧重试前应等待的间隔（线性递增并在 `FIRST_FRAME_IDR_RETRY_CAP` 封顶）。
pub const fn first_frame_idr_retry_delay(attempt: u32) -> Duration {
    let secs = if attempt < 1 { 1 } else { attempt } as u64;
    let capped = if secs > FIRST_FRAME_IDR_RETRY_CAP.as_secs() {
        FIRST_FRAME_IDR_RETRY_CAP.as_secs()
    } else {
        secs
    };
    Duration::from_secs(capped)
}

/// 统一读取下一条 Plane 2 视频事件（优先走具象 `IrohPeerTransport` 获取 `StreamReset`）。
///
/// 设计原因：返回原始 `Result<Option<_>>` 而不是折叠为 `Option`，让接收循环能明确区分
/// 「用户取消/会话关闭（调用方 cancel 已触发）」与「视频流意外 EOF/传输错误」，
/// 避免后者吞掉错误后 UI 永久停留在 `SessionPhase::Streaming` 等待首帧黑屏。
pub(super) async fn recv_next_video_event(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    iroh_peer: Option<&Arc<nndesk_transport::IrohPeerTransport>>,
) -> Result<Option<VideoRecvEvent>, AppError> {
    if let Some(peer) = iroh_peer {
        peer.recv_video_event().await
    } else {
        transport
            .recv_video_frame()
            .await
            .map(|frame| frame.map(VideoRecvEvent::Frame))
    }
}

/// 首帧自愈重试循环：仅在主解码器 `decoded_frames == 0` 时按退避策略补发 `RequestIdr`，
/// 一旦首帧真正解码落槽或会话取消立即退出，绝不遗留后台任务。
pub(super) async fn run_first_frame_idr_retry_loop(
    runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    cancel: CancellationToken,
    first_frame_stop: CancellationToken,
    retry_delay: impl Fn(u32) -> Duration,
    mut request_idr: impl FnMut(),
) {
    let mut attempt = 0u32;
    loop {
        attempt = attempt.saturating_add(1);
        let delay = retry_delay(attempt);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = first_frame_stop.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        if cancel.is_cancelled() || first_frame_stop.is_cancelled() {
            break;
        }
        let still_waiting_for_first_frame = runner_arc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|runner| runner.stats().decoded_frames == 0);
        if !still_waiting_for_first_frame {
            break;
        }
        request_idr();
    }
}

/// 提取视频帧头携带的精确硬件编码微秒耗时（若帧头为 `0` 则委托解耦的 `EncodeTimingTracker` 执行已对钟跨机延迟回退估算）。
pub(super) fn update_frame_encode_timing(
    incoming: &IncomingVideoFrame,
    encode_timing: &EncodeTimingTracker,
    clock_sync: &ClockSyncFilter,
) {
    encode_timing.on_video_frame(
        incoming.header.encode_time_us,
        incoming.header.capture_timestamp_us,
        now_unix_us(),
        clock_sync,
    );
}

/// 主控端会话级有界合并 `RequestIdr` 异步派发器：
/// - 按 `Option<u16>`（主屏/各拆出副屏）原地合并待发 IDR 请求，内存严格有界且零逐次 `tokio::spawn`；
/// - 由单会话唯一后台协程串行调用 `request_idr`，仅在消息间隙响应 `cancel`，
///   绝不在 `SendStream::write_all` 途中取消破坏 Plane 0 帧边界，彻底消除跨平面死锁与断连半帧。
#[derive(Clone, Default)]
pub(super) struct IdrRequestDispatcher {
    pending: Arc<Mutex<HashMap<Option<u16>, IdrReason>>>,
    notify: Arc<Notify>,
}

impl IdrRequestDispatcher {
    /// 创建空白合并 IDR 派发器。
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 非阻塞登记一次主屏或指定副屏的 IDR 请求（同屏重复请求原地合并）。
    pub(super) fn request(&self, display_id: Option<u16>, reason: IdrReason) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, reason);
        self.notify.notify_one();
    }

    /// 启动本会话唯一顺序 IDR 发送协程，由调用方纳入 `ActiveViewerPipelines::tasks` 统一回收。
    pub(super) fn spawn_worker(
        &self,
        session: Arc<LiveViewerSession>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let pending = Arc::clone(&self.pending);
        let notify = Arc::clone(&self.notify);
        tokio::spawn(async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let batch: Vec<(Option<u16>, IdrReason)> = {
                    let mut guard = pending.lock().unwrap_or_else(|p| p.into_inner());
                    guard.drain().collect()
                };
                if batch.is_empty() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
                for (display_id, reason) in batch {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let res = match display_id {
                        Some(did) => {
                            session
                                .orchestrator
                                .request_idr_for_display(did, reason)
                                .await
                        }
                        None => session.orchestrator.request_idr(reason).await,
                    };
                    if res.is_err() && cancel.is_cancelled() {
                        return;
                    }
                }
            }
        })
    }
}

/// 为解码线程挂载即时 `on_idr_needed` 回调，在解码报错瞬间经统一合并派发器 `0ms` 索要 IDR 关键帧。
pub(super) fn bind_decoder_idr_callback(
    runner: &ViewerMediaRunner,
    idr_dispatcher: &IdrRequestDispatcher,
    secondary_display_id: Option<u16>,
) {
    let dispatcher = idr_dispatcher.clone();
    runner.set_on_idr_needed(Arc::new(move || {
        dispatcher.request(secondary_display_id, IdrReason::DecoderReset);
    }));
}

/// 在阻塞池创建单个 `ViewerMediaRunner` 解码线程；若初始协商解码器在本机创建失败，
/// 退回按首包懒启动运行器而不是断开连接，等待宿主切换后的 H.264 协商或关键帧到达。
pub(super) async fn spawn_decoder_runner_blocking(
    codec: VideoCodecKind,
    prefer_hw: bool,
) -> Result<(bool, ViewerMediaRunner), AppError> {
    tokio::task::spawn_blocking(move || {
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        match DecoderFactory::create(codec, prefer_hw) {
            Ok((backend, decoder)) => {
                let runner =
                    ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
                Ok::<_, AppError>((backend.is_hardware(), runner))
            }
            Err(err) => {
                tracing::warn!(?codec, "Failed to create the initial video decoder; switching to lazy start on the first packet: {err}");
                let runner = ViewerMediaRunner::spawn_lazy(
                    prefer_hw,
                    VIEWER_DECODE_QUEUE_DEPTH,
                    Some(pool),
                )?;
                Ok::<_, AppError>((false, runner))
            }
        }
    })
    .await
    .map_err(|err| AppError::Media(format!("The background video decoder initialization thread failed: {err}")))?
}

/// 单帧投递至独立副屏从属解码器的参数包。
pub(super) struct SecondaryFrameDispatch {
    pub display_id: u16,
    pub incoming: IncomingVideoFrame,
    pub rtt_ms: u64,
    pub now: Instant,
}

/// 将归属独立副屏 `display_id` 的编码包送入对应的从属解码器（首次收到时懒启动独立解码器）。
pub(super) async fn dispatch_to_secondary_decoder(
    session: &Arc<LiveViewerSession>,
    secondary_decoders: &Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    secondary_gates: &mut HashMap<u16, ViewerFrameRecoveryGate>,
    active_negotiated: &Arc<Mutex<nndesk_application::StreamNegotiation>>,
    dispatch: SecondaryFrameDispatch,
    idr_dispatcher: &IdrRequestDispatcher,
) {
    let SecondaryFrameDispatch {
        display_id,
        incoming,
        rtt_ms,
        now,
    } = dispatch;
    let missing = !secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&display_id);
    if missing {
        let negotiated_codec = active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .selected_codec;
        // 副屏可因独立硬件会话不足单独降级，首次建解码器必须优先服从首包实际编码头，
        // 不能盲用主屏协商编码，否则 HEVC/H.264 不一致时首屏即进入持续报错。
        let codec = incoming.header.codec_kind().unwrap_or(negotiated_codec);
        let prefer_hw = session.prefer_hardware_decoder();
        if let Ok((_, runner)) = spawn_decoder_runner_blocking(codec, prefer_hw).await {
            bind_decoder_idr_callback(&runner, idr_dispatcher, Some(display_id));
            session.bind_display_slot(display_id, runner.latest_frame_slot());
            secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(display_id, runner);
            let mut init_gate = ViewerFrameRecoveryGate::new();
            init_gate.reset_awaiting_idr();
            secondary_gates.insert(display_id, init_gate);
        } else {
            return;
        }
    }

    let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
    let gate = secondary_gates.entry(display_id).or_default();
    let decoder_errored = secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
    let mut req_idr = if decoder_errored && !is_keyframe {
        gate.on_submit_dropped(rtt_ms, now)
    } else {
        false
    };
    let decision = gate.on_multiplexed_frame(is_keyframe, rtt_ms, now);
    req_idr |= decision.request_idr;
    if decision.submit_to_decoder {
        let submitted = secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|runner| {
                runner.try_submit_encoded(EncodedFrame {
                    header: incoming.header,
                    payload: incoming.payload,
                })
            });
        if !submitted {
            req_idr |= gate.on_submit_dropped(rtt_ms, now);
        }
    }
    if req_idr {
        idr_dispatcher.request(Some(display_id), IdrReason::PacketLoss);
    }
}
