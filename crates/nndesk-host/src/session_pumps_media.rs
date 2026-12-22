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
    AppError, CodecCapabilities, ControlMessage, HostSessionOrchestrator, SessionTopologySyncState,
    StreamNegotiation,
    ports::media::{AudioFrame, DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::{SessionId, StreamProfile, VideoCodecKind};
use nndesk_media::{
    AudioCapturerFactory, CaptureFactory, EffectiveVideoFormat, FrameBufferPool, HostMediaConfig,
    HostMediaRunner, capture::is_display_resolution_drifted, has_audio_capture_endpoint,
};
use nndesk_protocol::{DatagramPacket, DisplayDescriptor};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{
    SessionPumpDeps,
    session_cursor::{CursorPublisher, CursorTransport},
    subordinate::SubordinateDisplayMap,
};
use crate::{
    host_ext_handlers::WebRtcSessionSlot, host_net_diag::default_platform_capture_backend_label,
};

/// 启动无头会话唯一的光标 FIFO 消费者，与桌面宿主共用有界确认语义。
pub(super) fn spawn_cursor_publisher(
    peer: Arc<IrohPeerTransport>,
    slot: WebRtcSessionSlot,
    cancel: CancellationToken,
) -> (CursorPublisher, JoinHandle<()>) {
    let transport: CursorTransport = Arc::new(move |message| {
        let peer = Arc::clone(&peer);
        let slot = slot.clone();
        Box::pin(async move { slot.send_control_prefer_p2p(&peer, &message).await.is_ok() })
    });
    CursorPublisher::spawn(transport, 64, cancel)
}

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

/// 无头被控端媒体运行器启动结果：同时携带权威生效编码格式、归一化配置与采集后端短标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

/// 在后台阻塞线程拉起无头被控端媒体运行器并返回权威生效格式与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<StartedHostMedia, AppError> {
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);
    let request = nndesk_media::EncoderSelectionRequest::new(
        codec,
        enc_cfg,
        deps.prefer_hardware_encoder,
        peer_capabilities.supported_codecs.clone(),
        h264_hint,
    );
    start_host_media_runner_with_request(deps, request, media_config, pool).await
}

/// 按候选选择请求（含运行期 `resume_after` 恢复）启动无头被控端媒体运行器。
pub(crate) async fn start_host_media_runner_with_request(
    deps: &SessionPumpDeps,
    request: nndesk_media::EncoderSelectionRequest,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<StartedHostMedia, AppError> {
    let prefer_hw = request.prefer_hardware;
    let prefer_vram = deps.prefer_vram_zero_copy && request.resume_after.is_none();
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let encoder_override = deps.encoder_override.clone();
    let h264_hint = request.h264_profile_hint;

    tokio::task::spawn_blocking(move || {
        if prefer_vram
            && let Some(started) = vram::try_spawn_zero_copy_host_runner(
                prefer_vram,
                prefer_hw,
                request.codec,
                &request.config,
                h264_hint,
                &media_config,
                &pool,
            )
        {
            return Ok(started);
        }

        let selected = nndesk_media::select_encoder(&request, encoder_override.as_ref(), None)?;
        let effective = selected.effective;
        let encoder_config = selected.config;
        let hw_encode = effective.hw_accelerated;
        let encoder = selected.encoder;
        let display_id = media_config.initial_display_id;
        let requested_cursor_mode = media_config.cursor_capture_mode;
        let pool_for_cap = pool.clone();
        let runner = HostMediaRunner::spawn_validated_with_capturer_builder(
            move || {
                let mut capturer = (capturer_factory)(display_id, pool_for_cap.clone())?;
                match capturer.set_cursor_capture_mode(requested_cursor_mode) {
                    Ok(_) => Ok(capturer),
                    Err(AppError::InvalidState(_))
                        if capturer.backend_label() == Some("PipeWire") =>
                    {
                        // 默认 Wayland 工厂可能已按 Excluded 完成 Portal 协商；先销毁旧会话再按新形态重建，避免二次授权串台。
                        drop(capturer);
                        CaptureFactory::create_with_cursor_mode(
                            Some(display_id),
                            pool_for_cap,
                            requested_cursor_mode,
                        )
                        .map(|(_, capturer)| capturer)
                    }
                    Err(err) => Err(err),
                }
            },
            encoder,
            media_config,
            Some(pool),
        )?;
        let capture_backend = runner
            .capture_backend_label()
            .unwrap_or_else(default_platform_capture_backend_label);
        Ok(StartedHostMedia {
            runner,
            effective,
            encoder_config,
            hw_encode,
            capture_backend,
        })
    })
    .await
    .map_err(|err| {
        AppError::Internal(format!(
            "Starting the headless host media pipeline in the background failed: {err}"
        ))
    })?
}

/// 为单个 `HostMediaRunner` 挂载零拷贝直连视频入队任务；光标由共享邮箱泵驱动。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    peer: Arc<IrohPeerTransport>,
    subordinate_runners: SubordinateDisplayMap,
    bridge_cancel: CancellationToken,
    runner_generation: u64,
) -> JoinHandle<()> {
    let encoded_rx = runner.encoded_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    tokio::task::spawn_blocking(move || {
        while !video_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if let Err(err) = subordinate_runners.send_sequenced_video_frame_owned(
                        &peer,
                        frame.header,
                        frame.payload,
                        runner_generation,
                    ) {
                        debug!("The headless host video send stream ended: {err}");
                        break;
                    }
                }
                Err(err) if err.is_timeout() => {}
                Err(_) => break,
            }
        }
    })
}

