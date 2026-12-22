//! 无头被控端单会话 Plane 0 非阻塞控制消息分发执行器。
//!
//! @author kongweiguang

#[path = "session_control_dispatch.rs"]
mod dispatch;
#[path = "session_control_guard.rs"]
mod guard_ops;
#[path = "session_proactive_push.rs"]
mod proactive_push;

use dispatch::dispatch_authorized_control_side_effects;
pub(crate) use guard_ops::{
    ClipboardTxArgs, SessionControlState, enforce_software_codec_clamp,
    restore_system_control_bounded, spawn_clipboard_tx_task,
};
use guard_ops::{
    HostLatestClipboardWriter, barrier_host_clipboard_before_paste,
    try_intercept_blocking_display_msg,
};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    ports::{
        media::{AudioPlayer, EncoderConfig, InputInjector},
        system::HostPowerControlPort,
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, PrivacyScreenMode, SessionId, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::SystemControlKind;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{DiagProbeReplyArgs, reply_diag_probe_request},
    session_control_os::new_async_op_lock,
    session_media_reconfig::{
        cleanup_voice_state_on_disconnect, spawn_primary_encoder_recovery_watcher,
    },
    session_pumps::{SessionPumpDeps, subordinate::SubordinateDisplayMap},
    session_vclip_bridge::HostVirtualClipboardMount,
    shared_peer::now_unix_us,
};

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) app: Option<crate::session_pumps::app::AppPump>,
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) webrtc_slot: WebRtcSessionSlot,
    pub(crate) webrtc_ctrl_rx: mpsc::Receiver<ControlMessage>,
    pub(crate) file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub(crate) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(crate) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(crate) ext_replied: AtomicBool,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub(crate) clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::session_pumps::clip_bulk::ClipGate>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) voice_intercom_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) active_hw_encode: Arc<AtomicBool>,
    pub(crate) capture_backend: &'static str,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) reclaim_notify: CancellationToken,
    pub(crate) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(crate) input_uipi_blocked: Arc<AtomicBool>,
    /// 启动时主屏媒体运行器的可恢复编码故障监听接收端（由控制任务立即接管）。
    pub(crate) primary_recovery_rx: Option<nndesk_media::HostEncoderRecoveryReceiver>,
}

/// 供非阻塞 Plane 0 循环与独立有界后台任务共享的控制上下文。
pub(crate) struct ControlContext {
    pub(crate) app: Option<crate::session_pumps::app::AppPump>,
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) webrtc_slot: WebRtcSessionSlot,
    pub(crate) file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub(crate) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(crate) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(crate) ext_replied: AtomicBool,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub(crate) clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::session_pumps::clip_bulk::ClipGate>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) voice_intercom_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) active_hw_encode: Arc<AtomicBool>,
    pub(crate) capture_backend: &'static str,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) reclaim_notify: CancellationToken,
    pub(crate) display_op_lock: AsyncMutex<()>,
    pub(crate) runner_op_lock: AsyncMutex<()>,
    /// 每会话发射互斥锁：串行化正常 Tracked ACK 发送与主动安全状态推送的采样/入队。
    pub(crate) security_ack_tx_lock: Arc<AsyncMutex<()>>,
    /// 会话级主动安全状态推送邮箱；正常 ACK 成功清理陈旧脏标记后由此发布。
    pub(crate) proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox,
    /// 主屏运行器单调代次，防止旧运行器故障降级新运行器。
    pub(crate) primary_runner_generation: Arc<std::sync::atomic::AtomicU64>,
    /// 恢复候选耗尽后可观测终态。
    pub(crate) primary_recovery_exhausted: Arc<AtomicBool>,
    pub(crate) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(crate) input_uipi_blocked: Arc<AtomicBool>,
}

