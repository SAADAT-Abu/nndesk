//! 主控端热流重协商、解码器平滑重建与被控端切入高权限系统服务后的自动有界重连辅助模块（`viewer_pumps_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, IdrReason, ShutdownDeadline, StreamNegotiation};
use nndesk_domain::{SessionGeneration, SessionPhase};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use tracing::{info, warn};

use super::ViewerControlRxArgs;
use crate::{
    viewer_pumps::{
        VIEWER_DECODE_QUEUE_DEPTH,
        telemetry::{bind_decoder_idr_callback, spawn_decoder_runner_blocking},
    },
    viewer_session::LiveViewerSession,
};

/// 后台服务托管自动重连单飞 RAII 守卫，确保退出或取消时必然归零。
struct AutoReconnectFlightGuard(Arc<LiveViewerSession>);

impl Drop for AutoReconnectFlightGuard {
    /// 退出自动重连循环时释放单飞守卫并清除过渡重连态。
    fn drop(&mut self) {
        self.0
            .auto_reconnect_in_flight
            .store(false, Ordering::Release);
        self.0
            .service_takeover_reconnecting
            .store(false, Ordering::Release);
    }
}

/// 被控端切换至高权限 `NNDeskHostService` 托管期间的主控端自动重连退避序列（累计退避 ~19.4s，
/// 覆盖 Windows SCM 启动服务、身份移交 Worker 重启与中继重连窗口，彻底消除 10.4s 过短导致的误报超时）。
pub const SERVICE_TAKEOVER_RETRY_DELAYS_MS: [u64; 9] =
    [400, 1000, 1500, 2000, 2500, 3000, 3000, 3000, 3000];

/// 被控端回发 `HostServiceTakeover` 并主动退出旧宿主交接身份期间，
/// 在独立后台任务中以单飞守卫和递增退避执行无破坏自动重连（保留最后一帧 + 顶缘重连条，绝不闪现大红框失败卡）。
///
/// 设计原因、约束与取舍：
/// - 通过 `auto_reconnect_in_flight` 防止重复启动多个并发重连协程；
/// - 若用户已关闭窗口（`closed_by_user`）或连接已处于活跃/手动建链中（`Streaming | ConnectingTransport | Authenticating | NegotiatingStream`），立即退让绝不强拆正常会话；
/// - 若遇 `AppError::AuthFailed` 或 9 轮退避（累计 ~19.4s）全部失败，才显式落回 `remote_failure` 并通知界面展示可操作重试。
pub(in crate::viewer_pumps) fn spawn_service_takeover_auto_reconnect(
    session: Arc<LiveViewerSession>,
    failed_generation: SessionGeneration,
) {
    if session
        .auto_reconnect_in_flight
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    tokio::spawn(async move {
        let _guard = AutoReconnectFlightGuard(Arc::clone(&session));
        let mut last_err: Option<String> = None;

        for delay_ms in SERVICE_TAKEOVER_RETRY_DELAYS_MS {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if session.closed_by_user.load(Ordering::Acquire) {
                return;
            }
            let raw_phase = session.orchestrator.snapshot().phase;
            if matches!(
                raw_phase,
                SessionPhase::Streaming
                    | SessionPhase::ConnectingTransport
                    | SessionPhase::Authenticating
                    | SessionPhase::NegotiatingStream
            ) {
                return;
            }

            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(6));
            match session
                .reconnect_and_restart("The host switched to elevated system service hosting; reconnecting automatically", deadline)
                .await
            {
                Ok(_) => {
                    info!("After the host switched to elevated system service hosting, the controller reconnected automatically");
                    session
                        .service_takeover_reconnecting
                        .store(false, Ordering::Release);
                    session.notify_all_session_windows();
                    return;
                }
                Err(AppError::AuthFailed(err)) => {
                    warn!("After the host switched to the system service, the automatic reconnect needs authentication again: {err}");
                    last_err = Some(format!(
                        "The host switched to the elevated system service. Please verify again and reconnect: {err}"
                    ));
                    break;
                }
                Err(err) => {
                    if session.closed_by_user.load(Ordering::Acquire) {
                        return;
                    }
                    last_err = Some(err.to_string());
                    // 单轮重试失败期间继续保持非破坏 `Reconnecting` 态等待下一轮退避。
                    session
                        .service_takeover_reconnecting
                        .store(true, Ordering::Release);
                    session.notify_all_session_windows();
                }
            }
        }

        if !session.closed_by_user.load(Ordering::Acquire)
            && session.orchestrator.snapshot().phase == SessionPhase::Closed
        {
            session
                .service_takeover_reconnecting
                .store(false, Ordering::Release);
            let final_gen = session
                .orchestrator
                .snapshot()
                .generation
                .max(failed_generation);
            let reason = last_err.unwrap_or_else(|| {
                "Automatic reconnect timed out after the host switched to the elevated system service. Click reconnect to retry".to_owned()
            });
            *session
                .remote_failure
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some((final_gen, reason));
            session.notify_all_session_windows();
        }
    });
}

