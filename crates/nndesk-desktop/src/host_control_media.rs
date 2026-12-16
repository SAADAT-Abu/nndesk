//! 桌面内嵌被控端媒体管线热重配、单连接副屏订阅与虚拟麦克风自动路由执行器（`host_control` 子模块）：
//! - **M1 闭环**：`UpdateProfile` 始终向主控端回发权威 `ControlMessage::NegotiateStream(clamped)`，彻底根除
//!   修改帧率/音频开关或被主控端 240ms 快照覆盖导致的 UI 假状态；
//! - **M2 单连接多屏**：`SubscribeDisplay` / `UnsubscribeDisplay` 在单会话内去重启停从属 `HostMediaRunner`；
//! - **M4 虚拟麦克风与语音对讲拆分**：虚拟麦克风严格校验同家族成对虚拟声卡并拒绝静默公放，
//!   扬声器语音对讲独立外放且与虚拟麦克风互斥。
//!
//! @author kongweiguang

#[path = "host_control_mic.rs"]
mod mic_ops;

pub use mic_ops::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
pub(super) use mic_ops::{
    spawn_mic_passthrough_op, spawn_rebind_virtual_mic_op, spawn_voice_intercom_op,
};

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, SystemControlKind, negotiate_stream_for_display,
    ports::media::EncoderConfig, resolve_h264_profile_hint,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use nndesk_media::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig};
use tracing::{info, warn};

use super::{
    ControlRxContext, build_clamped_stream_profile, enforce_software_codec_clamp,
    send_system_control_ack,
};
use crate::{
    host_net_diag::build_host_peer_capabilities_ext,
    host_pumps::subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest},
    host_service::start_host_media_runner_with_meta,
};

/// 异步处理 `SubscribeDisplay`：若与当前主屏相同则仅补发 IDR，否则启动去重从属 `HostMediaRunner`。
pub(super) fn spawn_subscribe_display_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    _profile: StreamProfile,
) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        let active_primary = ctx.orchestrator.active_display_id(ctx.session_id);
        if active_primary == Some(display_id) {
            if let Some(runner) = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
            return;
        }
        let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let base_cfg = ctx
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let displays = ctx.orchestrator.displays();
        let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
        if let Err(err) = ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer_ctrl,
                &ctx.cancel_ctrl,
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
            warn!(session_id = %ctx.session_id, display_id, "启动从属副屏编码管线失败：{err}");
        }
    });
}

/// 异步处理 `UnsubscribeDisplay`：停止并回收指定独立副屏的从属 `HostMediaRunner`（绝不断主会话）。
pub(super) fn spawn_unsubscribe_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        ctx.peer_ctrl.release_display(display_id);
    });
}

