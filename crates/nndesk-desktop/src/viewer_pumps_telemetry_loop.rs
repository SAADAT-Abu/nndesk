//! 主控端 `200ms` 交互无帧看门狗与 `500ms` 遥测采样汇总循环子模块（拆离自 `viewer_pumps_telemetry.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{ControlMessage, IdrReason};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, StreamProfile, TelemetrySnapshot, VideoCodecKind,
};
use nndesk_media::ViewerMediaRunner;
use nndesk_protocol::DatagramPacket;
use nndesk_transport::select_local_display_ip_for_remote;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{INTERACTIVE_NO_FRAME_WATCHDOG_US, IdrRequestDispatcher};
use crate::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::LiveViewerSession,
};

/// 主控端无法解码非 H.264 流时的回退请求门禁：每个会话代次至多主动请求一次 H.264 协商，
/// 避免在持续收到不支持的 HEVC/AV1 帧时反复刷 `UpdateProfile` 或无限循环索要 IDR。
#[derive(Debug, Default)]
pub struct H264FallbackGate {
    requested_generation: Option<nndesk_domain::SessionGeneration>,
    last_attempt_at: Option<Instant>,
}

impl H264FallbackGate {
    /// 创建尚未发出回退请求的门禁。
    pub fn new() -> Self {
        Self::default()
    }

    /// 判断当前是否需要向被控端发送一次 H.264 回退协商请求。
    ///
    /// 约束：仅当解码器明确阻塞了非 H.264 编码、当前协商并非已切到 H.264，且本代次尚未请求过时返回真；
    /// 发送失败也保持本代次已尝试标记，确保有界且绝不刷屏。
    pub fn should_request(
        &mut self,
        generation: nndesk_domain::SessionGeneration,
        blocked_codec: Option<VideoCodecKind>,
        negotiated_codec: VideoCodecKind,
        now: Instant,
    ) -> bool {
        if negotiated_codec == VideoCodecKind::H264 {
            return false;
        }
        let Some(blocked) = blocked_codec else {
            return false;
        };
        if blocked == VideoCodecKind::H264 {
            return false;
        }
        if self.requested_generation == Some(generation) {
            return false;
        }
        self.requested_generation = Some(generation);
        self.last_attempt_at = Some(now);
        true
    }

    /// 返回最近一次回退请求时间，供诊断与回归测试核验有界节流状态。
    pub fn last_attempt_at(&self) -> Option<Instant> {
        self.last_attempt_at
    }
}

/// 构造仅保留当前音频/剪贴板/帧率设置、但强制落到 H.264 YUV420 8-bit 的客户端回退配置。
pub fn build_h264_fallback_profile(mut profile: StreamProfile) -> StreamProfile {
    profile.preferred_codec = VideoCodecKind::H264;
    profile.chroma = ChromaSubsampling::Yuv420;
    profile.color_depth = ColorDepth::Bit8;
    profile
}

/// 遥测与看门狗后台任务聚合参数。
pub(in crate::viewer_pumps) struct TelemetryTaskArgs {
    pub(in crate::viewer_pumps) session: Arc<LiveViewerSession>,
    pub(in crate::viewer_pumps) transport:
        Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(in crate::viewer_pumps) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(in crate::viewer_pumps) active_negotiated:
        Arc<Mutex<nndesk_application::StreamNegotiation>>,
    pub(in crate::viewer_pumps) hw_decoder: Arc<AtomicBool>,
    pub(in crate::viewer_pumps) rx_bytes_counter: Arc<AtomicU64>,
    pub(in crate::viewer_pumps) clock_sync: Arc<ClockSyncFilter>,
    pub(in crate::viewer_pumps) encode_timing: Arc<EncodeTimingTracker>,
    pub(in crate::viewer_pumps) last_decoded_activity_us: Arc<AtomicU64>,
    pub(in crate::viewer_pumps) idr_dispatcher: IdrRequestDispatcher,
    pub(in crate::viewer_pumps) generation: nndesk_domain::SessionGeneration,
    pub(in crate::viewer_pumps) cancel: CancellationToken,
    /// 首帧已实际解码落槽时置位取消信号，立即结束周期补发 IDR 任务（不影响主会话取消）。
    pub(in crate::viewer_pumps) first_frame_stop: CancellationToken,
}

