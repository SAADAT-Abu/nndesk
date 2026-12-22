//! 无头被控端单会话媒体热重配、单连接副屏订阅与虚拟麦克风自动路由执行器。
//!
//! @author kongweiguang

#[path = "session_media_mic.rs"]
mod mic_ops;

include!("session_profile_commit.rs");

pub use mic_ops::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
pub(crate) use mic_ops::{
    spawn_mic_passthrough_op, spawn_rebind_virtual_mic_op, spawn_voice_intercom_op,
};

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, HostMediaProfileTransaction, ShutdownDeadline,
    negotiate_stream_for_display, ports::media::EncoderConfig, resolve_h264_profile_hint,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, CursorMode, StreamProfile, TransportPathKind, VideoCodecKind,
};
use nndesk_media::{
    EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool, HostEncoderRecoveryReceiver,
    HostMediaConfig, HostMediaRunner,
};
use nndesk_protocol::SystemControlKind;
use tracing::warn;

use crate::{
    host_net_diag::build_host_peer_capabilities_ext,
    session_control::{ControlContext, enforce_software_codec_clamp, send_system_control_ack},
    session_pumps::{
        SubscribeDisplayRequest, SyncSubordinatesRequest, spawn_runner_bridges,
        start_host_media_runner_with_request,
    },
};

/// 将热切换 Profile 与真实活跃媒体路径绑定到同一 ABR 状态机，返回编码器应提交的码率与帧率。
///
/// 设计原因：WebRTC 桥活跃时真实媒体路径由 `sample_abr_inputs` 给出（可能为 Direct），
/// 而 Iroh 路径可能仍为 Relay；必须复用 ABR 泵同一采样源并调用 `reconfigure_for_path`，
/// 确保 ABR 当前值与编码器配置完全一致且路径切换会清理旧基线，保持无头与桌面宿主语义一致。
fn reconfigure_hot_profile_abr(
    abr: &mut nndesk_transport::AbrController,
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> (u32, u16) {
    abr.reconfigure_for_path(profile, path, rtt_ms);
    (abr.current_bitrate_kbps(), abr.current_fps())
}

/// 提交已通过替代运行器验证的非运行器共享配置；失败路径绝不会调用本函数。
fn commit_profile_non_runner_state(
    ctx: &ControlContext,
    clipboard_sync: bool,
    saved_hw_format: Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>,
    audio_enabled: bool,
    prev_audio: bool,
    abr: nndesk_transport::AbrController,
) {
    *ctx.abr.lock().unwrap_or_else(|p| p.into_inner()) = abr;
    ctx.clipboard_sync_enabled
        .store(clipboard_sync, Ordering::SeqCst);
    *ctx.control_state
        .saved_hw_format
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = saved_hw_format;
    if !clipboard_sync {
        ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
    }
    ctx.audio_enabled.store(audio_enabled, Ordering::SeqCst);
    if prev_audio != audio_enabled {
        ctx.audio_notify.notify_waiters();
    }
}

/// 异步处理单连接副屏订阅 `SubscribeDisplay`。
pub(crate) fn spawn_subscribe_display_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    profile: StreamProfile,
) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel.is_cancelled() {
            return;
        }
        let active_primary = ctx.orchestrator.active_display_id(ctx.session_id);
        let mut cursor_registration = ctx.subordinate_runners.provisional_cursor_guard(display_id);
        let cursor_existed = active_primary == Some(display_id)
            || ctx.subordinate_runners.contains_subordinate(display_id);
        let (_, cursor_changed) = ctx.subordinate_runners.prepare_subordinate_cursor(
            display_id,
            profile.cursor_mode,
            ctx.capture_backend,
        );
        if cursor_existed && cursor_changed {
            ctx.subordinate_runners.apply_cursor_capture_modes().await;
        }
        if active_primary == Some(display_id) {
            if let Some(r) = ctx
                .media_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                r.request_idr();
            }
            cursor_registration.commit();
            return;
        }
        let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let base_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let displays = ctx.orchestrator.displays();
        let prefer_hw = ctx
            .control_state
            .prefer_hardware_codec
            .load(Ordering::SeqCst);
        match ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer,
                &ctx.cancel,
                SubscribeDisplayRequest {
                    display_id,
                    codec,
                    base_cfg: &base_cfg,
                    peer_caps: &ctx.peer_capabilities,
                    displays: &displays,
                    prefer_hw,
                },
            )
            .await
        {
            Ok(()) => cursor_registration.commit(),
            Err(err) => {
                warn!(session_id = %ctx.session_id, display_id, "Failed to start the secondary display encoding pipeline: {err}");
            }
        }
    });
}

