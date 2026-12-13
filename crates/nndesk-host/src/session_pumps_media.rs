//! 无头被控端媒体运行器启动（三级显存零拷贝回退）、帧桥接、静止感知 ABR 与音频环回发送任务（`session_pumps` 子模块）。
//!
//! @author kongweiguang

#[path = "session_pumps_vram.rs"]
mod vram;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, HostSessionOrchestrator, StreamNegotiation,
    ports::media::{CursorInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::{StreamProfile, VideoCodecKind};
use nndesk_media::{
    AudioCapturerFactory, CaptureFactory, EncoderFactory, FrameBufferPool, HostMediaConfig,
    HostMediaRunner, capture::is_display_resolution_drifted, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{SessionPumpDeps, subordinate::SubordinateDisplayMap};
use crate::{
    host_ext_handlers::WebRtcSessionSlot, host_net_diag::default_platform_capture_backend_label,
    shared_peer::display_infos_to_descriptors,
};

/// 根据宿主机基础 `StreamProfile` 与真实协商出的 `StreamNegotiation` 合成会话初始有效配置。
pub fn build_negotiated_stream_profile(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> StreamProfile {
    let mut profile = base.clone();
    profile.preferred_codec = negotiated.selected_codec;
    profile.chroma = negotiated.chroma;
    profile.color_depth = negotiated.color_depth;
    profile.target_fps = negotiated.target_fps.clamp(1, 240);
    profile.audio_enabled = negotiated.audio_enabled;
    let init_kbps = negotiated.initial_bitrate_kbps.max(256);
    profile.min_bitrate_kbps = base.min_bitrate_kbps.min(init_kbps).max(256);
    profile.max_bitrate_kbps = base
        .max_bitrate_kbps
        .max(init_kbps)
        .max(profile.min_bitrate_kbps);
    profile
}

/// 使用协商后的真实 `StreamProfile` 与初始码率构造 `AbrController`。
pub fn build_negotiated_abr_controller(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> AbrController {
    let negotiated_profile = build_negotiated_stream_profile(base, negotiated);
    let mut cfg = AbrConfig::from_profile(&negotiated_profile);
    cfg.initial_bitrate_kbps = negotiated
        .initial_bitrate_kbps
        .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
    AbrController::new(cfg)
}

/// 无头被控端媒体运行器启动结果：同时携带真实生效的硬/软编码状态与屏幕采集后端短标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

/// 在后台阻塞线程拉起无头被控端媒体运行器并返回真实生效的软硬编码状态与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<StartedHostMedia, AppError> {
    let prefer_hw = deps.prefer_hardware_encoder;
    let prefer_vram = deps.prefer_vram_zero_copy;
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);

    tokio::task::spawn_blocking(move || {
        if let Some(started) = vram::try_spawn_zero_copy_host_runner(
            prefer_vram,
            prefer_hw,
            codec,
            &enc_cfg,
            h264_hint,
            &media_config,
            &pool,
        ) {
            return Ok(started);
        }

        let (codec_backend, mut encoder) = EncoderFactory::create(codec, enc_cfg, prefer_hw)?;
        let hw_encode = codec_backend.is_hardware();
        encoder.set_h264_profile_hint(h264_hint);
        let display_id = media_config.initial_display_id;
        let pool_for_cap = pool.clone();
        let runner = HostMediaRunner::spawn_with_capturer_builder(
            move || (capturer_factory)(display_id, pool_for_cap),
            encoder,
            media_config,
            Some(pool),
        )?;
        let capture_backend = runner
            .capture_backend_label()
            .unwrap_or_else(default_platform_capture_backend_label);
        Ok(StartedHostMedia {
            runner,
            hw_encode,
            capture_backend,
        })
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动无头被控端媒体管线异常：{err}")))?
}

/// 在后台阻塞线程拉起无头被控端媒体运行器（供从属副屏运行器复用）。
pub(crate) async fn start_host_media_runner(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<HostMediaRunner, AppError> {
    start_host_media_runner_with_meta(deps, codec, enc_cfg, media_config, pool, peer_capabilities)
        .await
        .map(|started| started.runner)
}

/// 为单个 `HostMediaRunner` 挂载零拷贝直连视频入队与光标增量桥接任务。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    peer: Arc<IrohPeerTransport>,
    subordinate_runners: SubordinateDisplayMap,
    cursor_tx: mpsc::Sender<CursorInfo>,
    bridge_cancel: CancellationToken,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let encoded_rx = runner.encoded_receiver().clone();
    let cursor_rx = runner.cursor_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    let video_bridge = tokio::task::spawn_blocking(move || {
        while !video_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if let Err(err) = subordinate_runners.send_sequenced_video_frame_owned(
                        &peer,
                        frame.header,
                        frame.payload,
                    ) {
                        debug!("无头被控端视频发送流结束：{err}");
                        break;
                    }
                }
                Err(err) if err.is_timeout() => {}
                Err(_) => break,
            }
        }
    });

    let cursor_bridge = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = bridge_cancel.cancelled() => break,
                _ = interval.tick() => {
                    while let Ok(cursor) = cursor_rx.try_recv() {
                        if cursor_tx.send(cursor).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    (video_bridge, cursor_bridge)
}

/// 生成单会话光标形状增量发送泵（优先走活跃 WebRTC P2P `nndesk-ctrl`）。
pub(super) fn spawn_cursor_shape_tx_task(
    peer_cursor: Arc<IrohPeerTransport>,
    slot_cursor: WebRtcSessionSlot,
    mut cursor_rx: mpsc::Receiver<CursorInfo>,
    cancel_cursor: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_cursor.cancelled() => break,
                maybe_cursor = cursor_rx.recv() => match maybe_cursor {
                    Some(cursor) => {
                        if let Some(shape) = cursor.shape_update
                            && slot_cursor
                                .send_control_prefer_p2p(&peer_cursor, &ControlMessage::CursorShape(shape))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    })
}

/// 运行期采集分辨率漂移自愈同步上下文：当实际采集帧尺寸与已广播 `DisplayTopology` 不一致时重枚举并同步拓扑与输入边界。
pub(super) struct TopologyDriftSync {
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub allow_live_enumerate: bool,
}

/// 生成 250ms 静止感知 ABR 调节循环，并附带零额外任务的采集分辨率漂移自愈核验。
///
/// 设计约束：启动瞬间及每次码率决策落地后，同步调用 `IrohPeerTransport::set_video_target_bitrate_kbps`，
/// 使传输层发送槽位按真实目标码率动态放宽大体积 4K IDR 传输预算，与桌面内嵌被控端组合根保持对称。
pub(super) fn spawn_abr_task(
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    streams: SubordinateDisplayMap,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    drift_sync: TopologyDriftSync,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let initial_kbps = active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bitrate_kbps;
        peer.set_video_target_bitrate_kbps(initial_kbps);
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut last_drift_probe_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    let captured_dims = media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .and_then(HostMediaRunner::captured_display_dimensions);
                    if drift_sync.allow_live_enumerate
                        && let Some((cap_id, cap_w, cap_h)) = captured_dims
                        && last_drift_probe_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                        && drift_sync
                            .orchestrator
                            .displays()
                            .iter()
                            .find(|d| d.id == cap_id)
                            .is_some_and(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                    {
                        last_drift_probe_at = Some(Instant::now());
                        let refreshed = tokio::task::spawn_blocking(|| {
                            CaptureFactory::enumerate_displays().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        if refreshed
                            .iter()
                            .find(|d| d.id == cap_id)
                            .is_some_and(|d| !is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                        {
                            drift_sync
                                .injector
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .update_displays(refreshed.clone());
                            let descriptors = display_infos_to_descriptors(&refreshed);
                            drift_sync.orchestrator.update_displays(descriptors.clone());
                            let _ = webrtc_slot
                                .send_control_prefer_p2p(
                                    &peer,
                                    &ControlMessage::DisplayTopology(descriptors),
                                )
                                .await;
                        }
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer, is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    let maybe_cfg = {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps || diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(ref new_cfg) = maybe_cfg {
                        peer.set_video_target_bitrate_kbps(new_cfg.bitrate_kbps);
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance();
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        if let Some(runner) = media_runner.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                            runner.request_idr();
                        }
                    }
                }
            }
        }
    })
}

/// 先订阅广播再取设备快照，使快照之后的改动在本轮采集器的整个生命周期内都可观察。
fn observe_output_device<'a>(
    selected: &Mutex<Option<String>>,
    changes: &'a Notify,
) -> (Option<String>, tokio::sync::futures::Notified<'a>) {
    let changed = changes.notified();
    let device = selected.lock().unwrap_or_else(|p| p.into_inner()).clone();
    (device, changed)
}

/// 每轮采集共用同一设备变更订阅，以覆盖配置采集器及异步发送数据报期间的热切换。
pub(super) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过无头宿主音频发送泵");
            return;
        }
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let (target_dev, changed) =
                observe_output_device(&selected_output_device, &audio_notify);
            tokio::pin!(changed);
            if target_dev.is_some() {
                let _ = capturer.select_device(target_dev.as_deref());
            }
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = mpsc::channel(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => {
                            if tx.blocking_send(frame).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });

            let mut transport_closed = false;
            loop {
                if !audio_enabled.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = &mut changed => break,
                    maybe = rx.recv() => match maybe {
                        Some(frame) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq: frame.seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            if webrtc_slot
                                .send_datagram_prefer_p2p(&peer_audio, &pkt)
                                .await
                                .is_err()
                            {
                                transport_closed = true;
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            if transport_closed {
                break;
            }
        }
    })
}

#[cfg(test)]
#[path = "../tests/suites/audio_device_change.rs"]
mod audio_device_change;