/// 解析用于 HUD 与端到端延迟估算的权威网络 RTT（毫秒）：
/// - QUIC 传输层内核 SRTT（`peer_rtt_ms > 0`）直接反映当前活跃路径真实往返延迟，优先采用，
///   避免应用层 `TelemetryPing` 排队、丢包或旧中继路径历史残值把局域网 1~3ms 拉高到数十毫秒；
/// - 仅在传输层尚未采样到有效 SRTT（`peer_rtt_ms == 0`）时回退应用层 `ping_rtt_ms`。
pub const fn resolve_measured_rtt_ms(peer_rtt_ms: u32, ping_rtt_ms: u32) -> u32 {
    if peer_rtt_ms > 0 {
        peer_rtt_ms
    } else {
        ping_rtt_ms
    }
}

/// 遥测 `encode_ms` / `decode_ms` 指数加权移动平均（EWMA）平滑系数：
/// 避免偶发单帧 IDR 尖峰在随后静屏期将 HUD `frm.` 长时间钉红，同时保持对真实负载上升的快速响应。
pub const TELEMETRY_EWMA_ALPHA: f32 = 0.25;

/// 使用 EWMA（`alpha = 0.25`）平滑单帧编码/解码耗时（毫秒）：
/// - 仅在采样窗口内确实出现新帧（`has_new_frame == true`）或尚未初始化且样本有效（`> 0`）时吸纳新样本，
///   彻底杜绝静屏期反复用同一帧旧 IDR 尖峰迭代导致 EWMA 反向收敛到尖峰值的失真；
/// - 非有限或负样本自动忽略并维持当前平滑值。
pub fn update_telemetry_ewma_ms(
    smoothed: &mut Option<f32>,
    sample_ms: f32,
    has_new_frame: bool,
) -> f32 {
    if !sample_ms.is_finite() || sample_ms < 0.0 {
        return smoothed.unwrap_or(0.0);
    }
    match *smoothed {
        None => {
            if has_new_frame || sample_ms > 0.0 {
                *smoothed = Some(sample_ms);
                sample_ms
            } else {
                0.0
            }
        }
        Some(prev) => {
            if !has_new_frame {
                return prev;
            }
            let next = TELEMETRY_EWMA_ALPHA * sample_ms + (1.0 - TELEMETRY_EWMA_ALPHA) * prev;
            *smoothed = Some(next);
            next
        }
    }
}

