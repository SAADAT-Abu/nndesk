//! 无头被控端单会话四平面任务泵总装入口。
//!
//! @author kongweiguang

#[path = "session_standalone_app.rs"]
pub(crate) mod app;
#[path = "standalone_clipboard_bulk.rs"]
pub(crate) mod clip_bulk;
#[path = "session_pumps_fatal.rs"]
mod fatal;
#[path = "session_pumps_media.rs"]
mod media;
#[path = "session_pumps_running.rs"]
mod running;
#[path = "../../nndesk-desktop/src/host_cursor.rs"]
pub(crate) mod session_cursor;
#[path = "session_pumps_subordinate.rs"]
pub(crate) mod subordinate;

pub(crate) use fatal::spawn_host_media_fatal_watcher;
use media::{
    AbrTaskArgs, TopologyDriftSync, spawn_abr_task, spawn_audio_tx_task, spawn_cursor_publisher,
};
pub use media::{build_negotiated_abr_controller, build_negotiated_stream_profile};
pub(crate) use media::{
    spawn_runner_bridges, start_host_media_runner_with_meta, start_host_media_runner_with_request,
};
pub use running::RunningHostSession;
pub(crate) use subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest};

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    HostSessionRecord,
    ports::{
        media::{AudioPlayer, DisplayInfo, EncoderConfig, InputInjector, ScreenCapturer},
        system::HostPowerControlPort,
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, PrivacyScreenMode, StreamProfile};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::{FrameBufferPool, HostMediaConfig};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use session_cursor::PrimaryCursorConfig;
use subordinate::{
    DatagramRxArgs, NoopInputInjector, SubordinateDisplayMap, spawn_datagram_rx_task,
};

use crate::{
    bulk_handler::{BulkRxDeps, spawn_bulk_rx_task},
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{
        build_host_peer_capabilities_ext, default_platform_capture_backend_label,
        warm_local_net_env_async,
    },
    session_control::{
        ClipboardTxArgs, ControlRxArgs, SessionControlState, enforce_software_codec_clamp,
        spawn_clipboard_tx_task, spawn_control_rx_task,
    },
    session_vclip_bridge::HostVirtualClipboardMount,
    terminal_ipc::RemoteTerminalBackend,
};

/// 允许测试注入观测型屏幕采集器工厂。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub config_root: Option<PathBuf>,
    pub is_system_service: bool,
    pub viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub terminal_backend: RemoteTerminalBackend,
    pub default_profile: StreamProfile,
    pub displays: Vec<DisplayInfo>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub download_dir: PathBuf,
    pub allow_file_transfer: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub capturer_factory: CapturerFactoryFn,
    pub injector_factory: InjectorFactoryFn,
    /// 可选编码器候选构造覆盖，用于确定性故障注入回归测试。
    pub encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
}