impl From<ControlRxArgs> for ControlContext {
    fn from(args: ControlRxArgs) -> Self {
        let primary_runner_generation = args.subordinate_runners.primary_runner_generation_handle();
        if !args
            .control_state
            .prefer_hardware_codec
            .load(Ordering::SeqCst)
        {
            let _ = args
                .orchestrator
                .set_session_hardware_codec(args.session_id, false);
        }
        Self {
            deps: args.deps,
            peer: args.peer,
            webrtc_slot: args.webrtc_slot,
            file_guard: args.file_guard,
            virtual_clip_shelf: args.virtual_clip_shelf,
            vclip_mount: args.vclip_mount,
            ext_replied: args.ext_replied,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            clipboard_sync_enabled: args.clipboard_sync_enabled,
            clipboard_outbound: args.clipboard_outbound,
            clip_gate: args.clip_gate,
            audio_enabled: args.audio_enabled,
            selected_output_device: args.selected_output_device,
            selected_input_device: args.selected_input_device,
            audio_notify: args.audio_notify,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            voice_intercom_enabled: args.voice_intercom_enabled,
            mic_player: args.mic_player,
            control_state: args.control_state,
            system_control: args.system_control,
            media_runner: args.media_runner,
            subordinate_runners: args.subordinate_runners,
            runner_bridge_cancel: args.runner_bridge_cancel,
            injector: args.injector,
            abr: args.abr,
            active_enc_cfg: args.active_enc_cfg,
            active_codec: args.active_codec,
            active_hw_encode: args.active_hw_encode,
            capture_backend: args.capture_backend,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            video_free: args.video_free,
            app: args.app,
            cancel: args.cancel,
            reclaim_notify: args.reclaim_notify,
            display_op_lock: new_async_op_lock(),
            runner_op_lock: new_async_op_lock(),
            security_ack_tx_lock: Arc::new(AsyncMutex::new(())),
            proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox::default(),
            primary_runner_generation,
            primary_recovery_exhausted: Arc::new(AtomicBool::new(false)),
            voice_op_lock: args.voice_op_lock,
            input_uipi_blocked: args.input_uipi_blocked,
        }
    }
}

/// 统一隐私同步与捕获策略重试工作线程；与桌面端共用同一循环和诚实回滚语义。
fn spawn_cursor_privacy_watch(ctx: Arc<ControlContext>) -> JoinHandle<()> {
    let cursor = ctx.subordinate_runners.cursor_registry();
    let map = ctx.subordinate_runners.clone();
    let system_control = Arc::clone(&ctx.system_control);
    let cancel = ctx.cancel.clone();
    tokio::spawn(
        crate::session_pumps::session_cursor::run_capture_reconciliation_worker(
            cursor,
            move || system_control.effective_privacy_mode() != PrivacyScreenMode::Off,
            move || map.reconcile_all_cursor_captures(),
            cancel,
            Duration::from_millis(100),
        ),
    )
}

/// 被控端在注入键盘输入前等待刚提交的剪贴板写入落盘的有界预算，避免 `Ctrl+V` 抢在异步写盘前执行。
const HOST_CLIPBOARD_BEFORE_INPUT_WAIT: Duration = Duration::from_millis(300);

/// 仅按键按下与文本注入需要与剪贴板同步保序；按键释放不等待，避免修饰键迟释卡键。
fn is_keyboard_injection_message(msg: &ControlMessage) -> bool {
    matches!(
        msg,
        ControlMessage::InputReliable(
            nndesk_protocol::ReliableInputEvent::Key {
                state: nndesk_protocol::KeyState::Pressed,
                ..
            } | nndesk_protocol::ReliableInputEvent::UnicodeText { .. }
        ) | ControlMessage::AppWindowInput {
            event: nndesk_protocol::AppWindowInputEvent::Key {
                state: nndesk_protocol::KeyState::Pressed,
                ..
            } | nndesk_protocol::AppWindowInputEvent::Text { .. },
            ..
        } | ControlMessage::AppWindowInputEpoch {
            event: nndesk_protocol::AppWindowInputEvent::Key {
                state: nndesk_protocol::KeyState::Pressed,
                ..
            } | nndesk_protocol::AppWindowInputEvent::Text { .. },
            ..
        }
    )
}