/// 生成 `200ms` 交互无帧 `800ms` 看门狗检查与 `500ms` 遥测汇总协程。
/// 直接沿用传输层的脱敏诊断，避免从展示地址或历史遥测反推升级状态。
pub(in crate::viewer_pumps) fn spawn_telemetry_and_watchdog_task(
    args: TelemetryTaskArgs,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watchdog_tick = tokio::time::interval(Duration::from_millis(200));
        let mut telemetry_tick = tokio::time::interval(Duration::from_millis(500));
        let mut last_tick = Instant::now();
        let mut last_decoded_frames = 0u64;
        let mut last_decode_errors = 0u64;
        let mut last_dec_err_idr_at: Option<Instant> = None;
        let mut last_handled_interaction_us = 0u64;
        let mut last_watchdog_idr_at: Option<Instant> = None;
        let mut last_path_kind: Option<nndesk_domain::TransportPathKind> = None;
        let mut smoothed_encode_ms: Option<f32> = None;
        let mut smoothed_decode_ms: Option<f32> = None;
        let mut ping_seq = 1u64;
        let mut h264_fallback_gate = H264FallbackGate::new();

        loop {
            tokio::select! {
                _ = args.cancel.cancelled() => break,
                _ = watchdog_tick.tick() => {
                    let interaction_us = args.session.last_interaction_us();
                    let decoded_us = args.last_decoded_activity_us.load(Ordering::Acquire);
                    let now_us = now_unix_us();
                    if interaction_us > 0
                        && interaction_us > decoded_us
                        && interaction_us > last_handled_interaction_us
                        && now_us.saturating_sub(interaction_us) >= INTERACTIVE_NO_FRAME_WATCHDOG_US
                        && last_watchdog_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_millis(800))
                    {
                        last_handled_interaction_us = interaction_us;
                        last_watchdog_idr_at = Some(Instant::now());
                        args.idr_dispatcher.request(None, IdrReason::PacketLoss);
                    }
                }
                _ = telemetry_tick.tick() => {
                    let _ = args.transport
                        .send_datagram(&DatagramPacket::TelemetryPing {
                            seq: ping_seq,
                            client_ts_us: now_unix_us(),
                        })
                        .await;
                    ping_seq = ping_seq.saturating_add(1);

                    let dt = last_tick.elapsed().as_secs_f32().max(0.05);
                    last_tick = Instant::now();
                    let rx_bytes = args.rx_bytes_counter.swap(0, Ordering::Relaxed);
                    let bitrate_kbps = ((rx_bytes as f64 * 8.0) / (f64::from(dt) * 1000.0)) as u32;
                    let peer_stats = args.transport.stats();
                    if last_path_kind.is_some_and(|prev| prev != peer_stats.path_kind) {
                        args.clock_sync.clear_last_rtt();
                    }
                    last_path_kind = Some(peer_stats.path_kind);
                    let (
                        decoded_total,
                        decode_errors_total,
                        decode_ms,
                        observed_format,
                        failed_codec_switch,
                    ) = args
                        .runner_arc
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or(
                            (
                                last_decoded_frames,
                                last_decode_errors,
                                0.0,
                                (None, false, None, None),
                                None,
                            ),
                            |runner| {
                                let st = runner.stats();
                                (
                                    st.decoded_frames,
                                    st.decode_errors,
                                    st.last_decode_time_us as f32 / 1000.0,
                                    (
                                        st.active_codec,
                                        st.decoder_hardware,
                                        st.active_chroma,
                                        st.active_color_depth,
                                    ),
                                    runner.failed_codec_switch(),
                                )
                            },
                        );
                    if decode_errors_total > last_decode_errors {
                        last_decode_errors = decode_errors_total;
                        // 异构编码阻塞无法通过补发 IDR 修复：改由下方每代次一次的 H.264
                        // 回退协商处理，避免在无法解码的流上无限循环索要关键帧。
                        if !matches!(
                            failed_codec_switch,
                            Some(codec) if codec != VideoCodecKind::H264
                        ) && last_dec_err_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(1))
                        {
                            last_dec_err_idr_at = Some(Instant::now());
                            args.idr_dispatcher.request(None, IdrReason::DecoderReset);
                        }
                    }
                    let delta_frames = decoded_total.saturating_sub(last_decoded_frames);
                    if delta_frames > 0 {
                        args.last_decoded_activity_us.store(now_unix_us(), Ordering::Release);
                    }
                    if decoded_total > 0 {
                        args.first_frame_stop.cancel();
                    }
                    last_decoded_frames = decoded_total;
                    let fps = delta_frames as f32 / dt;
                    let ping_rtt_ms = (args.clock_sync.last_rtt_us() / 1000) as u32;
                    let measured_rtt = resolve_measured_rtt_ms(peer_stats.rtt_ms, ping_rtt_ms);
                    let raw_encode_ms = args.encode_timing.effective_encode_us() as f32 / 1000.0;
                    let has_new_frame = delta_frames > 0;
                    let encode_ms =
                        update_telemetry_ewma_ms(&mut smoothed_encode_ms, raw_encode_ms, has_new_frame);
                    let decode_ms =
                        update_telemetry_ewma_ms(&mut smoothed_decode_ms, decode_ms, has_new_frame);
                    let e2e_est_ms = (measured_rtt as f32 * 0.5 + encode_ms + decode_ms)
                        .ceil()
                        .max(0.0) as u32;
                    let neg_now = args.active_negotiated.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    if h264_fallback_gate.should_request(
                        args.generation,
                        failed_codec_switch,
                        neg_now.selected_codec,
                        Instant::now(),
                    ) {
                        let profile = build_h264_fallback_profile(args.session.current_profile());
                        let sent = tokio::time::timeout(
                            Duration::from_secs(2),
                            args.transport
                                .send_control(&ControlMessage::UpdateProfile(profile.clone())),
                        )
                        .await;
                        match sent {
                            Ok(Ok(())) => {
                                args.session.remember_profile(profile);
                                debug!(
                                    ?failed_codec_switch,
                                    "The controller cannot decode the current encoded stream; sent a bounded H.264 fallback negotiation request"
                                );
                            }
                            Ok(Err(err)) => {
                                debug!(
                                    ?failed_codec_switch,
                                    "Failed to send the controller H.264 fallback negotiation request: {err}"
                                );
                            }
                            Err(_) => {
                                debug!(
                                    ?failed_codec_switch,
                                    "Sending the controller H.264 fallback negotiation request timed out"
                                );
                            }
                        }
                    }
                    let actual_w = args.session.actual_width.load(Ordering::Relaxed);
                    let actual_h = args.session.actual_height.load(Ordering::Relaxed);
                    let (width, height) = if actual_w > 0 && actual_h > 0 {
                        (actual_w, actual_h)
                    } else {
                        (neg_now.width, neg_now.height)
                    };
                    let local_direct_addrs = args.session.orchestrator.local_direct_addrs();
                    let local_addr = select_local_display_ip_for_remote(
                        peer_stats.path_kind,
                        &local_direct_addrs,
                        peer_stats.remote_addr.as_deref(),
                    );
                    let remote_ext = args.session.orchestrator.remote_capabilities_ext();
                    let host_hw_encode = remote_ext.as_ref().map(|ext| ext.hw_encode);
                    let capture_backend = remote_ext.and_then(|ext| {
                        (!ext.capture_backend.trim().is_empty()).then_some(ext.capture_backend)
                    });
                    let jitter_ms = args
                        .session
                        .current_iroh_transport()
                        .map_or(0, |iroh| iroh.rtt_jitter_ms().round().max(0.0) as u32);
                    let snapshot = TelemetrySnapshot {
                        path_kind: peer_stats.path_kind,
                        p2p_upgrade_phase: peer_stats.p2p_upgrade_phase,
                        p2p_diagnostics: peer_stats.p2p_diagnostics,
                        rtt_ms: measured_rtt,
                        encode_ms,
                        decode_ms,
                        e2e_est_ms: e2e_est_ms.max(measured_rtt),
                        fps,
                        bitrate_kbps: bitrate_kbps.max(peer_stats.rx_bitrate_kbps),
                        tx_bitrate_kbps: peer_stats.tx_bitrate_kbps,
                        jitter_ms,
                        packet_loss_pct: peer_stats.packet_loss_pct,
                        width,
                        height,
                        codec: observed_format.0.or(Some(neg_now.selected_codec)),
                        hw_accelerated: if observed_format.0.is_some() {
                            observed_format.1
                        } else {
                            args.hw_decoder.load(Ordering::Relaxed)
                        },
                        host_hw_encode,
                        capture_backend,
                        chroma: observed_format.2.or(Some(neg_now.chroma)),
                        color_depth: observed_format.3.or(Some(neg_now.color_depth)),
                        remote_addr: peer_stats.remote_addr,
                        local_addr,
                    };
                    if let Err(err) = args.session.orchestrator.record_telemetry(args.generation, snapshot) {
                        debug!("Telemetry writing ended because the session generation changed: {err}");
                        break;
                    }
                }
            }
        }
    })
}
