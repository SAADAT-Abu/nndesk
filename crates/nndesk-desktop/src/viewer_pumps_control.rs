//! 主控端 Plane 0 控制消息接收任务、剪贴板最新值写入器与远程提权状态判定子模块。
//!
//! @author kongweiguang

#[path = "viewer_pumps_audio.rs"]
mod audio;
#[path = "viewer_pumps_renegotiate.rs"]
mod renegotiate;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    ClipboardPayload, ControlMessage, ShutdownDeadline, StreamNegotiation,
    ports::system::ClipboardPort,
};
use nndesk_media::ViewerMediaRunner;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::info;

pub use audio::ViewerAudioCommand;
pub(super) use audio::spawn_viewer_audio_worker;
use renegotiate::{
    drain_and_stop_secondary_decoders, handle_hot_stream_renegotiation, rebuild_viewer_decoder,
    spawn_service_takeover_auto_reconnect,
};

use super::telemetry::IdrRequestDispatcher;
use crate::{
    shared_peer::now_unix_us, viewer_clock_sync::ClockSyncFilter, viewer_session::LiveViewerSession,
};

/// 主控端 Plane 0 收到远端剪贴板时异步写入本机剪贴板的有界超时，避免阻塞控制流接收循环。
const VIEWER_CLIPBOARD_WRITE_TIMEOUT: Duration = Duration::from_secs(6);

/// 单会话有界“最新值覆盖”本机剪贴板写入器：
/// - 仅保留最新待写载荷，彻底杜绝并发多任务乱序覆盖旧剪贴板与多 MB 大图并发滞留内存；
/// - 绑定会话 `cancel`，断开后不再向本机剪贴板写入残留远端数据。
#[derive(Clone, Default)]
pub(crate) struct LatestClipboardWriter {
    latest: Arc<Mutex<Option<ClipboardPayload>>>,
    notify: Arc<Notify>,
}

impl LatestClipboardWriter {
    /// 非阻塞提交最新远端剪贴板载荷（覆盖尚未落盘的旧值）。
    pub(crate) fn submit(&self, payload: ClipboardPayload) {
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload);
        self.notify.notify_one();
    }

    /// 启动唯一受 `cancel` 约束的有界串行剪贴板写入协程。
    pub(crate) fn spawn_worker(
        &self,
        clip: Arc<dyn ClipboardPort>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let latest = Arc::clone(&self.latest);
        let notify = Arc::clone(&self.notify);
        tokio::spawn(async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let payload = latest.lock().unwrap_or_else(|p| p.into_inner()).take();
                let Some(payload) = payload else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                };
                if cancel.is_cancelled() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::timeout(VIEWER_CLIPBOARD_WRITE_TIMEOUT, clip.write(&payload)) => {}
                }
            }
        })
    }
}

/// Plane 0 控制接收协程共享上下文。
pub(super) struct ViewerControlRxArgs {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<StreamNegotiation>>,
    pub(super) hw_decoder: Arc<AtomicBool>,
    pub(super) reset_recovery_gate: Arc<AtomicBool>,
    pub(super) clock_sync: Arc<ClockSyncFilter>,
    pub(super) idr_dispatcher: IdrRequestDispatcher,
    pub(super) generation: nndesk_domain::SessionGeneration,
    pub(super) cancel: CancellationToken,
}

/// 将麦克风硬件打开与推流启动下沉到独立串行异步任务（由 `voice_op_lock` 保序并受会话 `cancel` 约束），
/// 彻底避免 WASAPI/CoreAudio 设备初始化阻塞 Plane 0 控制接收主循环。
fn spawn_serialized_voice_capture_start(
    session: Arc<LiveViewerSession>,
    action: nndesk_application::SystemControlKind,
    detail: Option<String>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            guard = session.voice_op_lock.lock() => guard,
        };
        if cancel.is_cancelled() {
            return;
        }
        session
            .confirm_and_start_voice_capture(action, detail, cancel)
            .await;
    });
}

/// 判定一条被拒绝的 `InputElevationRequired` 回执是否代表真实键鼠 `SendInput / UIPI` 注入拦截：
/// 保留此兼容辅助函数以兼容旧版远端与单测；新版协议已将主动提权与服务托管切换拆分为
/// `SystemControlKind::EnableHostService` / `HostServiceTakeover`，不再依赖脆弱的中文子串猜测。
pub fn should_activate_uac_warning_for_rejection(detail: Option<&str>) -> bool {
    match detail.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(text) => {
            !text.contains("观看模式")
                && !text.contains("系统服务")
                && (text.contains("UIPI") || text.contains("SendInput"))
        }
    }
}

/// 判定一条 `SystemControlAck` 是否代表被控端即将自重启切入 `NNDeskHostService` 服务托管态（兼容旧版文案回退与新版结构化枚举）。
pub fn should_auto_reconnect_for_service_takeover(detail: Option<&str>) -> bool {
    detail.is_some_and(|text| text.contains("自动切换至服务托管"))
}

