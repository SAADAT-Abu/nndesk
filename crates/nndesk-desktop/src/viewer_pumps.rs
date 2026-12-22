//! 主控端实时会话四平面后台接收泵：
//! - Plane 2 视频帧接收、单连接多屏按 `display_id` 独立解码器分流、`StreamReset` 即时 0ms IDR 恢复；
//! - `800ms` 交互无帧看门狗自动补发 `RequestIdr`；
//! - Plane 0 控制流、Plane 1 真 Opus 自适应抗抖动播放 + AEC3 参考流及 500ms 真实编解码耗时遥测。
//!
//! @author kongweiguang

#[path = "viewer_pumps_control.rs"]
mod control;
#[path = "viewer_pumps_telemetry.rs"]
mod telemetry;
#[path = "viewer_pumps_termination.rs"]
mod termination;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, IdrReason, ViewerSessionSnapshot,
    ports::media::{AudioFrame, EncodedFrame},
    tools::VirtualClipboardShelf,
};
use nndesk_domain::AccessMode;
use nndesk_media::ViewerMediaRunner;
use nndesk_protocol::{DatagramPacket, FrameFlags};
use nndesk_transport::VideoRecvEvent;
use tokio_util::sync::CancellationToken;

pub(crate) use control::{LatestClipboardWriter, barrier_clipboard_before_paste};
pub use control::{
    ViewerAudioCommand, should_activate_uac_warning_for_rejection,
    should_auto_reconnect_for_service_takeover,
};
use control::{ViewerControlRxArgs, spawn_viewer_control_rx};
pub use telemetry::{
    FIRST_FRAME_IDR_RETRY_CAP, FrameRecoveryDecision, H264FallbackGate, ViewerFrameRecoveryGate,
    build_h264_fallback_profile, first_frame_idr_retry_delay, resolve_measured_rtt_ms,
    update_telemetry_ewma_ms,
};
use telemetry::{
    IdrRequestDispatcher, SecondaryFrameDispatch, TelemetryTaskArgs, bind_decoder_idr_callback,
    dispatch_to_secondary_decoder, recv_next_video_event, run_first_frame_idr_retry_loop,
    spawn_decoder_runner_blocking, spawn_telemetry_and_watchdog_task, update_frame_encode_timing,
};
use termination::ViewerTerminationCoordinator;

use crate::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::{ActiveViewerPipelines, LiveViewerSession},
    viewer_wire_seq::DisplayWireSeqTracker,
};

/// 主控端解码输入队列深度：留足 8 帧突发吸收余量，避免高刷微抖动误丢中间 P 帧。
pub(crate) const VIEWER_DECODE_QUEUE_DEPTH: usize = 8;

/// 已归因的断链仅阻塞本屏；无法归因时才同步重置全部参考链，避免误解码。
fn recover_stream(
    display_id: Option<u16>,
    primary_id: u16,
    primary: &mut ViewerFrameRecoveryGate,
    secondary: &mut HashMap<u16, ViewerFrameRecoveryGate>,
    sequences: &mut DisplayWireSeqTracker,
    rtt_ms: u64,
    now: Instant,
) -> bool {
    if let Some(target) = display_id {
        sequences.reset_display(target);
        let gate = if target == primary_id {
            primary
        } else {
            secondary.entry(target).or_default()
        };
        gate.on_submit_dropped(rtt_ms, now)
    } else {
        sequences.clear();
        let mut request = primary.on_submit_dropped(rtt_ms, now);
        for gate in secondary.values_mut() {
            request |= gate.on_submit_dropped(rtt_ms, now);
        }
        request
    }
}

#[cfg(test)]
#[path = "../tests/suites/viewer_recovery_teardown.rs"]
mod recovery_teardown_tests;
#[cfg(test)]
#[path = "../tests/suites/viewer_recovery.rs"]
mod recovery_tests;