/// 处理远端下发的最新 `NegotiateStream`：同步权威协商参数并唤醒窗口，若编码标准变化则平滑重建主/副屏解码线程。
pub(super) async fn handle_hot_stream_renegotiation(
    args: &ViewerControlRxArgs,
    next_neg: StreamNegotiation,
) {
    let prev_codec = {
        let mut guard = args
            .active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = guard.selected_codec;
        *guard = next_neg.clone();
        prev
    };
    args.session.audio_enabled.store(
        next_neg.audio_enabled && args.session.enable_audio_playback,
        Ordering::Relaxed,
    );
    if next_neg.width > 0 && next_neg.height > 0 {
        args.session
            .actual_width
            .store(next_neg.width, Ordering::Relaxed);
        args.session
            .actual_height
            .store(next_neg.height, Ordering::Relaxed);
    }
    args.session.sync_profile_from_negotiated(&next_neg);
    let _ = args
        .session
        .orchestrator
        .update_negotiated(args.generation, next_neg.clone());
    args.session.notify_all_session_windows();

    let prefer_hw = args.session.prefer_hardware_decoder();
    let hw_pref_changed = args
        .last_applied_prefer_hw
        .swap(prefer_hw, Ordering::AcqRel)
        != prefer_hw;
    let actual_codec = args
        .runner_arc
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|runner| {
            let stats = runner.stats();
            stats.decoder_codec.or(stats.active_codec)
        });
    let active_codec = actual_codec.unwrap_or(prev_codec);
    if next_neg.selected_codec == active_codec && !hw_pref_changed {
        // 数据面已先于控制面完成跨编码切换时，迟到的 NegotiateStream 只同步会话模型，不再拆解工作解码器。
        return;
    }

    rebuild_viewer_decoder(args, next_neg.selected_codec, prefer_hw).await;
    if hw_pref_changed {
        // 用户硬解偏好变化时，独立副屏解码器也必须脱离旧偏好重建；仅重建主屏
        // 会让副屏 H.264 硬件解码器继续锁定硬件会话。
        rebuild_secondary_decoders(args, prefer_hw).await;
    }
    info!(
        from = ?active_codec,
        to = ?next_neg.selected_codec,
        is_hw = args.hw_decoder.load(Ordering::Relaxed),
        "The controller rebuilt the decoder smoothly with the hot negotiation"
    );
}