/// 生成主控端 Plane 0 控制消息接收任务，完整处理剪贴板、显示器拓扑、光标形状、热切解码器与异常断线收尾。
pub(super) fn spawn_viewer_control_rx(args: ViewerControlRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let clip_writer = args.session.clipboard.clone().map(|clip| {
            let writer = LatestClipboardWriter::default();
            let handle = writer.spawn_worker(clip, args.cancel.clone());
            (writer, handle)
        });
        let mut remote_disconnect_reason: Option<String> = None;
        let mut auto_reconnect_on_service_takeover = false;
        loop {
            let msg = tokio::select! {
                _ = args.cancel.cancelled() => break,
                res = args.transport.recv_control() => match res {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        remote_disconnect_reason = Some("远端主机已关闭控制通道".to_owned());
                        break;
                    }
                    Err(err) => {
                        remote_disconnect_reason = Some(format!("远端控制通道连接中断：{err}"));
                        break;
                    }
                }
            };
            if args.session.diag_router.deliver_control_message(&msg) {
                continue;
            }
            if args.transport.route_p2p_control(&msg) {
                continue;
            }
            match msg {
                ControlMessage::PeerCapabilitiesExt {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                } => {
                    args.session
                        .catalog
                        .capabilities
                        .send_replace(Some(feature_bits));
                    let _ = args.session.orchestrator.update_remote_capabilities_ext(
                        args.generation,
                        nndesk_application::PeerCapabilitiesExtInfo {
                            feature_bits,
                            hw_encode,
                            capture_backend,
                        },
                    );
                    args.session.notify_all_session_windows();
                }
                ControlMessage::RemoteFilesOffered { offer_id, files } => {
                    if args.session.clipboard_sync.load(Ordering::Relaxed) {
                        crate::viewer_virtual_files::mount_offered_remote_files(
                            &args.session,
                            offer_id,
                            files,
                        );
                        args.session.notify_all_session_windows();
                    }
                }
                ControlMessage::ClipboardVirtualFilesOffer {
                    offer_id,
                    withdrawn,
                    entries,
                    ..
                } => {
                    if args.session.clipboard_sync.load(Ordering::Relaxed) {
                        if withdrawn || entries.is_empty() {
                            crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
                        } else {
                            crate::viewer_virtual_files::mount_offered_virtual_tree(
                                &args.session,
                                offer_id,
                                entries,
                            );
                        }
                        args.session.notify_all_session_windows();
                    }
                }
                ControlMessage::AppIconsResponse { icons } => {
                    args.session.catalog.publish_icons(icons)
                }
                ControlMessage::AppsCatalogV2 { apps } => {
                    args.session.update_apps_catalog_v2(apps);
                }
                ControlMessage::StandaloneApps {
                    request_id,
                    apps,
                    error,
                } => {
                    args.session
                        .catalog
                        .publish_standalone(request_id, apps, error);
                }
                ControlMessage::ClipboardUpdate(payload) => {
                    crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
                    args.session.notify_all_session_windows();
                    if args.session.clipboard_sync.load(Ordering::Relaxed)
                        && let Some((ref writer, _)) = clip_writer
                    {
                        writer.submit(payload);
                    }
                }
                ControlMessage::HostInfo {
                    host_os,
                    host_name,
                    capabilities,
                } => {
                    let _ = args.session.orchestrator.update_remote_host_info(
                        args.generation,
                        host_os,
                        Some(host_name.clone()),
                        capabilities,
                    );
                    args.session
                        .notify_remote_host_name(Some(host_os), &host_name);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::DisplayTopology(displays) => {
                    let _ = args
                        .session
                        .orchestrator
                        .update_displays(args.generation, displays);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::CursorShape(shape) => {
                    args.session.record_cursor_shape(shape);
                }
                ControlMessage::DisplayModesList { display_id, modes } => {
                    args.session.update_display_modes(display_id, modes);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::InstalledAppsList { apps } => {
                    args.session.update_installed_apps(apps);
                }
                ControlMessage::AudioDevicesUpdated { .. } => {
                    args.session.notify_all_session_windows();
                }
                ControlMessage::SystemControlAck {
                    action,
                    accepted,
                    detail,
                } => {
                    match action {
                        nndesk_application::SystemControlKind::InputElevationRequired => {
                            if accepted {
                                args.session.uac_warning.store(false, Ordering::Relaxed);
                                if should_auto_reconnect_for_service_takeover(detail.as_deref()) {
                                    auto_reconnect_on_service_takeover = true;
                                }
                            } else if should_activate_uac_warning_for_rejection(detail.as_deref()) {
                                args.session.uac_warning.store(true, Ordering::Relaxed);
                            }
                        }
                        nndesk_application::SystemControlKind::EnableHostService if accepted => {
                            args.session.uac_warning.store(false, Ordering::Relaxed);
                        }
                        nndesk_application::SystemControlKind::HostServiceTakeover if accepted => {
                            args.session.uac_warning.store(false, Ordering::Relaxed);
                            auto_reconnect_on_service_takeover = true;
                        }
                        _ => {}
                    }
                    if action == nndesk_application::SystemControlKind::MuteHostAudio {
                        args.session.apply_host_mute_ack(accepted);
                    }
                    if action == nndesk_application::SystemControlKind::MicPassthrough {
                        if accepted && args.session.is_mic_requested() {
                            spawn_serialized_voice_capture_start(
                                Arc::clone(&args.session),
                                nndesk_application::SystemControlKind::MicPassthrough,
                                detail,
                                args.cancel.clone(),
                            );
                            continue;
                        }
                        args.session.mic_passthrough.store(false, Ordering::Release);
                        if !accepted {
                            args.session.set_mic_requested(false);
                        }
                        args.session.stop_mic_capture_if_idle();
                    }
                    if action == nndesk_application::SystemControlKind::VoiceIntercom {
                        if accepted && args.session.is_voice_intercom_requested() {
                            spawn_serialized_voice_capture_start(
                                Arc::clone(&args.session),
                                nndesk_application::SystemControlKind::VoiceIntercom,
                                detail,
                                args.cancel.clone(),
                            );
                            continue;
                        }
                        args.session.voice_intercom.store(false, Ordering::Release);
                        if !accepted {
                            args.session.set_voice_intercom_requested(false);
                        }
                        args.session.stop_mic_capture_if_idle();
                    }
                    if action == nndesk_application::SystemControlKind::HardwareCodec && accepted {
                        let prefer_hw = args.session.prefer_hardware_decoder();
                        if prefer_hw != args.hw_decoder.load(Ordering::Relaxed) {
                            let codec = args
                                .active_negotiated
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .selected_codec;
                            drain_and_stop_secondary_decoders(&args).await;
                            rebuild_viewer_decoder(&args, codec, prefer_hw).await;
                        }
                    }
                    args.session
                        .push_system_control_ack(nndesk_ui::SystemControlAck {
                            action,
                            accepted,
                            detail,
                        });
                }
                ControlMessage::NegotiateStream(next_neg) => {
                    handle_hot_stream_renegotiation(&args, next_neg).await;
                }
                ControlMessage::Pong {
                    client_ts_us,
                    host_rx_us,
                    ..
                } => {
                    args.clock_sync
                        .record_pong(client_ts_us, host_rx_us, now_unix_us());
                }
                ControlMessage::SessionClosing { reason } => {
                    info!("收到远端会话关闭通知：{reason}");
                    remote_disconnect_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }

        if let Some((_, handle)) = clip_writer {
            handle.abort();
        }
        crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
        if let Some(reason) = remote_disconnect_reason
            && !args.cancel.is_cancelled()
        {
            args.cancel.cancel();
            args.session.reset_voice_state();
            let cleanup_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let mut runners: Vec<ViewerMediaRunner> = args
                .secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain()
                .map(|(_, r)| r)
                .collect();
            if let Some(primary) = args
                .runner_arc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                runners.push(primary);
            }
            for mut runner in runners {
                let remaining = cleanup_deadline.remaining();
                let stop_task = tokio::task::spawn_blocking(move || {
                    let _ = runner.shutdown(cleanup_deadline);
                });
                if !remaining.is_zero() {
                    let _ = tokio::time::timeout(remaining, stop_task).await;
                }
            }
            if args.session.orchestrator.snapshot().generation == args.generation
                && let Ok(closed_snap) = args
                    .session
                    .orchestrator
                    .disconnect(&reason, cleanup_deadline)
                    .await
            {
                // 会话已进入终态断开：清除活跃期 UIPI 横幅标记，避免与终态 `Failed`/`Closed` 模态卡片重叠；
                // 锁屏/安全桌面（0x80070005）的具体可操作引导由终态失败卡片自身呈现。
                args.session.uac_warning.store(false, Ordering::Relaxed);
                if auto_reconnect_on_service_takeover
                    && !args.session.closed_by_user.load(Ordering::Acquire)
                {
                    // 服务托管切换期间进入非破坏 `Reconnecting` 态保留最后一帧，不写入 `remote_failure` 闪现全屏大红框。
                    args.session
                        .service_takeover_reconnecting
                        .store(true, Ordering::Release);
                    args.session.notify_all_session_windows();
                    spawn_service_takeover_auto_reconnect(
                        Arc::clone(&args.session),
                        closed_snap.generation,
                    );
                } else {
                    *args
                        .session
                        .remote_failure
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) =
                        Some((closed_snap.generation, reason));
                    args.session.notify_all_session_windows();
                }
            }
        }
    })
}