/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
fn descriptors_to_display_infos(descriptors: &[DisplayDescriptor]) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 运行期采集分辨率漂移自愈同步上下文：按会话追踪已送达的拓扑代际、核对代际防过期覆盖并重试失败发送。
pub(super) struct TopologyDriftSync {
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub allow_live_enumerate: bool,
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(super) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(super) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(super) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(super) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(super) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 无头被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(super) struct AbrTaskArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: SubordinateDisplayMap,
    pub media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub drift_sync: TopologyDriftSync,
    pub cancel: CancellationToken,
}

/// 复用 250ms ABR 循环重试拓扑探测，保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复。
///
/// 设计约束：启动、切屏及每次码率决策落地后，均通过 `rebalance_with_peer` 将编码端
/// 本轮权威分配快照同步到传输层，不再另用旧主屏约定独立调整发送槽位。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(super) fn spawn_abr_task(args: AbrTaskArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrTaskArgs {
            peer,
            webrtc_slot,
            streams,
            media_runner,
            abr,
            active_enc_cfg,
            drift_sync,
            cancel,
        } = args;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut sync_state = SessionTopologySyncState::for_startup();
        let mut last_active_display = drift_sync
            .orchestrator
            .active_display_id(drift_sync.session_id);
        streams.bind_peer(&peer);
        let initial_primary_id = effective_primary_display_id(&media_runner, || {
            drift_sync
                .orchestrator
                .active_display_id(drift_sync.session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = drift_sync
                        .orchestrator
                        .active_display_id(drift_sync.session_id);
                    if current_active != last_active_display {
                        last_active_display = current_active;
                        if pending_display_switch != current_active {
                            pending_display_switch = current_active;
                        }
                    }
                    let mut switch_to_confirm = None;
                    let (is_deferred_recovery, captured_dims, effective_primary_id) = {
                        let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
                        let current_runner = runner_guard
                            .as_ref()
                            .map(|runner| (runner.instance_id(), runner.active_display_id()));
                        sync_runner_switch_state(
                            &mut last_runner_instance_id,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            current_runner,
                            current_active,
                        );
                        let cursor_route_diverged = current_active.is_some_and(|target| {
                            streams.primary_cursor_route_needs_recovery(target)
                        });
                        if cursor_route_diverged
                            && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                            && pending_display_switch.is_none()
                            && let Some(target) = current_active
                        {
                            pending_display_switch = Some(target);
                        }
                        if let Some(target_display) = pending_display_switch
                            && let Some(runner) = runner_guard.as_ref()
                        {
                            let action = if cursor_route_diverged
                                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                            {
                                // 真实采集已到目标但光标仍绑定旧屏时必须重新确认并建立新待办，
                                // 不能按 display_switch_action 的 Confirmed 分支只请求 IDR 后清待办。
                                DisplaySwitchAction::Send
                            } else {
                                display_switch_action(
                                    runner.active_display_id(),
                                    target_display,
                                    display_switch_retries,
                                )
                            };
                            match action {
                                DisplaySwitchAction::Confirmed => runner.request_idr(),
                                DisplaySwitchAction::Exhausted => {
                                    tracing::warn!(
                                        session_id = %drift_sync.session_id,
                                        display_id = target_display,
                                        actual_display_id = runner.active_display_id(),
                                        max_retries = MAX_DISPLAY_SWITCH_RETRIES,
                                        "The headless host display switch retries are exhausted and still unconfirmed; keeping the actual primary display and stopping resends"
                                    );
                                }
                                DisplaySwitchAction::Send => {
                                    switch_to_confirm = Some(target_display);
                                }
                            }
                            settle_display_switch(
                                action,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                            );
                        }
                        if request_primary_idr_next_tick {
                            if let Some(runner) = runner_guard.as_ref() {
                                runner.request_idr();
                            }
                            request_primary_idr_next_tick = false;
                        }
                        let effective_primary_id = runner_guard.as_ref().map_or_else(
                            || current_active.unwrap_or(0),
                            HostMediaRunner::active_display_id,
                        );
                        let (is_deferred_recovery, captured_dims) = runner_guard
                            .as_ref()
                            .map_or((false, None), |runner| {
                                (
                                    runner.is_in_deferred_recovery(),
                                    runner.captured_display_dimensions(),
                                )
                            });
                        (is_deferred_recovery, captured_dims, effective_primary_id)
                    };
                    if let Some(target_display) = switch_to_confirm {
                        display_switch_retries = display_switch_retries.saturating_add(1);
                        match streams
                            .confirm_primary_display_switch(target_display, "")
                            .await
                        {
                            Ok(_) => settle_display_switch(
                                DisplaySwitchAction::Confirmed,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                            ),
                            Err(err) => tracing::warn!(
                                session_id = %drift_sync.session_id,
                                display_id = target_display,
                                attempt = display_switch_retries,
                                max_retries = MAX_DISPLAY_SWITCH_RETRIES,
                                "The headless host failed to confirm the display switch; keeping the pending state: {err}"
                            ),
                        }
                    }
                    let resync_requested = drift_sync
                        .injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) =
                        drift_sync.orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if drift_sync.allow_live_enumerate
                        && sync_state.should_probe_drift(
                            now,
                            Duration::from_secs(1),
                            resync_requested,
                            drifted.is_some(),
                        )
                    {
                        sync_state.mark_probed(now);
                        let refreshed = tokio::task::spawn_blocking(|| {
                            CaptureFactory::enumerate_displays().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &drift_sync.orchestrator,
                                drift_sync.session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some((cur_gen, need_inj_sync, descriptors)) =
                        sync_state.pending_delivery(&drift_sync.orchestrator, drift_sync.session_id)
                    {
                        if need_inj_sync {
                            let mut injector = drift_sync.injector.lock().unwrap_or_else(|p| p.into_inner());
                            if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) {
                                injector.update_displays(descriptors_to_display_infos(&descriptors));
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) && webrtc_slot
                            .send_control_prefer_p2p(
                                &peer,
                                &ControlMessage::DisplayTopology(descriptors),
                            )
                            .await
                            .is_ok()
                        {
                            sync_state.mark_delivered(cur_gen);
                        }
                    }
                    if is_deferred_recovery {
                        // 锁屏/息屏延迟恢复期没有真实采集帧，暂停 ABR 采样避免把过渡态零吞吐误判为拥塞降码率。
                        streams.rebalance_with_peer(effective_primary_id, &peer);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer, is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps || diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                        }
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance_with_peer(effective_primary_id, &peer);
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        request_primary_idr_next_tick = true;
                    }
                }
            }
        }
    })
}