/// 生成单会话 Plane 0 非阻塞可靠控制消息接收任务。
/// 在显示操作快速路径前按握手用途过滤，避免绕过应用层权限。
pub(crate) fn spawn_control_rx_task(mut args: ControlRxArgs) -> JoinHandle<()> {
    let mut webrtc_ctrl_rx = std::mem::replace(&mut args.webrtc_ctrl_rx, mpsc::channel(1).1);
    let primary_recovery_rx = args.primary_recovery_rx.take();
    let ctx = Arc::new(ControlContext::from(args));
    let cursor_privacy_task =
        (!ctx.video_free).then(|| spawn_cursor_privacy_watch(Arc::clone(&ctx)));
    let push_mailbox = ctx.proactive_push_mailbox.clone();
    let push_worker = proactive_push::spawn_proactive_security_push_worker(
        Arc::clone(&ctx),
        push_mailbox.clone(),
    );
    let push_mailbox_cb = push_mailbox.clone();
    let push_guard =
        nndesk_infrastructure::platform::PrivacyStatePushRegistration::new(Arc::new(move || {
            push_mailbox_cb.request_sample()
        }));
    let recovery_task = primary_recovery_rx.map(|rx| {
        spawn_primary_encoder_recovery_watcher(
            Arc::clone(&ctx),
            rx,
            ctx.primary_runner_generation
                .load(std::sync::atomic::Ordering::Acquire),
        )
    });
    tokio::spawn(async move {
        let _push_guard = push_guard;
        let _push_worker = push_worker;
        let mut clip_writer = if ctx.app.is_none() {
            ctx.clipboard.clone().map(|clip| {
                let token = ctx.cancel.child_token();
                let writer = HostLatestClipboardWriter::default();
                let handle = writer.spawn_worker(clip, token.clone());
                (writer, handle, token)
            })
        } else {
            None
        };
        // 独立单所有权 QUIC Plane 0 读取任务：避免非取消安全的 `recv_control()` 在 `select!` 中被 WebRTC 帧打断破坏帧边界。
        let (quic_ctrl_tx, mut quic_ctrl_rx) = mpsc::channel::<ControlMessage>(256);
        let peer_quic_reader = Arc::clone(&ctx.peer);
        let quic_reader_task = tokio::spawn(async move {
            while let Ok(Some(msg)) = peer_quic_reader.recv_control().await {
                if quic_ctrl_tx.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let mut handled_closing = false;
        let mut webrtc_open = true;
        loop {
            let msg = tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                maybe_p2p = webrtc_ctrl_rx.recv(), if webrtc_open => match maybe_p2p {
                    Some(ControlMessage::P2pUpgradeSignal(_)) => continue,
                    Some(msg) => msg,
                    None => {
                        webrtc_open = false;
                        continue;
                    }
                },
                received = quic_ctrl_rx.recv() => match received {
                    Some(msg) => msg,
                    None => break,
                }
            };

            if !ctx.peer.connection_purpose().allows_host_control(&msg) {
                continue;
            }
            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = ctx.webrtc_slot.try_enqueue_or_p2p(
                    &ctx.peer,
                    ControlMessage::Pong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                    },
                );
                continue;
            }
            if let ControlMessage::DiagProbeRequest {
                probe_id,
                client_send_us,
                echo_bytes,
                ..
            } = msg
            {
                reply_diag_probe_request(
                    &ctx.peer,
                    Some(&ctx.webrtc_slot),
                    DiagProbeReplyArgs {
                        probe_id,
                        client_send_us,
                        echo_bytes,
                        hw_encode: ctx.active_hw_encode.load(Ordering::Relaxed),
                        capture_backend: ctx.capture_backend,
                        missing_permissions: ctx.system_control.capabilities().missing_permissions,
                    },
                );
                continue;
            }

            if try_intercept_blocking_display_msg(&ctx, &msg) {
                continue;
            }

            let closing = matches!(msg, ControlMessage::SessionClosing { .. });
            // 主控端 `Ctrl+V` 前抢发的 ClipboardUpdate 与后续按键位于同一 FIFO 控制流，这里只需等异步
            // 剪贴板写入落盘即可以严格先后次序注入粘贴，而同流其他消息（Ping/SessionClosing）仍保持非阻塞。
            if ctx.granted_mode == AccessMode::FullControl
                && is_keyboard_injection_message(&msg)
                && let Some((writer, _, _)) = clip_writer.as_ref()
                && !barrier_host_clipboard_before_paste(
                    writer,
                    &ctx.cancel,
                    HOST_CLIPBOARD_BEFORE_INPUT_WAIT,
                )
                .await
            {
                // 会话已取消：断开后绝不允许任何迟到按键被注入。
                break;
            }
            let is_interactive_input_msg = matches!(
                msg,
                ControlMessage::InputReliable(ref ev)
                    if !matches!(ev, nndesk_protocol::ReliableInputEvent::ReleaseAllModifiers)
            );
            let mut media_profile_transaction = None;
            let handle_res = match &msg {
                ControlMessage::UpdateProfile(profile) => ctx
                    .orchestrator
                    .handle_profile_update_control(ctx.session_id, profile)
                    .map(|tx| media_profile_transaction = Some(tx)),
                _ => {
                    let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
                    ctx.orchestrator
                        .handle_control_message(ctx.session_id, &msg, &mut **inj)
                }
            };
            if let Err(err) = handle_res {
                debug!(session_id = %ctx.session_id, "Control message handling was rejected or failed: {err}");
                if is_interactive_input_msg
                    && ctx.granted_mode == AccessMode::FullControl
                    && matches!(err, nndesk_application::AppError::PermissionDenied(_))
                    && !ctx.input_uipi_blocked.swap(true, Ordering::AcqRel)
                {
                    enqueue_system_control_ack(
                        &ctx.peer,
                        &ctx.webrtc_slot,
                        SystemControlKind::InputElevationRequired,
                        false,
                        Some(err.to_string()),
                    );
                } else if matches!(msg, ControlMessage::MobileViewportFitRequest { .. }) {
                    let _ = ctx.webrtc_slot.try_enqueue_or_p2p(
                        &ctx.peer,
                        ControlMessage::MobileViewportFitAck {
                            active: false,
                            user_overridden: false,
                            detail: Some(err.to_string()),
                        },
                    );
                } else if let Some((action, request_seq)) = match &msg {
                    ControlMessage::TrackedSetPrivacyMode { request_seq, .. } => {
                        Some((SystemControlKind::PrivacyScreen, *request_seq))
                    }
                    ControlMessage::TrackedLockRemoteInput { request_seq, .. } => {
                        Some((SystemControlKind::LockRemoteInput, *request_seq))
                    }
                    _ => None,
                } {
                    let owner = format!("host-session:{}", ctx.session_id.0);
                    send_system_control_ack_tracked(
                        &ctx.peer,
                        &ctx.webrtc_slot,
                        &ctx.system_control,
                        &ctx.proactive_push_mailbox,
                        &ctx.security_ack_tx_lock,
                        TrackedSystemAckRequest {
                            action,
                            owner: Some(&owner),
                            request_seq,
                            accepted: false,
                            detail: Some(err.to_string()),
                        },
                    )
                    .await;
                } else if let Some(kind) = system_control_kind_for(&msg) {
                    enqueue_system_control_ack(
                        &ctx.peer,
                        &ctx.webrtc_slot,
                        kind,
                        false,
                        Some(err.to_string()),
                    );
                }
                if closing {
                    handled_closing = true;
                    break;
                }
                continue;
            }
            if is_interactive_input_msg && ctx.input_uipi_blocked.swap(false, Ordering::AcqRel) {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::InputElevationRequired,
                    true,
                    None,
                );
            }

            if ctx.app.is_some() && matches!(&msg, ControlMessage::ClipboardUpdate(_)) {
                let epoch = ctx.clip_gate.token();
                if clip_writer
                    .as_ref()
                    .is_some_and(|(_, _, token)| token.is_cancelled())
                    && let Some((_, handle, _)) = clip_writer.take()
                {
                    handle.abort();
                }
                if clip_writer.is_none()
                    && let (Some(token), Some(clip)) = (epoch, ctx.clipboard.clone())
                {
                    let writer = HostLatestClipboardWriter::default();
                    let handle = writer.spawn_worker(clip, token.clone());
                    clip_writer = Some((writer, handle, token));
                }
            }
            dispatch_authorized_control_side_effects(
                &ctx,
                clip_writer.as_ref().map(|(w, _, _)| w),
                msg,
                media_profile_transaction,
            );

            if closing {
                handled_closing = true;
                break;
            }
        }
        quic_reader_task.abort();
        if let Some(task) = cursor_privacy_task {
            task.abort();
        }
        if let Some((_, handle, token)) = clip_writer {
            token.cancel();
            handle.abort();
        }
        if let Some(app) = &ctx.app {
            if tokio::time::timeout(std::time::Duration::from_secs(2), app.shutdown())
                .await
                .is_err()
            {
                tracing::warn!("Timed out closing the single app session");
            }
            if let Err(error) = ctx
                .orchestrator
                .disconnect_session(
                    ctx.session_id,
                    "app control ended",
                    ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                )
                .await
            {
                tracing::warn!(%error,"Failed to close the app connection");
            }
            ctx.reclaim_notify.cancel();
            if let Some(task) = recovery_task {
                task.abort();
            }
            return;
        }
        ctx.vclip_mount.withdraw();
        let _ = ctx.virtual_clip_shelf.clear_and_withdraw();

        cleanup_voice_state_on_disconnect(
            &ctx.cancel,
            &ctx.voice_op_lock,
            &ctx.mic_passthrough_enabled,
            &ctx.voice_intercom_enabled,
            &ctx.mic_player,
            ctx.deps.audio_endpoint.as_ref(),
        )
        .await;

        if !handled_closing && ctx.granted_mode == AccessMode::FullControl {
            let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        // 必须先 `disconnect_session` 释放虚拟屏/超级屏并重新点亮物理显示器，再还原物理屏原始分辨率与 DPI，
        // 避免超级屏停用物理屏期间 `ChangeDisplaySettingsExW` / CCD 还原失败导致原分辨率永久残留。
        let _ = ctx
            .orchestrator
            .disconnect_session(
                ctx.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;

        restore_system_control_bounded(
            Arc::clone(&ctx.system_control),
            Arc::clone(&ctx.control_state),
            handled_closing,
        )
        .await;
        // 严格在释放超级屏并按 `handled_closing` 恢复状态后再唤醒回收器，杜绝 `shutdown()` 抢跑破坏恢复时序与重连宽限期。
        ctx.reclaim_notify.cancel();
        if let Some(task) = recovery_task {
            task.abort();
        }
    })
}

/// 将需要回执的 `ControlMessage` 映射到对应的 `SystemControlKind`。
fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. }
        | ControlMessage::SetPrivacyMode { .. }
        | ControlMessage::TrackedSetPrivacyMode { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::LockRemoteInput { .. } | ControlMessage::TrackedLockRemoteInput { .. } => {
            Some(SystemControlKind::LockRemoteInput)
        }
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::DetachVirtualDisplay { .. } => {
            Some(SystemControlKind::DetachVirtualDisplay)
        }
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetVoiceIntercom { .. } => Some(SystemControlKind::VoiceIntercom),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        ControlMessage::RequestInputElevation => Some(SystemControlKind::EnableHostService),
        _ => None,
    }
}