/// 异步处理独立副屏窗口关闭退订 `UnsubscribeDisplay`（绝不断主会话）。
pub(crate) fn spawn_unsubscribe_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        // 与订阅/热重配串行化，阻止构造中的订阅在退订后复活已移除副屏。
        let _guard = ctx.runner_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        ctx.peer.release_display(display_id);
    });
}

/// 异步执行 `SetHardwareCodec`：重新按会话请求档位与硬/软编偏好仲裁编码格式，同步主/副屏运行器并回发 `NegotiateStream`。
pub(crate) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel.is_cancelled() {
            return;
        }
        if enabled && let Some(block_reason) = nndesk_media::hardware_codec_block_reason() {
            warn!(
                session_id = %ctx.session_id,
                reason = %block_reason,
                "The system service host's hardware codec is blocked by the global shield; honestly refusing the remote request to enable hardware encoding"
            );
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(block_reason),
            )
            .await;
            return;
        }
        let st = &ctx.control_state;
        let prev_prefer_hw = st.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let (prev_saved_hw, display_id, desired_profile) = {
            let mut saved_guard = st.saved_hw_format.lock().unwrap_or_else(|p| p.into_inner());
            let prev_saved = *saved_guard;
            let record_opt = ctx
                .orchestrator
                .active_sessions()
                .into_iter()
                .find(|r| r.session_id == ctx.session_id);
            let disp_id = record_opt.as_ref().map_or(0, |r| r.active_display_id);
            let mut profile = record_opt
                .map(|r| r.current_profile)
                .unwrap_or_else(StreamProfile::balanced);

            if !enabled && prev_prefer_hw {
                let fmt = if prev_codec != VideoCodecKind::H264
                    || prev_cfg.chroma != ChromaSubsampling::Yuv420
                    || prev_cfg.color_depth != ColorDepth::Bit8
                {
                    (prev_codec, prev_cfg.chroma, prev_cfg.color_depth)
                } else {
                    (profile.preferred_codec, profile.chroma, profile.color_depth)
                };
                *saved_guard = Some(fmt);
            } else if enabled
                && !prev_prefer_hw
                && let Some((c, ch, d)) = saved_guard.take()
                && profile.preferred_codec == VideoCodecKind::H264
                && profile.chroma == ChromaSubsampling::Yuv420
                && profile.color_depth == ColorDepth::Bit8
            {
                profile.preferred_codec = c;
                profile.chroma = ch;
                profile.color_depth = d;
            }
            (prev_saved, disp_id, profile)
        };

        let host_caps = ctx.orchestrator.host_capabilities();
        let displays = ctx.orchestrator.displays();
        let mut next_neg = negotiate_stream_for_display(
            &desired_profile,
            None,
            &ctx.peer_capabilities,
            &host_caps,
            &displays,
            Some(display_id),
        );
        enforce_software_codec_clamp(&mut next_neg, enabled);

        let mut target_cfg = prev_cfg.clone();
        if next_neg.width > 0 && next_neg.height > 0 {
            target_cfg.width = next_neg.width;
            target_cfg.height = next_neg.height;
        }
        target_cfg.target_fps = next_neg.target_fps.max(1);
        target_cfg.chroma = next_neg.chroma;
        target_cfg.color_depth = next_neg.color_depth;
        next_neg.initial_bitrate_kbps = target_cfg.bitrate_kbps;
        let audio_on = ctx.audio_enabled.load(Ordering::SeqCst);
        next_neg.audio_enabled = audio_on;
        next_neg.true_opus_enabled = audio_on;
        let target_codec = next_neg.selected_codec;
        let _ = ctx
            .orchestrator
            .set_session_hardware_codec(ctx.session_id, enabled);

        match rebuild_media_runner(
            &ctx,
            target_codec,
            target_cfg.clone(),
            display_id,
            None,
            None,
        )
        .await
        {
            Ok(effective_neg) => {
                let effective_codec = effective_neg.selected_codec;
                let effective_cfg = ctx
                    .active_enc_cfg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                ctx.subordinate_runners
                    .sync_all_runners(
                        &ctx.deps,
                        &ctx.peer,
                        &ctx.cancel,
                        SyncSubordinatesRequest {
                            codec: effective_codec,
                            base_cfg: &effective_cfg,
                            peer_caps: &ctx.peer_capabilities,
                            displays: &displays,
                            prefer_hw: enabled,
                        },
                    )
                    .await;
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer,
                        &ControlMessage::NegotiateStream(effective_neg),
                    )
                    .await;
                send_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::HardwareCodec,
                    true,
                    None,
                )
                .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "Failed to hot switch the session hardware encoding preference: {err}");
                ctx.control_state
                    .prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                *ctx.control_state
                    .saved_hw_format
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = prev_saved_hw;
                let _ = ctx
                    .orchestrator
                    .set_session_hardware_codec(ctx.session_id, prev_prefer_hw);
                send_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::HardwareCodec,
                    false,
                    Some(err.to_string()),
                )
                .await;
            }
        }
    });
}