/// 异步串行执行 `SetHardwareCodec`：更新硬/软编偏好并重新按会话请求档位仲裁格式，同步主/副屏 `HostMediaRunner`。
pub(super) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        if enabled && let Some(block_reason) = nndesk_media::hardware_codec_block_reason() {
            warn!(
                session_id = %ctx.session_id,
                reason = %block_reason,
                "被控端当前硬件编解码受全局护盾拦截，诚实拒绝远端开启硬件编解码请求"
            );
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(block_reason),
            )
            .await;
            return;
        }
        let prev_prefer_hw = ctx.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let prev_saved_hw = *ctx
            .saved_hw_format
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let record_opt = ctx
            .orchestrator
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == ctx.session_id);
        let display_id = record_opt.as_ref().map_or(0, |r| r.active_display_id);
        let mut desired_profile = record_opt
            .map(|r| r.current_profile)
            .unwrap_or_else(StreamProfile::balanced);

        if !enabled && prev_prefer_hw {
            let fmt = if prev_codec != VideoCodecKind::H264
                || prev_cfg.chroma != ChromaSubsampling::Yuv420
                || prev_cfg.color_depth != ColorDepth::Bit8
            {
                (prev_codec, prev_cfg.chroma, prev_cfg.color_depth)
            } else {
                (
                    desired_profile.preferred_codec,
                    desired_profile.chroma,
                    desired_profile.color_depth,
                )
            };
            *ctx.saved_hw_format
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(fmt);
        } else if enabled
            && !prev_prefer_hw
            && let Some((saved_codec, saved_chroma, saved_depth)) = ctx
                .saved_hw_format
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            && desired_profile.preferred_codec == VideoCodecKind::H264
            && desired_profile.chroma == ChromaSubsampling::Yuv420
            && desired_profile.color_depth == ColorDepth::Bit8
        {
            desired_profile.preferred_codec = saved_codec;
            desired_profile.chroma = saved_chroma;
            desired_profile.color_depth = saved_depth;
        }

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
        let audio_on = ctx.audio_enabled.load(Ordering::Relaxed);
        next_neg.audio_enabled = audio_on;
        next_neg.true_opus_enabled = audio_on;
        let target_codec = next_neg.selected_codec;

        match rebuild_desktop_media_runner(&ctx, target_codec, target_cfg.clone(), display_id).await
        {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = target_codec;
                *ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = target_cfg.clone();
                let _ = ctx
                    .orchestrator
                    .set_session_hardware_codec(ctx.session_id, enabled);
                ctx.subordinate_runners
                    .sync_all_runners(
                        &ctx.deps,
                        &ctx.peer_ctrl,
                        &ctx.cancel_ctrl,
                        SyncSubordinatesRequest {
                            codec: target_codec,
                            base_cfg: &target_cfg,
                            peer_caps: &ctx.peer_capabilities,
                            displays: &displays,
                            prefer_hw: enabled,
                        },
                    )
                    .await;
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer_ctrl,
                        &ControlMessage::NegotiateStream(next_neg),
                    )
                    .await;
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::HardwareCodec,
                    true,
                    None,
                )
                .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "热切换硬软编码偏好失败：{err}");
                ctx.prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                *ctx.saved_hw_format
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = prev_saved_hw;
                let _ = ctx
                    .orchestrator
                    .set_session_hardware_codec(ctx.session_id, prev_prefer_hw);
                if !ctx.cancel_ctrl.is_cancelled() {
                    let _ =
                        rebuild_desktop_media_runner(&ctx, prev_codec, prev_cfg, display_id).await;
                }
                send_system_control_ack(
                    &ctx.peer_ctrl,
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

/// 异步串行执行 `UpdateProfile` 能力交集钳制热重配，严格遵守软编偏好并同步主/副屏运行器与权威 `NegotiateStream`。
pub(super) fn spawn_hot_profile_update_op(ctx: Arc<ControlRxContext>, profile: StreamProfile) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        ctx.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
        if !prefer_hw {
            if profile.preferred_codec != VideoCodecKind::H264
                || profile.chroma != ChromaSubsampling::Yuv420
                || profile.color_depth != ColorDepth::Bit8
            {
                *ctx.saved_hw_format
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) =
                    Some((profile.preferred_codec, profile.chroma, profile.color_depth));
            }
        } else {
            *ctx.saved_hw_format
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }

        let displays = ctx.orchestrator.displays();
        let mut clamped = ctx
            .orchestrator
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == ctx.session_id)
            .map(|r| r.negotiated)
            .unwrap_or_else(|| {
                let host_caps = ctx.orchestrator.host_capabilities();
                let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
                negotiate_stream_for_display(
                    &profile,
                    None,
                    &ctx.peer_capabilities,
                    &host_caps,
                    &displays,
                    active_id,
                )
            });
        enforce_software_codec_clamp(&mut clamped, prefer_hw);

        ctx.audio_enabled.store(
            clamped.audio_enabled && ctx.deps.enable_audio_capture,
            Ordering::Relaxed,
        );
        let clamped_profile = build_clamped_stream_profile(&profile, &clamped);

        let (prev_codec, prev_chroma, prev_depth, next_cfg) = {
            let mut abr_guard = ctx.abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            abr_guard.reconfigure_from_profile(&clamped_profile);
            let mut cfg_guard = ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            let prev_chroma = cfg_guard.chroma;
            let prev_depth = cfg_guard.color_depth;
            cfg_guard.target_fps = clamped.target_fps;
            cfg_guard.bitrate_kbps = abr_guard.current_bitrate_kbps().clamp(
                clamped_profile.min_bitrate_kbps,
                clamped_profile.max_bitrate_kbps,
            );
            cfg_guard.chroma = clamped.chroma;
            cfg_guard.color_depth = clamped.color_depth;
            let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
            (prev_codec, prev_chroma, prev_depth, cfg_guard.clone())
        };

        if clamped.selected_codec != prev_codec {
            match rebuild_desktop_media_runner(
                &ctx,
                clamped.selected_codec,
                next_cfg.clone(),
                clamped.display_id,
            )
            .await
            {
                Ok(()) => {
                    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                        clamped.selected_codec;
                    ctx.subordinate_runners
                        .sync_all_runners(
                            &ctx.deps,
                            &ctx.peer_ctrl,
                            &ctx.cancel_ctrl,
                            SyncSubordinatesRequest {
                                codec: clamped.selected_codec,
                                base_cfg: &next_cfg,
                                peer_caps: &ctx.peer_capabilities,
                                displays: &displays,
                                prefer_hw,
                            },
                        )
                        .await;
                    info!(
                        session_id = %ctx.session_id,
                        from = ?prev_codec,
                        to = ?clamped.selected_codec,
                        "被控端热切编码器完成，回发最新 NegotiateStream"
                    );
                    let _ = ctx
                        .webrtc_slot
                        .send_control_prefer_p2p(
                            &ctx.peer_ctrl,
                            &ControlMessage::NegotiateStream(clamped),
                        )
                        .await;
                }
                Err(err) => warn!(session_id = %ctx.session_id, "热切编码器失败：{err}"),
            }
            return;
        }

        if let Some(runner) = ctx
            .runner_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && (clamped.chroma != prev_chroma || clamped.color_depth != prev_depth)
        {
            runner.request_idr();
        }
        ctx.subordinate_runners
            .sync_all_runners(
                &ctx.deps,
                &ctx.peer_ctrl,
                &ctx.cancel_ctrl,
                SyncSubordinatesRequest {
                    codec: clamped.selected_codec,
                    base_cfg: &next_cfg,
                    peer_caps: &ctx.peer_capabilities,
                    displays: &displays,
                    prefer_hw,
                },
            )
            .await;
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer_ctrl, &ControlMessage::NegotiateStream(clamped))
            .await;
    });
}