/// 可丢弃音频帧队列上限（8 × 10ms = 80ms，满时丢弃最旧帧保留最新音频）。
const MAX_QUEUED_HEADLESS_AUDIO_FRAMES: usize = 8;
/// 连续发送失败退避阈值与退避时长（仅短暂退避，绝不永久退出音频发送泵）。
const HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD: u32 = 10;
const HEADLESS_SEND_ERROR_BACKOFF: Duration = Duration::from_millis(100);

struct HeadlessAudioFrameQueueState {
    frames: std::collections::VecDeque<AudioFrame>,
    closed: bool,
}

/// 无头被控端音频采集线程与异步发送任务共享的有界帧队列（无额外 crate 依赖，队列满时丢弃最旧帧并显式计数）。
struct HeadlessAudioFrameQueue {
    state: Mutex<HeadlessAudioFrameQueueState>,
    notify: Notify,
    capacity: usize,
    dropped_frames: std::sync::atomic::AtomicU64,
    send_errors: std::sync::atomic::AtomicU64,
}

impl HeadlessAudioFrameQueue {
    /// 创建指定容量的可丢弃音频帧队列。
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(HeadlessAudioFrameQueueState {
                frames: std::collections::VecDeque::with_capacity(capacity + 1),
                closed: false,
            }),
            notify: Notify::new(),
            capacity: capacity.max(1),
            dropped_frames: std::sync::atomic::AtomicU64::new(0),
            send_errors: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 非阻塞推入一帧：队列已满时丢弃最旧陈旧帧并累计丢弃计数，然后唤醒异步发送任务。
    fn push_drop_oldest(&self, frame: AudioFrame) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return;
        }
        if state.frames.len() >= self.capacity {
            state.frames.pop_front();
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        state.frames.push_back(frame);
        drop(state);
        self.notify.notify_one();
    }

    /// 标记采集线程退出并唤醒异步发送任务，避免采集失败后发送任务永久空等。
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_one();
    }

    /// 在同一把锁下读取队首帧和 closed；返回 `(frame, closed)`，最终帧不可能在闭队列检查中丢失。
    fn pop_frame_or_closed(&self) -> (Option<AudioFrame>, bool) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let frame = state.frames.pop_front();
        let closed = state.closed;
        (frame, closed)
    }

    /// 记录一次瞬时/畸形音频数据报发送错误。
    fn record_send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// 返回累计因队列满丢弃的帧数。
    fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 返回累计发送错误次数。
    fn send_errors(&self) -> u64 {
        self.send_errors.load(Ordering::Relaxed)
    }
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
            debug!(
                "This platform has no usable system loopback audio capture endpoint; skipping the headless host audio send pump"
            );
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
            let queue = Arc::new(HeadlessAudioFrameQueue::new(
                MAX_QUEUED_HEADLESS_AUDIO_FRAMES,
            ));
            let queue_cap = Arc::clone(&queue);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => queue_cap.push_drop_oldest(frame),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                queue_cap.close();
            });

            let mut consecutive_send_errors: u32 = 0;
            loop {
                if session_cancel.is_cancelled()
                    || audio_stop.is_cancelled()
                    || !audio_enabled.load(Ordering::SeqCst)
                {
                    break;
                }
                let frame = loop {
                    // 先注册唤醒，再做取消/换代优先检查和原子 pop，避免背压下饿死控制面。
                    let notified = queue.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    tokio::select! {
                        biased;
                        _ = session_cancel.cancelled() => break None,
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = tokio::task::yield_now() => {}
                    }
                    if !audio_enabled.load(Ordering::SeqCst) {
                        break None;
                    }
                    let (frame, closed) = queue.pop_frame_or_closed();
                    if let Some(frame) = frame {
                        break Some(frame);
                    }
                    if closed {
                        break None;
                    }
                    tokio::select! {
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = &mut notified => {}
                    }
                };
                let Some(frame) = frame else {
                    break;
                };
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
                    // 单条瞬时/畸形音频数据报错误不得永久杀死发送泵：计数跳过并在连续失败时限次退避。
                    queue.record_send_error();
                    consecutive_send_errors = consecutive_send_errors.saturating_add(1);
                    if consecutive_send_errors >= HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD {
                        consecutive_send_errors = 0;
                        tokio::select! {
                            _ = session_cancel.cancelled() => break,
                            _ = tokio::time::sleep(HEADLESS_SEND_ERROR_BACKOFF) => {}
                        }
                    }
                } else {
                    consecutive_send_errors = 0;
                }
            }
            audio_stop.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            let dropped = queue.dropped_frames();
            let errors = queue.send_errors();
            if dropped > 0 || errors > 0 {
                debug!(
                    dropped_audio_frames = dropped,
                    audio_send_errors = errors,
                    "Headless host audio send pump stats (old frames dropped when the queue is full / transient send error count)"
                );
            }
        }
    })
}

#[cfg(test)]
#[path = "../tests/suites/audio_device_change.rs"]
mod audio_device_change;
#[cfg(test)]
#[path = "../tests/suites/audio_frame_queue.rs"]
mod audio_frame_queue;
