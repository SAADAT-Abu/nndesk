//! 被控端单会话四平面异步泵（主屏/从属副屏视频发送、光标增量、控制指令、Datagram 输入、
//! Plane 3 批量流、双向剪贴板轮询、静止感知 ABR、免视频轻量 Plane 0+3 模式与可热切音频采集）。
//!
//! @author kongweiguang

#[path = "host_standalone_app.rs"]
pub(crate) mod app;
#[path = "../../nndesk-host/src/standalone_clipboard_bulk.rs"]
pub(crate) mod clip_bulk;
#[path = "host_pumps_fatal.rs"]
mod fatal;
#[path = "host_cursor.rs"]
pub(crate) mod host_cursor;
#[path = "host_pumps_running.rs"]
mod running;
#[path = "host_pumps_subordinate.rs"]
pub(crate) mod subordinate;

pub(crate) use fatal::spawn_host_media_fatal_watcher;
pub use running::RunningHostSession;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crossbeam_channel::bounded;
use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord,
    ports::{
        media::{AudioPlayer, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, PrivacyScreenMode};
use nndesk_media::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use host_cursor::PrimaryCursorConfig;
use subordinate::{
    ClipboardTxArgs, DatagramRxArgs, NoopInputInjector, SubordinateDisplayMap, spawn_audio_tx_task,
    spawn_cursor_publisher, spawn_primary_video_bridge,
};

use crate::{
    host_bulk::{BulkRxConfig, DropTargetDirResolver, spawn_bulk_rx_task},
    host_control::{
        ControlRxArgs, HostPowerSessionGuard, build_clamped_stream_profile,
        enforce_software_codec_clamp, spawn_control_rx_task,
    },
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{
        build_host_peer_capabilities_ext, default_platform_capture_backend_label,
        warm_local_net_env_async,
    },
    host_service::{HostRuntimeDeps, start_host_media_runner_with_meta},
};

/// 单会话入站管线共享的桌面宿主回调与跨会话并发守卫参数包（避免超长参数列表并保持调用点自解释）。
pub struct SessionPumpHooks {
    pub config_root: Option<PathBuf>,
    pub viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub drop_target_resolver: Option<DropTargetDirResolver>,
    pub system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub elevation_in_progress: Arc<AtomicBool>,
    pub window_cmd_tx: Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>,
    pub service_adopt_patch_builder: Option<crate::host_service::ServiceAdoptPatchBuilder>,
}

/// 为通过鉴权的单个入站会话拉起受管任务（自动识别免视频流轻量 Plane 0+3 会话与全量多屏桌面会话）。
/// 主副屏共用连接配置并由共享预算分配器驱动；应用连接仅挂控制与剪贴板，不启用桌面编码、全局输入或通用批量通道。
pub async fn spawn_session_pumps(
    deps: &HostRuntimeDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
    hooks: SessionPumpHooks,
) -> Result<RunningHostSession, AppError> {
    let SessionPumpHooks {
        config_root,
        viewport_fit,
        drop_target_resolver,
        system_clipboard,
        preferred_virtual_mic,
        elevation_in_progress,
        window_cmd_tx,
        service_adopt_patch_builder,
    } = hooks;
    let session_cancel = parent_cancel.child_token();
    warm_local_net_env_async(&tokio::runtime::Handle::current());
    let standalone = record.connection_purpose
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    let interactive = record.owns_interactive_slot();
    let video_free = !record.is_desktop_video_session();
    if interactive && !deps.prefer_hardware_encoder {
        let _ = deps
            .orchestrator
            .set_session_hardware_codec(record.session_id, false);
        let n = &mut record.negotiated;
        let before = (n.selected_codec, n.chroma, n.color_depth);
        enforce_software_codec_clamp(n, false);
        if (n.selected_codec, n.chroma, n.color_depth) != before && !session_cancel.is_cancelled() {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(record.negotiated.clone()))
                .await;
        }
    }
    let clamped_profile = build_clamped_stream_profile(&record.initial_profile, &record.negotiated);
    let st = peer.stats();
    let path_kbps = initial_bitrate_for_path(&clamped_profile, st.path_kind, st.rtt_ms);
    let mut abr_cfg = AbrConfig::from_profile(&clamped_profile);
    // 按真实路径与 RTT 的有效边界钳位首帧码率：Relay/Connecting 绝不能被 profile 的
    // `min_bitrate_kbps`（2~10 Mbps）反向抬升，否则启动瞬间即撑爆中继缓冲区。
    let (path_floor_kbps, path_cap_kbps) =
        abr_cfg.effective_path_bitrate_bounds(st.path_kind, st.rtt_ms);
    let initial_bitrate_kbps = path_kbps
        .min(record.negotiated.initial_bitrate_kbps)
        .clamp(path_floor_kbps, path_cap_kbps);
    abr_cfg.initial_bitrate_kbps = initial_bitrate_kbps;

    let enc_cfg = EncoderConfig {
        width: record.negotiated.width,
        height: record.negotiated.height,
        target_fps: record.negotiated.target_fps,
        bitrate_kbps: initial_bitrate_kbps,
        chroma: record.negotiated.chroma,
        color_depth: record.negotiated.color_depth,
        intra_refresh: true,
    };
    let requested_negotiation = record.negotiated.clone();
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg.clone()));
    let media_runner = Arc::new(Mutex::new(None));
    let mut subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&media_runner), Arc::clone(&active_enc_cfg));
    let mut primary_recovery_rx = None;
    let mut tasks = Vec::new();

    let (encoded_rx_slot, injector, initial_hw_encode, capture_backend) = if video_free {
        let (_etx, erx) = bounded(1);
        (
            Arc::new(Mutex::new((erx, 0))),
            Arc::new(Mutex::new(
                Box::new(NoopInputInjector) as Box<dyn InputInjector>
            )),
            deps.prefer_hardware_encoder,
            default_platform_capture_backend_label(),
        )
    } else {
        let planned_cursor_mode =
            subordinate_runners.configure_primary_cursor(PrimaryCursorConfig {
                display_id: record.negotiated.display_id,
                binding_generation: record.session_generation,
                requested_mode: record.current_profile.cursor_mode,
                backend_label: default_platform_capture_backend_label(),
                view_only: record.granted_mode == AccessMode::ViewOnly,
                peer_supported: deps
                    .orchestrator
                    .peer_capabilities_ext(record.session_id)
                    .is_some_and(|caps| caps.supports(nndesk_protocol::FEAT_CURSOR_PRESENTATION)),
                privacy_active: deps.system_control.effective_privacy_mode()
                    != PrivacyScreenMode::Off,
            });
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let media_config = HostMediaConfig {
            initial_display_id: record.negotiated.display_id,
            target_fps: record.negotiated.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            ..HostMediaConfig::default()
        }
        .with_cursor_capture_mode(planned_cursor_mode)
        .with_backpressure_token(peer.video_send_backpressure_token(record.negotiated.display_id));
        let started = start_host_media_runner_with_meta(
            deps,
            record.negotiated.selected_codec,
            enc_cfg.clone(),
            &record.peer_capabilities,
            media_config,
            pool,
            true,
        )
        .await?;
        let primary_generation = subordinate_runners
            .attach_primary_runner(&started.runner, record.negotiated.display_id)
            .ok_or_else(|| {
                AppError::InvalidState(
                    "Failed to mount the primary display cursor runner".to_owned(),
                )
            })?;
        let effective = started.effective;
        let encoder_config = started.encoder_config.clone();
        let next_negotiation = nndesk_media::apply_effective_format_to_negotiation(
            &record.negotiated,
            requested_negotiation.selected_codec,
            requested_negotiation.chroma,
            requested_negotiation.color_depth,
            &effective,
            false,
        );
        let negotiation_changed = next_negotiation.selected_codec
            != record.negotiated.selected_codec
            || next_negotiation.chroma != record.negotiated.chroma
            || next_negotiation.color_depth != record.negotiated.color_depth
            || next_negotiation.adjustment_reasons != record.negotiated.adjustment_reasons;
        record.negotiated = next_negotiation.clone();
        *active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = encoder_config;
        let _ = deps.orchestrator.commit_effective_stream(
            record.session_id,
            record.session_generation,
            next_negotiation.clone(),
        );
        if negotiation_changed && !session_cancel.is_cancelled() {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(next_negotiation))
                .await;
        }
        primary_recovery_rx = Some(started.runner.encoder_recovery_receiver());
        started.runner.request_idr();
        tasks.push(spawn_host_media_fatal_watcher(
            started.runner.fatal_exit_receiver(),
            Arc::clone(&peer),
            Arc::clone(&deps.orchestrator),
            record.session_id,
            session_cancel.clone(),
        ));
        let erx = Arc::new(Mutex::new((
            started.runner.encoded_receiver().clone(),
            primary_generation,
        )));
        let mut inj_box = match started.paired_injector {
            Some(paired) => paired,
            None => (deps.injector_builder)(deps.displays.clone())?,
        };
        inj_box.set_input_owner_session(record.session_id, record.session_generation);
        *media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
        let current_privacy =
            deps.system_control.effective_privacy_mode() != PrivacyScreenMode::Off;
        let _ = subordinate_runners.set_cursor_privacy_active(current_privacy);
        subordinate_runners.reconcile_cursor_capture_modes().await;
        (
            erx,
            Arc::new(Mutex::new(inj_box)),
            started.hw_encode,
            started.capture_backend,
        )
    };

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    // 音视频会话或对端握手中已发送 PeerCapabilitiesExt 的 v3 轻量池立即回发扩展能力；纯单发 RPC 保持静默按需回包。
    let push_initial_ext = interactive
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();
    if push_initial_ext && !session_cancel.is_cancelled() {
        let _ = peer
            .send_control(&build_host_peer_capabilities_ext(
                initial_hw_encode,
                capture_backend,
            ))
            .await;
    }

    let (webrtc_slot, webrtc_ctrl_rx, webrtc_dgram_rx) = WebRtcSessionSlot::new();
    subordinate_runners.attach_webrtc_bridge_slot(webrtc_slot.bridge_arc());
    let (cursor_publisher, cursor_publisher_task) = spawn_cursor_publisher(
        Arc::clone(&peer),
        webrtc_slot.clone(),
        session_cancel.clone(),
    );
    subordinate_runners.attach_cursor_publisher(cursor_publisher);
    tasks.push(cursor_publisher_task);
    if !video_free {
        let primary_idr = Arc::clone(&media_runner);
        let sub_idr = subordinate_runners.clone();
        peer.set_on_display_idr_needed(Arc::new(move |display_id| {
            if !sub_idr.request_idr_for(display_id)
                && let Some(r) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                r.request_idr();
            }
        }));
    }

    let abr = Arc::new(Mutex::new(AbrController::new_for_path(
        abr_cfg.clone(),
        st.path_kind,
        st.rtt_ms,
    )));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_rebind_notify = Arc::new(Notify::new());
    let clipboard_sync = Arc::new(AtomicBool::new(
        interactive && record.initial_profile.clipboard_sync,
    ));
    // 出站去重与入站覆写共享同一代次：远端写入本机剪贴板后必须作废旧出站摘要。
    let clipboard_outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(ref vf) = viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let power_guard = HostPowerSessionGuard::new(Arc::clone(&deps.system_control))
        .with_input_lock_owner(format!("host-session:{}", record.session_id.0))
        .with_viewport_fit(viewport_fit.clone());
    if inherit_viewport_fit {
        power_guard.mark_viewport_fit_touched();
    }
    let file_guard = Arc::new(
        (*crate::host_file_security::build_desktop_file_access_guard(
            config_root.as_deref(),
            &(deps.download_dir_resolver)(),
            record.auth_method,
            deps.allow_file_transfer.load(Ordering::Relaxed),
        ))
        .clone()
        .with_dynamic_assist_toggle(Arc::clone(&deps.allow_file_transfer)),
    );
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let voice_intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let voice_op_lock = Arc::new(AsyncMutex::new(()));

    if !video_free {
        debug!("Mounted the desktop host primary display video and cursor pumps");
        if let Some(task) = subordinate_runners.spawn_primary_cursor_pump(&session_cancel) {
            tasks.push(task);
        }
        spawn_primary_video_bridge(
            &peer,
            &subordinate_runners,
            &encoded_rx_slot,
            &session_cancel,
            &mut tasks,
        );
    }

    let input_uipi_blocked = Arc::new(AtomicBool::new(false));
    let local_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    let clip_gate = Arc::new(clip_bulk::ClipGate::new(
        clipboard_sync.load(Ordering::SeqCst),
    ));
    let vclip_mount = Arc::new(crate::virtual_clip_bridge::DesktopVirtualClipboardMount::new());
    let reclaim_notify = CancellationToken::new();
    let app = standalone.then(|| {
        let shelf = local_clip_shelf.clone();
        let mount = vclip_mount.clone();
        app::AppPump::start(app::Start {
            peer: peer.clone(),
            record: record.clone(),
            orchestrator: Arc::clone(&deps.orchestrator),
            system: deps.system_control.clone(),
            viewport: viewport_fit,
            hardware: deps.prefer_hardware_encoder,
            vram: deps.prefer_vram_zero_copy,
            config: enc_cfg,
            abr: abr_cfg,
            cancel: session_cancel.clone(),
            withdraw: Box::new(move || {
                mount.withdraw();
                shelf.clear_and_withdraw();
            }),
        })
    });
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        app: app.clone(),
        deps: deps.clone(),
        peer_ctrl: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_ctrl_rx,
        drop_target_resolver: drop_target_resolver.clone(),
        file_guard: Arc::clone(&file_guard),
        local_clip_shelf: Arc::clone(&local_clip_shelf),
        vclip_mount: Arc::clone(&vclip_mount),
        ext_replied: AtomicBool::new(push_initial_ext),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        system_clipboard: system_clipboard.clone(),
        system_control: Arc::clone(&deps.system_control),
        power_guard: power_guard.clone(),
        runner_for_ctrl: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        encoded_rx_slot,
        injector_for_ctrl: Arc::clone(&injector),
        abr_for_ctrl: Arc::clone(&abr),
        cfg_for_ctrl: Arc::clone(&active_enc_cfg),
        active_codec,
        active_hw_encode: Arc::clone(&active_hw_encode),
        capture_backend,
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        preferred_virtual_mic,
        audio_rebind_notify: Arc::clone(&audio_rebind_notify),
        clipboard_sync: Arc::clone(&clipboard_sync),
        clipboard_outbound: clipboard_outbound.clone(),
        clip_gate: Arc::clone(&clip_gate),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        voice_op_lock: Arc::clone(&voice_op_lock),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        elevation_in_progress,
        window_cmd_tx,
        service_adopt_patch_builder,
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel_ctrl: session_cancel.clone(),
        reclaim_notify: reclaim_notify.clone(),
        primary_recovery_rx,
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + 反向虚拟麦克风/语音对讲 + 携带编码耗时的 RTT Pong）。
    if standalone {
        tasks.push(clip_bulk::spawn_clipboard_bulk(
            Arc::clone(&peer),
            Arc::clone(&deps.file_transfer),
            Arc::clone(&local_clip_shelf),
            Arc::clone(&clip_gate),
            session_cancel.clone(),
        ));
    }

    if !standalone {
        tasks.push(subordinate::spawn_datagram_rx_task(DatagramRxArgs {
            peer_dgram: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            webrtc_dgram_rx,
            injector_dgram: Arc::clone(&injector),
            runner_dgram: Arc::clone(&media_runner),
            mic_enabled_dgram: Arc::clone(&mic_passthrough_enabled),
            intercom_enabled_dgram: Arc::clone(&voice_intercom_enabled),
            mic_player_dgram: Arc::clone(&mic_player),
            input_uipi_blocked: Arc::clone(&input_uipi_blocked),
            granted_mode: record.granted_mode,
            cancel_dgram: session_cancel.clone(),
        }));

        tasks.push(spawn_bulk_rx_task(BulkRxConfig {
            peer: Arc::clone(&peer),
            file_transfer: Arc::clone(&deps.file_transfer),
            download_dir_resolver: Arc::clone(&deps.download_dir_resolver),
            drop_target_resolver,
            allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
            file_guard: Some(Arc::clone(&file_guard)),
            local_clip_shelf: Some(Arc::clone(&local_clip_shelf)),
            terminal_port: deps.terminal_port.clone(),
            granted_mode: record.granted_mode,
            cancel: session_cancel.clone(),
        }));
    }

    if !video_free {
        tasks.push(subordinate::spawn_abr_loop_task(subordinate::AbrLoopArgs {
            peer_abr: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            streams: subordinate_runners.clone(),
            runner_abr: Arc::clone(&media_runner),
            abr,
            cfg_abr: Arc::clone(&active_enc_cfg),
            session_id: record.session_id,
            orchestrator: Arc::clone(&deps.orchestrator),
            injector: Arc::clone(&injector),
            cancel_abr: session_cancel.clone(),
        }));
    }
    if interactive {
        if let Some(clipboard) = deps.clipboard.clone()
            && record.granted_mode == AccessMode::FullControl
        {
            tasks.push(subordinate::spawn_clipboard_tx_task(ClipboardTxArgs {
                clipboard,
                system_clipboard,
                file_guard: Arc::clone(&file_guard),
                local_clip_shelf: Arc::clone(&local_clip_shelf),
                orchestrator: Arc::clone(&deps.orchestrator),
                session_id: record.session_id,
                allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
                peer_clip: Arc::clone(&peer),
                webrtc_slot: webrtc_slot.clone(),
                clip_enabled: clipboard_sync,
                clipboard_outbound,
                clip_gate: standalone.then(|| Arc::clone(&clip_gate)),
                cancel_clip: session_cancel.clone(),
            }));
        }

        // 8. 可热开关与热切设备的系统音频环回采集发送泵。
        if !video_free && deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                webrtc_slot.clone(),
                audio_enabled,
                selected_output_device,
                audio_rebind_notify,
                session_cancel.clone(),
            ));
        }
    }

    Ok(RunningHostSession {
        app,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free: !interactive,
        peer,
        webrtc_slot,
        cancel: session_cancel,
        reclaim_notify,
        media_runner,
        subordinate_runners,
        injector,
        power_guard,
        audio_endpoint: deps.audio_endpoint.clone(),
        mic_passthrough_enabled,
        voice_intercom_enabled,
        mic_player,
        voice_op_lock,
        local_clip_shelf,
        vclip_mount,
        tasks,
    })
}