/// 将视频接收通道的终止结果分类为可读原因：正常事件返回 `None`，
/// 意外 EOF 或传输错误必须返回可上报原因，绝不能折叠为静默退出导致 UI 永久等待首帧。
pub(super) fn video_stream_termination_reason(
    result: &Result<Option<VideoRecvEvent>, AppError>,
) -> Option<String> {
    match result {
        Ok(Some(_)) => None,
        Ok(None) => {
            Some("The remote stopped sending video; the connection was interrupted".to_owned())
        }
        Err(err) => Some(format!("Failed to receive the remote video: {err}")),
    }
}

/// 仅消费队列中已归因的重置事件，避免无参回调在下一帧再次清空其他屏幕的参考链。
pub(crate) async fn start_viewer_pipelines(
    session: &Arc<LiveViewerSession>,
    snapshot: &ViewerSessionSnapshot,
) -> Result<ActiveViewerPipelines, AppError> {
    let transport = session.orchestrator.active_transport().ok_or_else(|| {
        AppError::InvalidState(
            "No active transport handle after the session link was established".to_owned(),
        )
    })?;
    let negotiated = snapshot.negotiated.clone().ok_or_else(|| {
        AppError::InvalidState(
            "No stream negotiation parameters after the session link was established".to_owned(),
        )
    })?;

    let cancel = CancellationToken::new();
    let idr_dispatcher = IdrRequestDispatcher::new();
    let (is_hw_decoder, runner) =
        spawn_decoder_runner_blocking(negotiated.selected_codec, session.prefer_hardware_decoder())
            .await?;
    bind_decoder_idr_callback(&runner, &idr_dispatcher, None);
    let hw_decoder = Arc::new(AtomicBool::new(is_hw_decoder));
    session.bind_latest_slot(runner.latest_frame_slot());

    session.audio_enabled.store(
        negotiated.audio_enabled && session.enable_audio_playback,
        Ordering::Relaxed,
    );
    session
        .clipboard_sync
        .store(snapshot.profile.clipboard_sync, Ordering::Relaxed);
    session
        .actual_width
        .store(negotiated.width, Ordering::Relaxed);
    session
        .actual_height
        .store(negotiated.height, Ordering::Relaxed);

    let initial_display_id = snapshot
        .active_display_id
        .or_else(|| snapshot.negotiated.as_ref().map(|neg| neg.display_id))
        .unwrap_or(0);
    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    let secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_negotiated = Arc::new(Mutex::new(negotiated));
    let reset_recovery_gate = Arc::new(AtomicBool::new(false));
    let generation = snapshot.generation;
    let termination = Arc::new(ViewerTerminationCoordinator::new(
        Arc::clone(session),
        generation,
        Arc::clone(&runner_arc),
        Arc::clone(&secondary_decoders),
        cancel.clone(),
    ));
    let rx_bytes_counter = Arc::new(AtomicU64::new(0));
    let clock_sync = Arc::new(ClockSyncFilter::new());
    let encode_timing = Arc::new(EncodeTimingTracker::new());
    let last_decoded_activity_us = Arc::new(AtomicU64::new(now_unix_us()));
    let mut tasks = vec![idr_dispatcher.spawn_worker(Arc::clone(session), cancel.clone())];
    // 建链后立即索要一次首帧 IDR，并在首帧真正解码落槽前按 1s→2s→…→5s 有界重试，
    // 修复初始关键帧丢失或建链竞态导致的永久「等待远端画面」；首帧到达后任务自动退出。
    idr_dispatcher.request(None, IdrReason::InitialSync);
    let first_frame_stop = CancellationToken::new();
    let retry_runner = Arc::clone(&runner_arc);
    let retry_dispatcher = idr_dispatcher.clone();
    let retry_cancel = cancel.clone();
    let retry_first_frame_stop = first_frame_stop.clone();
    tasks.push(tokio::spawn(async move {
        run_first_frame_idr_retry_loop(
            retry_runner,
            retry_cancel,
            retry_first_frame_stop,
            first_frame_idr_retry_delay,
            move || retry_dispatcher.request(None, IdrReason::InitialSync),
        )
        .await;
    }));

    let iroh_peer = session.current_iroh_transport();
    // 预注册主观察屏幕，确保建链 0~500ms 内首批流被 RESET/截断时仍能精确归因到正确 display_id。
    if let Some(peer) = iroh_peer.as_ref() {
        peer.register_expected_video_display(initial_display_id);
        for display_id in session.detached_display_ids() {
            peer.register_expected_video_display(display_id);
        }
    }

    let t_video = Arc::clone(&transport);
    let sess_video = Arc::clone(session);
    let r_video = Arc::clone(&runner_arc);
    let sec_video = Arc::clone(&secondary_decoders);
    let neg_video = Arc::clone(&active_negotiated);
    let bytes_video = Arc::clone(&rx_bytes_counter);
    let clock_video = Arc::clone(&clock_sync);
    let enc_timing_video = Arc::clone(&encode_timing);
    let reset_gate_video = Arc::clone(&reset_recovery_gate);
    let idr_video = idr_dispatcher.clone();
    let c_video = cancel.clone();
    let first_frame_stop_video = first_frame_stop.clone();
    let termination_video = Arc::clone(&termination);
    tasks.push(tokio::spawn(async move {
        let mut primary_gate = ViewerFrameRecoveryGate::new();
        let mut secondary_gates: HashMap<u16, ViewerFrameRecoveryGate> = HashMap::new();
        let mut wire_seq = DisplayWireSeqTracker::new();
        loop {
            let recv_event = tokio::select! {
                biased;
                _ = c_video.cancelled() => break,
                res = recv_next_video_event(&t_video, iroh_peer.as_ref()) => match res {
                    Ok(Some(event)) => event,
                    other => {
                        if c_video.is_cancelled()
                            || sess_video.closed_by_user.load(Ordering::Acquire)
                        {
                            break;
                        }
                        let _ = termination_video.handle_video_stream_end(other).await;
                        break;
                    }
                }
            };
            let rtt_ms = clock_video.last_rtt_us() / 1000;
            let now = Instant::now();

            let incoming = match recv_event {
                VideoRecvEvent::StreamReset { display_id } => {
                    let primary_id = sess_video
                        .orchestrator
                        .snapshot()
                        .active_display_id
                        .unwrap_or(initial_display_id);
                    if recover_stream(
                        display_id,
                        primary_id,
                        &mut primary_gate,
                        &mut secondary_gates,
                        &mut wire_seq,
                        rtt_ms,
                        now,
                    ) {
                        let target_display = display_id.or(Some(primary_id));
                        idr_video.request(target_display, IdrReason::PacketLoss);
                    }
                    continue;
                }
                VideoRecvEvent::Frame(frame) => frame,
            };

            if reset_gate_video.swap(false, Ordering::AcqRel) {
                primary_gate.reset_awaiting_idr();
                for gate in secondary_gates.values_mut() {
                    gate.reset_awaiting_idr();
                }
                wire_seq.clear();
            }
            let pkt_display_id = incoming.header.display_id;
            let primary_id = sess_video
                .orchestrator
                .snapshot()
                .active_display_id
                .unwrap_or(initial_display_id);
            if wire_seq
                .observe(pkt_display_id, incoming.header.frame_seq)
                .is_gap()
            {
                // 缺口只归属发生缺口的那块屏：拆出副屏只标记自己的门禁，绝不波及主屏 GoP。
                if sess_video.is_display_detached(pkt_display_id) && pkt_display_id != primary_id {
                    secondary_gates
                        .entry(pkt_display_id)
                        .or_default()
                        .mark_wire_gap();
                } else {
                    primary_gate.mark_wire_gap();
                }
            }
            bytes_video.fetch_add(incoming.payload.len() as u64, Ordering::Relaxed);
            update_frame_encode_timing(&incoming, &enc_timing_video, &clock_video);

            if sess_video.is_display_detached(pkt_display_id) {
                if pkt_display_id == primary_id {
                    let disp = SecondaryFrameDispatch {
                        display_id: pkt_display_id,
                        incoming: incoming.clone(),
                        rtt_ms,
                        now,
                    };
                    dispatch_to_secondary_decoder(
                        &sess_video,
                        &sec_video,
                        &mut secondary_gates,
                        &neg_video,
                        disp,
                        &idr_video,
                    )
                    .await;
                } else {
                    let disp = SecondaryFrameDispatch {
                        display_id: pkt_display_id,
                        incoming,
                        rtt_ms,
                        now,
                    };
                    dispatch_to_secondary_decoder(
                        &sess_video,
                        &sec_video,
                        &mut secondary_gates,
                        &neg_video,
                        disp,
                        &idr_video,
                    )
                    .await;
                    continue;
                }
            }

            let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
            let decoder_errored = r_video
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
            let mut request_idr = if decoder_errored && !is_keyframe {
                primary_gate.on_submit_dropped(rtt_ms, now)
            } else {
                false
            };
            let decision = primary_gate.on_multiplexed_frame(is_keyframe, rtt_ms, now);
            request_idr |= decision.request_idr;
            if decision.submit_to_decoder {
                let submitted = r_video
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|runner| {
                        runner.try_submit_encoded(EncodedFrame {
                            header: incoming.header,
                            payload: incoming.payload,
                        })
                    });
                if !submitted {
                    request_idr |= primary_gate.on_submit_dropped(rtt_ms, now);
                }
                let decoded_any = !first_frame_stop_video.is_cancelled()
                    && r_video
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|runner| runner.stats().decoded_frames > 0);
                if decoded_any {
                    first_frame_stop_video.cancel();
                }
            }
            if request_idr {
                idr_video.request(None, IdrReason::PacketLoss);
            }
        }
    }));

    tasks.push(spawn_viewer_control_rx(ViewerControlRxArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        last_applied_prefer_hw: Arc::new(AtomicBool::new(session.prefer_hardware_decoder())),
        secondary_decoders: Arc::clone(&secondary_decoders),
        reset_recovery_gate: Arc::clone(&reset_recovery_gate),
        clock_sync: Arc::clone(&clock_sync),
        idr_dispatcher: idr_dispatcher.clone(),
        generation,
        cancel: cancel.clone(),
        termination: Arc::clone(&termination),
    }));

    let audio_frame_tx = if session.enable_audio_playback {
        let (tx, frame_tx) = ViewerAudioCommand::spawn_worker_split(
            session.selected_local_audio_output_device(),
            Arc::clone(&session.aec_reference_tap),
        );
        let frame_tx = frame_tx.with_generation(generation.0);
        *session
            .audio_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(tx);
        Some(frame_tx)
    } else {
        None
    };
    let mut last_audio_drop_report = 0u64;
    let t_dgram = Arc::clone(&transport);
    let clock_dgram = Arc::clone(&clock_sync);
    let enc_timing_dgram = Arc::clone(&encode_timing);
    let c_dgram = cancel.clone();
    let session_dgram = Arc::clone(session);
    tasks.push(tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = c_dgram.cancelled() => break,
                res = t_dgram.recv_datagram() => match res {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) => break,
                    Err(AppError::Protocol(_)) => {
                        // 只有单包线缆/协议解码失败可跳过；传输终态必须交给会话重连逻辑。
                        continue;
                    }
                    Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } => {
                    let volume = session_dgram.audio_volume();
                    if !session_dgram.audio_enabled.load(Ordering::Relaxed)
                        || volume <= f32::EPSILON
                    {
                        continue;
                    }
                    if let Some(frame_tx) = &audio_frame_tx {
                        // 独立可丢弃音频帧队列：满时丢弃最旧陈旧帧保留最新帧并显式计数，不阻塞控制命令。
                        let _ = frame_tx.try_send_frame(
                            AudioFrame {
                                seq,
                                timestamp_us,
                                sample_rate: nndesk_media::STREAM_AUDIO_SAMPLE_RATE,
                                channels,
                                frame_ms,
                                payload,
                            },
                            volume,
                        );
                        let dropped_now = frame_tx.dropped_frames();
                        if dropped_now != last_audio_drop_report {
                            last_audio_drop_report = dropped_now;
                            tracing::debug!(
                                dropped_audio_frames = dropped_now,
                                "The controller audio frame queue is full; dropped the oldest stale frame to keep the latest audio"
                            );
                        }
                    }
                }
                DatagramPacket::TelemetryPong {
                    client_ts_us,
                    host_rx_us,
                    host_encode_us,
                    ..
                } => {
                    clock_dgram.record_pong(client_ts_us, host_rx_us, now_unix_us());
                    enc_timing_dgram.on_telemetry_pong(host_encode_us);
                }
                _ => {}
            }
        }
    }));

    let local_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    if let Some(clipboard) = session.clipboard.clone()
        && snapshot.access_mode == AccessMode::FullControl
    {
        let local_clip_shelf = Arc::clone(&local_clip_shelf);
        tasks.push(
            crate::virtual_clip_bridge::spawn_viewer_virtual_file_bulk_rx_task(
                Arc::clone(&transport),
                Arc::clone(&session.file_transfer),
                Arc::clone(&local_clip_shelf),
                cancel.clone(),
            ),
        );
        let t_clip = Arc::clone(&transport);
        let c_clip = cancel.clone();
        let sess_clip = Arc::clone(session);
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            let mut last_polled_seq: Option<u64> = None;
            let mut last_files_seq: Option<u64> = None;
            // 出站去重必须绑定远端覆写代次：否则本地重新复制回原内容会被当成“已发送”永久静默。
            let mut last_sent: Option<(u64, blake3::Hash)> = None;
            loop {
                tokio::select! {
                    _ = c_clip.cancelled() => break,
                    _ = interval.tick() => {
                        if !sess_clip.clipboard_sync.load(Ordering::Relaxed) {
                            continue;
                        }
                        let seq_before = clipboard.change_sequence();
                        if seq_before.is_some() && seq_before == last_polled_seq {
                            continue;
                        }
                        if let Some(sys_clip) = sess_clip.system_clipboard()
                            && let Some(remote_ext) = sess_clip.orchestrator.remote_capabilities_ext()
                            && remote_ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE)
                        {
                            let sc = Arc::clone(&sys_clip);
                            let sh = Arc::clone(&local_clip_shelf);
                            let cancelled = c_clip.clone();
                            let ext_for_msg = remote_ext.clone();
                            // 文件游标按会话独立：Desktop 与 RemoteApp 并发轮询同一剪贴板端口时不得互相吞掉 Explorer 复制。
                            let cursor = last_files_seq;
                            let offer = tokio::task::spawn_blocking(move || {
                                let mut cursor = cursor;
                                let paths = match sc.poll_changed_files_since(&mut cursor) {
                                    Ok(paths) => paths,
                                    Err(error) => {
                                        tracing::warn!(%error, "Failed to read the controller clipboard file; waiting for the next round to retry");
                                        None
                                    }
                                };
                                let message = paths.filter(|paths| !paths.is_empty()).and_then(|paths| {
                                    let snap = sh.offer_paths(&paths);
                                    if cancelled.is_cancelled() {
                                        sh.clear_and_withdraw();
                                        None
                                    } else {
                                        snap.to_control_message_for_peer(&ext_for_msg, false)
                                    }
                                });
                                (cursor, message)
                            })
                            .await;
                            if let Ok((cursor, message)) = offer {
                                last_files_seq = cursor;
                                if let Some(offer_msg) = message {
                                    match send_clipboard_control(&t_clip, &c_clip, "clipboard_offer", &offer_msg).await {
                                        nndesk_application::ClipboardDelivery::Sent => {
                                            last_polled_seq = seq_before;
                                            if let Some(seq) = seq_before {
                                                sess_clip.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                            }
                                            continue;
                                        }
                                        nndesk_application::ClipboardDelivery::Failed => continue,
                                        nndesk_application::ClipboardDelivery::Cancelled => break,
                                    }
                                }
                            }
                        }
                        match clipboard.read().await {
                            Ok(Some(payload)) => {
                                local_clip_shelf.clear_and_withdraw();
                                if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
                                    // 超限载荷必须在入队前拦截：让异步组帧失败会把整条轮询链路打死。
                                    tracing::warn!(
                                        bytes = nndesk_application::clipboard_payload_len(&payload),
                                        "The controller clipboard payload exceeds the single frame budget; skipping sync this round"
                                    );
                                    last_polled_seq = seq_before;
                                    continue;
                                }
                                let digest = fast_clipboard_payload_hash(&payload);
                                if sess_clip.clipboard_outbound.is_duplicate(last_sent, digest) {
                                    last_polled_seq = seq_before;
                                    if let Some(seq) = seq_before {
                                        sess_clip.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                    }
                                    continue;
                                }
                                match send_clipboard_control(
                                    &t_clip,
                                    &c_clip,
                                    "clipboard_update",
                                    &ControlMessage::ClipboardUpdate(payload),
                                )
                                .await
                                {
                                    nndesk_application::ClipboardDelivery::Sent => {
                                        last_sent = Some((sess_clip.clipboard_outbound.generation(), digest));
                                        last_polled_seq = seq_before;
                                        if let Some(seq) = seq_before {
                                            sess_clip.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                        }
                                    }
                                    nndesk_application::ClipboardDelivery::Failed => {}
                                    nndesk_application::ClipboardDelivery::Cancelled => break,
                                }
                            }
                            Ok(None) => {
                                last_polled_seq = seq_before;
                                if let Some(seq) = seq_before {
                                    sess_clip.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "Failed to read the controller clipboard; waiting for the next round to retry");
                            }
                        }
                    }
                }
            }
        }));
    }

    tasks.push(spawn_telemetry_and_watchdog_task(TelemetryTaskArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        rx_bytes_counter,
        clock_sync,
        encode_timing,
        last_decoded_activity_us,
        idr_dispatcher,
        generation,
        cancel: cancel.clone(),
        first_frame_stop: first_frame_stop.clone(),
    }));

    Ok(ActiveViewerPipelines {
        local_clip_shelf,
        cancel,
        decoder_runner: runner_arc,
        secondary_decoders,
        tasks,
    })
}

/// 计算剪贴板载荷的快速原始字节 `blake3` 哈希（不触发二次 PNG 解码，配合 `ClipboardPort::poll_changed` 零冗余去重）。
fn fast_clipboard_payload_hash(
    payload: &nndesk_application::ports::system::ClipboardPayload,
) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    match payload {
        nndesk_application::ports::system::ClipboardPayload::Text(text) => {
            hasher.update(b"T:");
            hasher.update(text.as_bytes());
        }
        nndesk_application::ports::system::ClipboardPayload::ImagePng(png) => {
            hasher.update(b"I:");
            hasher.update(png);
        }
    }
    hasher.finalize()
}

/// 投递一帧剪贴板控制消息并结构化记录可恢复失败：只有会话取消才允许停止轮询任务。
async fn send_clipboard_control(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    cancel: &CancellationToken,
    action: &'static str,
    message: &ControlMessage,
) -> nndesk_application::ClipboardDelivery {
    let (outcome, error) =
        nndesk_application::deliver_clipboard_control(transport.as_ref(), cancel, message).await;
    if let Some(error) = error {
        tracing::warn!(%error, action, "Failed to deliver the clipboard control frame; keeping the poll to retry next tick");
    }
    outcome
}