/// 为通过鉴权的单条入站连接拉起受管任务（自动识别 `supported_codecs.is_empty()` 免视频轻量会话）。
/// 主副屏共用连接配置并由共享预算分配器驱动；应用连接不隐式拉起桌面视频、全局输入或批量工具。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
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
    let negotiated_profile =
        build_negotiated_stream_profile(&deps.default_profile, &record.negotiated);
    let st = peer.stats();
    let path_kbps = initial_bitrate_for_path(&negotiated_profile, st.path_kind, st.rtt_ms);
    let mut abr_cfg = AbrConfig::from_profile(&negotiated_profile);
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

    let initial_bridge_cancel = session_cancel.child_token();
    let (webrtc_slot, webrtc_ctrl_rx, webrtc_dgram_rx) = WebRtcSessionSlot::new();
    let media_runner = Arc::new(Mutex::new(None));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg.clone()));
    let mut subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&media_runner), Arc::clone(&active_enc_cfg));
    subordinate_runners.attach_webrtc_bridge_slot(webrtc_slot.bridge_arc());
    let (cursor_publisher, cursor_publisher_task) = spawn_cursor_publisher(
        Arc::clone(&peer),
        webrtc_slot.clone(),
        session_cancel.clone(),
    );
    subordinate_runners.attach_cursor_publisher(cursor_publisher);
    let mut tasks = vec![cursor_publisher_task];
    let requested_negotiation = record.negotiated.clone();
    let mut primary_recovery_rx = None;
    let push_initial_ext = interactive
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();

    let (injector, initial_hw_encode, capture_backend) = if video_free {
        (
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
        let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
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
            media_config,
            pool,
            &record.peer_capabilities,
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
        // 能力必须先于 IDR、视频桥和光标泵发布，避免首帧抢先暴露未协商的光标语义。
        if push_initial_ext && !session_cancel.is_cancelled() {
            let _ = peer
                .send_control(&build_host_peer_capabilities_ext(
                    started.hw_encode,
                    started.capture_backend,
                ))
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
        *media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
        let current_privacy =
            deps.system_control.effective_privacy_mode() != PrivacyScreenMode::Off;
        let _ = subordinate_runners.set_cursor_privacy_active(current_privacy);
        subordinate_runners.reconcile_cursor_capture_modes().await;
        let video_bridge = {
            let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
            let runner = runner_guard.as_ref().expect("startup runner stored");
            spawn_runner_bridges(
                runner,
                Arc::clone(&peer),
                subordinate_runners.clone(),
                initial_bridge_cancel.clone(),
                primary_generation,
            )
        };
        tasks.push(video_bridge);
        if let Some(task) = subordinate_runners.spawn_primary_cursor_pump(&initial_bridge_cancel) {
            tasks.push(task);
        }
        let mut injector = (deps.injector_factory)(deps.displays.clone())?;
        injector.set_input_owner_session(record.session_id, record.session_generation);
        let inj = Arc::new(Mutex::new(injector));
        (inj, started.hw_encode, started.capture_backend)
    };

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    if video_free && push_initial_ext && !session_cancel.is_cancelled() {
        let _ = peer
            .send_control(&build_host_peer_capabilities_ext(
                initial_hw_encode,
                capture_backend,
            ))
            .await;
    }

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

    let runner_bridge_cancel = Arc::new(Mutex::new(initial_bridge_cancel));
    let abr = Arc::new(Mutex::new(AbrController::new_for_path(
        abr_cfg.clone(),
        st.path_kind,
        st.rtt_ms,
    )));
    let clipboard_sync_enabled = Arc::new(AtomicBool::new(
        interactive && record.initial_profile.clipboard_sync,
    ));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_notify = Arc::new(Notify::new());
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(ref vf) = deps.viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let control_state = Arc::new(
        SessionControlState::new(deps.prefer_hardware_encoder)
            .with_input_lock_owner(format!("host-session:{}", record.session_id.0))
            .with_viewport_fit(deps.viewport_fit.clone()),
    );
    if inherit_viewport_fit {
        control_state
            .viewport_fit_touched
            .store(true, Ordering::SeqCst);
    }
    let file_guard = crate::host_file_security::build_headless_file_access_guard(
        deps.config_root.as_deref(),
        &deps.download_dir,
        deps.is_system_service,
        record.auth_method,
        deps.allow_file_transfer,
    );
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let voice_intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));

    let voice_op_lock = Arc::new(AsyncMutex::new(()));
    let input_uipi_blocked = Arc::new(AtomicBool::new(false));
    let virtual_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    // 出站去重与入站覆写共享同一代次：远端写入本机剪贴板后必须作废旧出站摘要。
    let clipboard_outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
    let clip_gate = Arc::new(clip_bulk::ClipGate::new(
        clipboard_sync_enabled.load(Ordering::SeqCst),
    ));
    let vclip_mount = Arc::new(HostVirtualClipboardMount::new(deps.clipboard.clone()));
    let reclaim_notify = CancellationToken::new();
    let app = standalone.then(|| {
        let shelf = virtual_clip_shelf.clone();
        let mount = vclip_mount.clone();
        app::AppPump::start(app::Start {
            peer: peer.clone(),
            record: record.clone(),
            orchestrator: Arc::clone(&deps.orchestrator),
            system: deps.system_control.clone(),
            viewport: deps.viewport_fit.clone(),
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
        peer: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_ctrl_rx,
        file_guard: Arc::clone(&file_guard),
        virtual_clip_shelf: Arc::clone(&virtual_clip_shelf),
        vclip_mount: Arc::clone(&vclip_mount),
        ext_replied: AtomicBool::new(push_initial_ext),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
        clipboard_outbound: clipboard_outbound.clone(),
        clip_gate: Arc::clone(&clip_gate),
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        audio_notify: Arc::clone(&audio_notify),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        voice_op_lock: Arc::clone(&voice_op_lock),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        control_state: Arc::clone(&control_state),
        system_control: deps.system_control.clone(),
        media_runner: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        runner_bridge_cancel,
        injector: Arc::clone(&injector),
        abr: Arc::clone(&abr),
        active_enc_cfg: Arc::clone(&active_enc_cfg),
        active_codec,
        active_hw_encode: Arc::clone(&active_hw_encode),
        capture_backend,
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel: session_cancel.clone(),
        reclaim_notify: reclaim_notify.clone(),
        primary_recovery_rx,
    }));

    if interactive
        && record.granted_mode == AccessMode::FullControl
        && let Some(clip) = &deps.clipboard
    {
        tasks.push(spawn_clipboard_tx_task(ClipboardTxArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            file_guard: Arc::clone(&file_guard),
            virtual_clip_shelf: Arc::clone(&virtual_clip_shelf),
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            allow_file_transfer: deps.allow_file_transfer,
            clipboard: Arc::clone(clip),
            clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
            clipboard_outbound,
            clip_gate: standalone.then(|| Arc::clone(&clip_gate)),
            cancel: session_cancel.clone(),
        }));
    }

    if standalone {
        tasks.push(clip_bulk::spawn_clipboard_bulk(
            Arc::clone(&peer),
            Arc::clone(&deps.file_transfer),
            Arc::clone(&virtual_clip_shelf),
            Arc::clone(&clip_gate),
            session_cancel.clone(),
        ));
    }

    if !standalone {
        tasks.push(spawn_datagram_rx_task(DatagramRxArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            webrtc_dgram_rx,
            injector: Arc::clone(&injector),
            media_runner: Arc::clone(&media_runner),
            mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
            voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
            mic_player: Arc::clone(&mic_player),
            input_uipi_blocked: Arc::clone(&input_uipi_blocked),
            granted_mode: record.granted_mode,
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            cancel: session_cancel.clone(),
        }));

        tasks.push(spawn_bulk_rx_task(BulkRxDeps {
            peer: Arc::clone(&peer),
            file_transfer: Arc::clone(&deps.file_transfer),
            download_dir: deps.download_dir.clone(),
            file_guard: Some(file_guard),
            virtual_clip_shelf: Some(Arc::clone(&virtual_clip_shelf)),
            terminal_backend: deps.terminal_backend.clone(),
            granted_mode: record.granted_mode,
            allow_file_transfer: deps.allow_file_transfer,
            cancel: session_cancel.clone(),
        }));
    }

    if !video_free {
        tasks.push(spawn_abr_task(AbrTaskArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            streams: subordinate_runners.clone(),
            media_runner: Arc::clone(&media_runner),
            abr: Arc::clone(&abr),
            active_enc_cfg: Arc::clone(&active_enc_cfg),
            drift_sync: TopologyDriftSync {
                session_id: record.session_id,
                orchestrator: Arc::clone(&deps.orchestrator),
                injector: Arc::clone(&injector),
                allow_live_enumerate: deps.displays_override.is_none(),
            },
            cancel: session_cancel.clone(),
        }));

        if deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                webrtc_slot.clone(),
                audio_enabled,
                selected_output_device,
                audio_notify,
                session_cancel.clone(),
            ));
        }
    }

    Ok(RunningHostSession {
        app,
        interactive,
        session_id: record.session_id,
        peer,
        webrtc_slot,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        reclaim_notify,
        media_runner,
        subordinate_runners,
        injector,
        system_control: Arc::clone(&deps.system_control),
        audio_endpoint: deps.audio_endpoint.clone(),
        control_state,
        virtual_clip_shelf,
        vclip_mount,
        mic_passthrough_enabled,
        voice_intercom_enabled,
        mic_player,
        voice_op_lock,
        tasks,
    })
}