/// 按候选前完整快照回滚，同时恢复 effective_fallback、协商和保留光标呈现。
async fn rollback_failed_profile_update(ctx: &ControlContext, update: &HostProfileUpdate) {
    if !rollback_profile_update(&ctx.orchestrator, ctx.session_id, update) {
        return;
    }
    ctx.subordinate_runners
        .rollback_cursor_requested_mode(update.tx.snapshot.profile.cursor_mode);
    let restored = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == ctx.session_id)
        .map(|record| record.negotiated);
    if let Some(restored) = restored {
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer, &ControlMessage::NegotiateStream(restored))
            .await;
        // 协商恢复后才重发保留呈现；发布器已直发的消息不会在这里重复发送。
        for message in ctx.subordinate_runners.reannounce_cursor_presentations() {
            let _ = ctx
                .webrtc_slot
                .send_control_prefer_p2p(&ctx.peer, &message)
                .await;
        }
    }
    ctx.subordinate_runners.apply_cursor_capture_modes().await;
}

/// 异步串行执行 `UpdateProfile` 能力交集热重配并始终回发权威 `NegotiateStream`。
/// 事务边界：ABR/音频/剪贴板/保存格式先本地暂存，替代运行器验证成功后才提交，失败零局部变更。
pub(crate) fn spawn_hot_profile_update_op(
    ctx: Arc<ControlContext>,
    tx: HostMediaProfileTransaction,
) {
    let Some(generation) = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == ctx.session_id)
        .map(|record| record.session_generation)
    else {
        warn!(session_id = %ctx.session_id, "The session for the Profile candidate has exited");
        return;
    };
    let update = HostProfileUpdate::new(generation, tx);
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        apply_hot_profile_update(&ctx, &update).await;
    });
}