/// 带请求序号的权威系统控制回执请求参数（合并 action/owner/序号/结果）。
pub(crate) struct TrackedSystemAckRequest<'a> {
    pub(crate) action: SystemControlKind,
    pub(crate) owner: Option<&'a str>,
    pub(crate) request_seq: u64,
    pub(crate) accepted: bool,
    pub(crate) detail: Option<String>,
}

/// 发送带请求序号的权威系统控制回执，携带被控端账本中的真实生效模式与恢复责任。
pub(crate) async fn send_system_control_ack_tracked(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    system_control: &Arc<dyn HostPowerControlPort>,
    mailbox: &proactive_push::ProactiveSecurityMailbox,
    ack_tx_lock: &Arc<AsyncMutex<()>>,
    reply: TrackedSystemAckRequest<'_>,
) {
    // 与主动推送重试任务共享每会话发射锁：采样快照、发送正常 ACK、清理陈旧脏标记原子串行，
    // 防止序号 0 主动推送插队重发早于正常 ACK 的旧快照。
    let _tx_guard = ack_tx_lock.lock().await;
    let action = reply.action;
    let observed_generation = mailbox.sample_generation_for(action);
    let live_snapshot = proactive_push::snapshot_from_port(system_control.as_ref());
    let recovery_pending = match action {
        SystemControlKind::PrivacyScreen => live_snapshot.privacy_recovery_pending,
        SystemControlKind::LockRemoteInput => match reply.owner {
            Some(owner) => system_control.input_lock_recovery_pending_for_owner(owner),
            None => live_snapshot.input_lock_recovery_pending,
        },
        _ => false,
    };
    let message = ControlMessage::SystemControlAckTracked {
        action,
        request_seq: reply.request_seq,
        accepted: reply.accepted,
        effective_privacy_mode: live_snapshot.effective_privacy_mode,
        input_locked: live_snapshot.input_locked,
        recovery_pending,
        detail: reply.detail,
    };
    let sent = webrtc_slot
        .send_control_prefer_p2p(peer, &message)
        .await
        .is_ok();
    if sent {
        mailbox.acknowledge_tracked_ack(action, live_snapshot, observed_generation);
    }
}

/// 非阻塞有序入队 `ControlMessage::SystemControlAck`（WebRTC P2P 就绪时优先走 `nndesk-ctrl`）。
pub(crate) fn enqueue_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot.try_enqueue_or_p2p(
        peer,
        ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        },
    );
}

pub(crate) async fn send_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot
        .send_control_prefer_p2p(
            peer,
            &ControlMessage::SystemControlAck {
                action,
                accepted,
                detail,
            },
        )
        .await;
}