/// 按当前会话硬解偏好重建全部活跃独立副屏解码器，保留各副屏真实编码标准并立即请求新 IDR。
/// 构造新运行器成功后才替换旧实例，构造失败时保留旧管线继续工作。
pub(crate) async fn rebuild_secondary_decoders(args: &ViewerControlRxArgs, prefer_hw: bool) {
    let fallback_codec = args
        .active_negotiated
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .selected_codec;
    let targets: Vec<(u16, nndesk_domain::VideoCodecKind)> = args
        .secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|(&display_id, runner)| {
            let stats = runner.stats();
            (
                display_id,
                stats
                    .decoder_codec
                    .or(stats.active_codec)
                    .unwrap_or(fallback_codec),
            )
        })
        .collect();
    for (display_id, codec) in targets {
        if args.cancel.is_cancelled() {
            return;
        }
        let (_, mut new_runner) = match spawn_decoder_runner_blocking(codec, prefer_hw).await {
            Ok(rebuilt) => rebuilt,
            Err(err) => {
                warn!(
                    display_id,
                    ?codec,
                    "Rebuilding the secondary display decoder with the new hardware decoding preference failed; keeping the old runner: {err}"
                );
                continue;
            }
        };
        if args.cancel.is_cancelled() {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = new_runner.shutdown(stop_deadline);
            })
            .await;
            return;
        }
        let new_slot = new_runner.latest_frame_slot();
        bind_decoder_idr_callback(&new_runner, &args.idr_dispatcher, Some(display_id));
        let (old_runner, orphan_runner) = {
            let mut map = args
                .secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(slot) = map.get_mut(&display_id) {
                (Some(std::mem::replace(slot, new_runner)), None)
            } else {
                (None, Some(new_runner))
            }
        };
        if let Some(mut old_runner) = old_runner {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = old_runner.shutdown(stop_deadline);
            })
            .await;
            args.session.bind_display_slot(display_id, new_slot);
            args.idr_dispatcher
                .request(Some(display_id), IdrReason::DecoderReset);
        } else if let Some(mut orphan_runner) = orphan_runner {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = orphan_runner.shutdown(stop_deadline);
            })
            .await;
        }
    }
}

/// 在专用阻塞线程中平滑重建主控端主解码运行器，重置参考链守卫并主动请求 IDR。
/// 先在旧运行器存活时构建新运行器（创建失败则退回按首包懒启动），避免重建失败导致视频死亡。
pub(super) async fn rebuild_viewer_decoder(
    args: &ViewerControlRxArgs,
    codec: nndesk_domain::VideoCodecKind,
    prefer_hw: bool,
) {
    let rebuilt = tokio::task::spawn_blocking(move || {
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        match DecoderFactory::create(codec, prefer_hw) {
            Ok((backend, decoder)) => {
                let runner =
                    ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
                Ok::<_, AppError>((backend.is_hardware(), runner))
            }
            Err(err) => {
                warn!(?codec, "Controller hot decoder rebuild failed; switching to lazy start on the first packet: {err}");
                let runner = ViewerMediaRunner::spawn_lazy(
                    prefer_hw,
                    VIEWER_DECODE_QUEUE_DEPTH,
                    Some(pool),
                )?;
                Ok::<_, AppError>((false, runner))
            }
        }
    })
    .await;

    match rebuilt {
        Ok(Ok((is_hw, mut new_runner))) => {
            if args.cancel.is_cancelled() {
                let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = new_runner.shutdown(stop_deadline);
                })
                .await;
                return;
            }
            let new_slot = new_runner.latest_frame_slot();
            bind_decoder_idr_callback(&new_runner, &args.idr_dispatcher, None);
            args.session.bind_latest_slot(new_slot);
            let old_runner = args
                .runner_arc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .replace(new_runner);
            if let Some(mut old_runner) = old_runner {
                let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = old_runner.shutdown(stop_deadline);
                })
                .await;
            }
            args.hw_decoder.store(is_hw, Ordering::Relaxed);
            args.reset_recovery_gate.store(true, Ordering::Release);
            args.idr_dispatcher.request(None, IdrReason::DecoderReset);
            for did in args.session.detached_display_ids() {
                args.idr_dispatcher
                    .request(Some(did), IdrReason::DecoderReset);
            }
        }
        Ok(Err(err)) => warn!(?codec, "Controller hot decoder rebuild failed: {err}"),
        Err(err) => warn!(
            ?codec,
            "The controller hot decoder rebuild task failed: {err}"
        ),
    }
}