/// 连接配置仅保存总量，由同步路径统一下发单屏参数。
async fn apply_hot_profile_update(ctx: &Arc<ControlContext>, update: &HostProfileUpdate) {
    let profile = &update.tx.candidate_profile;
    let cursor_change_requested = ctx
        .subordinate_runners
        .cursor_requested_mode_changed(profile.cursor_mode);
    let next_clipboard_sync = profile.clipboard_sync;
    let prefer_hw = ctx
        .control_state
        .prefer_hardware_codec
        .load(Ordering::SeqCst);
    let prev_saved_hw_format = *ctx
        .control_state
        .saved_hw_format
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let next_saved_hw_format = if prefer_hw {
        None
    } else if profile.preferred_codec != VideoCodecKind::H264
        || profile.chroma != ChromaSubsampling::Yuv420
        || profile.color_depth != ColorDepth::Bit8
    {
        Some((profile.preferred_codec, profile.chroma, profile.color_depth))
    } else {
        prev_saved_hw_format
    };

    // B 的编码决策必须使用安装事务时冻结的候选，不能读取被 A 恢复改写的活动协商。
    let mut clamped = update.tx.candidate_negotiation.clone();
    enforce_software_codec_clamp(&mut clamped, prefer_hw);
    let displays = ctx.orchestrator.displays();

    let next_audio = clamped.audio_enabled && ctx.deps.enable_audio_capture;
    let prev_audio = ctx.audio_enabled.load(Ordering::SeqCst);

    let mut clamped_profile = profile.clone();
    clamped_profile.preferred_codec = clamped.selected_codec;
    clamped_profile.target_fps = clamped.target_fps;
    clamped_profile.chroma = clamped.chroma;
    clamped_profile.color_depth = clamped.color_depth;
    clamped_profile.audio_enabled = next_audio;

    let (sample, _) = ctx.webrtc_slot.sample_abr_inputs(&ctx.peer, false);
    let (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr) = {
        let mut next_abr = ctx.abr.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let (bitrate_kbps, fps) = reconfigure_hot_profile_abr(
            &mut next_abr,
            &clamped_profile,
            sample.stats.path_kind,
            sample.stats.rtt_ms,
        );
        let cfg = ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg.chroma;
        let prev_depth = cfg.color_depth;
        let mut next_cfg = cfg.clone();
        next_cfg.width = clamped.width;
        next_cfg.height = clamped.height;
        next_cfg.target_fps = fps.min(clamped.target_fps.max(1));
        next_cfg.bitrate_kbps = bitrate_kbps;
        next_cfg.chroma = clamped.chroma;
        next_cfg.color_depth = clamped.color_depth;
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr)
    };

    if clamped.selected_codec != prev_codec {
        match rebuild_media_runner(
            ctx,
            clamped.selected_codec,
            next_cfg.clone(),
            clamped.display_id,
            cursor_change_requested.then_some(profile.cursor_mode),
            Some(update.clone()),
        )
        .await
        {
            Ok(effective_neg) => {
                if cursor_change_requested {
                    ctx.subordinate_runners
                        .set_cursor_requested_mode(profile.cursor_mode);
                    ctx.subordinate_runners.apply_cursor_capture_modes().await;
                }
                commit_profile_non_runner_state(
                    ctx,
                    next_clipboard_sync,
                    next_saved_hw_format,
                    next_audio,
                    prev_audio,
                    next_abr,
                );
                let effective_cfg = ctx
                    .active_enc_cfg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                ctx.subordinate_runners
                    .sync_all_runners(
                        &ctx.deps,
                        &ctx.peer,
                        &ctx.cancel,
                        SyncSubordinatesRequest {
                            codec: effective_neg.selected_codec,
                            base_cfg: &effective_cfg,
                            peer_caps: &ctx.peer_capabilities,
                            displays: &displays,
                            prefer_hw,
                        },
                    )
                    .await;
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer,
                        &ControlMessage::NegotiateStream(effective_neg),
                    )
                    .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, "The headless host failed to hot switch the encoder; keeping the original runner and rolling back the uncommitted config: {err}");
                rollback_failed_profile_update(ctx, update).await;
            }
        }
        return;
    }

    let committed = match commit_profile_negotiation(
        &ctx.orchestrator,
        ctx.session_id,
        update,
        clamped.clone(),
    ) {
        Ok(committed) => committed,
        Err(err) => {
            warn!(session_id = %ctx.session_id, "The headless host same-encoder hot update commit failed: {err}");
            rollback_failed_profile_update(ctx, update).await;
            return;
        }
    };
    if cursor_change_requested {
        ctx.subordinate_runners
            .set_cursor_requested_mode(profile.cursor_mode);
        ctx.subordinate_runners.apply_cursor_capture_modes().await;
    }
    commit_profile_non_runner_state(
        ctx,
        next_clipboard_sync,
        next_saved_hw_format,
        next_audio,
        prev_audio,
        next_abr,
    );
    *ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = next_cfg.clone();

    if let Some(r) = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        && (clamped.chroma != prev_chroma || clamped.color_depth != prev_depth)
    {
        r.request_idr();
    }
    ctx.subordinate_runners
        .sync_all_runners(
            &ctx.deps,
            &ctx.peer,
            &ctx.cancel,
            SyncSubordinatesRequest {
                codec: committed.selected_codec,
                base_cfg: &next_cfg,
                peer_caps: &ctx.peer_capabilities,
                displays: &displays,
                prefer_hw,
            },
        )
        .await;

    let _ = ctx
        .webrtc_slot
        .send_control_prefer_p2p(&ctx.peer, &ControlMessage::NegotiateStream(committed))
        .await;
}