/// 重建时只给主屏单流份额，避免与仍在运行的副屏争用整条连接。
async fn rebuild_desktop_media_runner(
    ctx: &ControlRxContext,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
) -> Result<(), AppError> {
    let old_runner = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    let carry_seq = old_runner
        .as_ref()
        .map_or(1, nndesk_media::HostMediaRunner::next_frame_seq);
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if ctx.cancel_ctrl.is_cancelled() {
        return Err(AppError::Cancelled(
            "会话已断开，取消媒体管线热重建".to_owned(),
        ));
    }

    let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
    let mut effective_deps = ctx.deps.clone();
    effective_deps.prefer_hardware_encoder = prefer_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

    let media_config = HostMediaConfig {
        initial_display_id: display_id,
        target_fps: next_cfg.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    }
    .with_initial_frame_seq(carry_seq)
    .with_backpressure_token(ctx.peer_ctrl.video_send_backpressure_token(display_id));
    let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
    let h264_hint = resolve_h264_profile_hint(&ctx.peer_capabilities);
    let mut started = start_host_media_runner_with_meta(
        &effective_deps,
        codec,
        ctx.subordinate_runners.primary_config(next_cfg),
        h264_hint,
        media_config,
        pool,
        false,
    )
    .await?;
    if ctx.cancel_ctrl.is_cancelled() {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = started.runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Cancelled(
            "会话已断开，回收刚创建的媒体管线".to_owned(),
        ));
    }
    drop(crate::host_pumps::spawn_host_media_fatal_watcher(
        started.runner.fatal_exit_receiver(),
        Arc::clone(&ctx.peer_ctrl),
        Arc::clone(&ctx.orchestrator),
        ctx.session_id,
        ctx.cancel_ctrl.clone(),
    ));
    started.runner.request_idr();
    ctx.active_hw_encode
        .store(started.hw_encode, Ordering::Release);
    let _ = ctx
        .webrtc_slot
        .send_control_prefer_p2p(
            &ctx.peer_ctrl,
            &build_host_peer_capabilities_ext(started.hw_encode, started.capture_backend),
        )
        .await;

    *ctx.encoded_rx_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = started.runner.encoded_receiver().clone();
    *ctx.cursor_rx_slot.lock().unwrap_or_else(|p| p.into_inner()) =
        started.runner.cursor_receiver().clone();
    *ctx.runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
    Ok(())
}