/// 重建时只给主屏单流份额，避免与仍在运行的副屏争用整条连接。
async fn rebuild_media_runner(
    ctx: &Arc<ControlContext>,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
) -> Result<nndesk_application::StreamNegotiation, AppError> {
    let prefer_hw = ctx
        .control_state
        .prefer_hardware_codec
        .load(Ordering::SeqCst);
    let request = EncoderSelectionRequest::new(
        codec,
        next_cfg,
        prefer_hw,
        ctx.peer_capabilities.supported_codecs.clone(),
        resolve_h264_profile_hint(&ctx.peer_capabilities),
    );
    rebuild_media_runner_with_request(ctx, request, display_id, false, cursor_mode, profile_fence)
        .await
}

/// 按完整候选请求重建主屏运行器，并提交实际生效配置作为唯一协商真值。
/// 新运行器写回共享槽位后立即失效旧 applied 缓存，避免旧实例的配置比较阻止新主屏收预算。
async fn rebuild_media_runner_with_request(
    ctx: &Arc<ControlContext>,
    mut request: EncoderSelectionRequest,
    display_id: u16,
    runtime_recovered: bool,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
) -> Result<nndesk_application::StreamNegotiation, AppError> {
    // 先构建替代运行器，失败时保留原健康媒体管线可直接继续出帧；
    // carry_seq 仅读取旧运行器当前序列，真正切换前不取消旧桥接也不关闭旧编码器。
    let carry_seq = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or(1, HostMediaRunner::next_frame_seq);
    if ctx.cancel.is_cancelled() {
        return Err(AppError::Cancelled("The session disconnected".to_owned()));
    }

    let requested_codec = request.codec;
    let requested_chroma = request.config.chroma;
    let requested_depth = request.config.color_depth;
    let prefer_hw = request.prefer_hardware;
    let connection_cfg = request.config.clone();
    let mut effective_deps = ctx.deps.clone();
    effective_deps.prefer_hardware_encoder = prefer_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

    let fallback_record = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == ctx.session_id)
        .ok_or_else(|| AppError::NotFound(format!("Session {} not found", ctx.session_id)))?;
    // 硬件切换与运行期恢复必须在启动前固定已提交 Profile，pending B 不得被提升。
    let expected_committed_profile = ctx
        .orchestrator
        .committed_host_media_profile(ctx.session_id)
        .map(|snapshot| snapshot.profile)
        .ok_or_else(|| AppError::NotFound(format!("Session {} not found", ctx.session_id)))?;
    request.config = ctx.subordinate_runners.primary_config(request.config);
    let cursor_capture_mode = cursor_mode.map_or_else(
        || ctx.subordinate_runners.primary_cursor_capture_mode(),
        |mode| ctx.subordinate_runners.plan_primary_cursor_mode_for(mode),
    );
    let media_config = HostMediaConfig {
        initial_display_id: display_id,
        target_fps: request.config.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    }
    .with_initial_frame_seq(carry_seq)
    .with_cursor_capture_mode(cursor_capture_mode)
    .with_backpressure_token(ctx.peer.video_send_backpressure_token(display_id));
    let expected_session_generation = fallback_record.session_generation;
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let mut started =
        start_host_media_runner_with_request(&effective_deps, request, media_config, pool).await?;
    if ctx.cancel.is_cancelled() {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = started.runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Cancelled("The session disconnected".to_owned()));
    }
    // 在任何共享 runner、Profile 或 cursor 状态变化前提交权威流配置；失败只回收候选。
    let record = if profile_fence.is_some() {
        // Profile 候选必须基于自己派遣时的协商快照，不能读取后到候选 C 的状态。
        fallback_record.clone()
    } else {
        ctx.orchestrator
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == ctx.session_id)
            .unwrap_or(fallback_record)
    };
    if record.session_generation != expected_session_generation {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = started.runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Conflict(
            "The session generation changed during the rebuild".to_owned(),
        ));
    }
    if !ctx
        .subordinate_runners
        .can_attach_primary_runner(display_id)
    {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = started.runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Conflict(
            "The primary display cursor initial presentation slot is still used by the previous replacement; refusing to commit the replacement config early".to_owned(),
        ));
    }
    let effective = started.effective;
    let negotiation = nndesk_media::apply_effective_format_to_negotiation(
        &record.negotiated,
        requested_codec,
        requested_chroma,
        requested_depth,
        &effective,
        runtime_recovered,
    );
    let commit_result = match profile_fence.as_ref() {
        Some(update) => {
            commit_profile_negotiation(&ctx.orchestrator, ctx.session_id, update, negotiation)
        }
        None => commit_recovery_negotiation(
            &ctx.orchestrator,
            ctx.session_id,
            expected_session_generation,
            &expected_committed_profile,
            negotiation,
        ),
    };
    let negotiation = match commit_result {
        Ok(committed) => committed,
        Err(err) => {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = started.runner.shutdown(stop_deadline);
            })
            .await;
            return Err(err);
        }
    };
    if let Some(mode) = cursor_mode {
        ctx.subordinate_runners.set_cursor_requested_mode(mode);
    }
    let primary_generation = ctx
        .subordinate_runners
        .attach_primary_runner(&started.runner, display_id)
        .ok_or_else(|| {
            AppError::Conflict("The primary display runner expired at commit".to_owned())
        })?;
    drop(crate::session_pumps::spawn_host_media_fatal_watcher(
        started.runner.fatal_exit_receiver(),
        Arc::clone(&ctx.peer),
        Arc::clone(&ctx.orchestrator),
        ctx.session_id,
        ctx.cancel.clone(),
    ));
    let recovery_rx = started.runner.encoder_recovery_receiver();
    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = effective.codec;
    let mut committed_cfg = started.encoder_config.clone();
    committed_cfg.bitrate_kbps = connection_cfg.bitrate_kbps;
    *ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = committed_cfg;
    ctx.active_hw_encode
        .store(effective.hw_accelerated, Ordering::Release);
    started.runner.request_idr();
    let old_bridge = {
        let mut guard = ctx
            .runner_bridge_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut *guard, ctx.cancel.child_token())
    };
    old_bridge.cancel();
    let old_runner = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    // 先写入新运行器并立即重放，再等待旧实例关闭与能力回包，最后才启动新视频桥。
    *ctx.media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
    ctx.subordinate_runners
        .reconcile_cursor_capture_modes()
        .await;
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    let _ = ctx
        .webrtc_slot
        .send_control_prefer_p2p(
            &ctx.peer,
            &build_host_peer_capabilities_ext(effective.hw_accelerated, started.capture_backend),
        )
        .await;
    let active_bridge_cancel = ctx
        .runner_bridge_cancel
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let video_bridge = {
        let runner_guard = ctx.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        let runner = runner_guard.as_ref().expect("replacement runner stored");
        spawn_runner_bridges(
            runner,
            Arc::clone(&ctx.peer),
            ctx.subordinate_runners.clone(),
            active_bridge_cancel.clone(),
            primary_generation,
        )
    };
    drop(video_bridge);
    drop(
        ctx.subordinate_runners
            .spawn_primary_cursor_pump(&active_bridge_cancel),
    );
    ctx.subordinate_runners.invalidate_primary_applied();
    let generation = primary_generation;
    ctx.primary_recovery_exhausted
        .store(false, Ordering::Release);
    drop(spawn_primary_encoder_recovery_watcher(
        Arc::clone(ctx),
        recovery_rx,
        generation,
    ));

    Ok(negotiation)
}

/// 由当前运行态还原主屏权威生效格式，供运行期故障恢复跳过已失败候选。
fn current_effective_format(ctx: &ControlContext) -> EffectiveVideoFormat {
    let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
    let cfg = ctx
        .active_enc_cfg
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut effective = EffectiveVideoFormat::baseline_for(codec, &cfg);
    effective.hw_accelerated = ctx.active_hw_encode.load(Ordering::Acquire);
    effective
}

/// 监听媒体线程持续编码/重配失败，按共享候选链自动降级重建且不修改用户硬编偏好。
pub(crate) fn spawn_primary_encoder_recovery_watcher(
    ctx: Arc<ControlContext>,
    mut rx: HostEncoderRecoveryReceiver,
    generation: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if ctx.cancel.is_cancelled() {
                break;
            }
            let failure = if let Some(failure) = rx.borrow_and_update().clone() {
                failure
            } else {
                tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => break,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        continue;
                    }
                }
            };
            let _guard = ctx.runner_op_lock.lock().await;
            if ctx.cancel.is_cancelled()
                || ctx.primary_runner_generation.load(Ordering::Acquire) != generation
            {
                break;
            }
            let current = current_effective_format(&ctx);
            let cfg = ctx
                .active_enc_cfg
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let prefer_hw = ctx
                .control_state
                .prefer_hardware_codec
                .load(Ordering::SeqCst);
            let request = EncoderSelectionRequest {
                codec: current.codec,
                config: cfg,
                prefer_hardware: prefer_hw,
                peer_supported_codecs: ctx.peer_capabilities.supported_codecs.clone(),
                h264_profile_hint: resolve_h264_profile_hint(&ctx.peer_capabilities),
                resume_after: Some(current),
            };
            let display_id = ctx
                .orchestrator
                .active_sessions()
                .into_iter()
                .find(|r| r.session_id == ctx.session_id)
                .map_or(0, |r| r.negotiated.display_id);
            warn!(
                session_id = %ctx.session_id,
                codec = ?failure.codec,
                kind = failure.kind.as_str(),
                "The primary display encoder keeps failing; trying the next encoder in the candidate chain to recover the session"
            );
            let mut last_err = None;
            let mut recovered = None;
            for attempt in 0..3u8 {
                if ctx.cancel.is_cancelled()
                    || ctx.primary_runner_generation.load(Ordering::Acquire) != generation
                {
                    break;
                }
                match rebuild_media_runner_with_request(
                    &ctx,
                    request.clone(),
                    display_id,
                    true,
                    None,
                    None,
                )
                .await
                {
                    Ok(negotiation) => {
                        recovered = Some(negotiation);
                        break;
                    }
                    Err(err) => {
                        warn!(session_id = %ctx.session_id, attempt, "Runtime encoder recovery failed: {err}");
                        last_err = Some(err);
                        if attempt + 1 < 3 {
                            tokio::select! {
                                _ = ctx.cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                            }
                        }
                    }
                }
            }
            if let Some(negotiation) = recovered {
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer,
                        &ControlMessage::NegotiateStream(negotiation),
                    )
                    .await;
            } else if last_err.is_some() {
                ctx.primary_recovery_exhausted
                    .store(true, Ordering::Release);
                warn!(session_id = %ctx.session_id, "Primary display recovery candidate retries exhausted; the recovery task ended cleanly");
            }
            break;
        }
    })
}

#[cfg(test)]
#[path = "../tests/units/hot_profile_relay.rs"]
mod hot_profile_relay_tests;
