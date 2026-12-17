//! 单连接多屏从属编码器注册表（`SubordinateDisplayMap`）与免视频轻量会话空输入注入器（`host_pumps` 子模块）：
//! - 按 `SubscribeDisplay` / `UnsubscribeDisplay` 在单条会话内维护从属 `HostMediaRunner`；
//! - 支持主会话 `UpdateProfile` / `SetHardwareCodec` 时同步热更新或重建所有活跃从属副屏运行器；
//! - 严格保证同一 `display_id` 绝不重复创建第二个 `DuplicateOutput`！
//!
//! @author kongweiguang

#[path = "host_pumps_aux.rs"]
mod aux;

pub(super) use aux::{
    AbrLoopArgs, ClipboardTxArgs, DatagramRxArgs, spawn_abr_loop_task, spawn_audio_tx_task,
    spawn_clipboard_tx_task, spawn_datagram_rx_task, spawn_primary_video_and_cursor_bridges,
};

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    AppError, CodecCapabilities, ReliableInputEvent, ShutdownDeadline,
    ports::media::{DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostEncoderRecoveryReceiver, HostMediaConfig, HostMediaRunner,
};
use nndesk_transport::IrohPeerTransport;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::host_service::{
    HostRuntimeDeps, start_host_media_runner_with_meta, start_host_media_runner_with_request,
};

/// 免视频流轻量 Plane 0+3 会话专用零副作用输入注入器。
pub(crate) struct NoopInputInjector;

impl InputInjector for NoopInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

struct SubordinateEntry {
    runner: HostMediaRunner,
    requested_codec: VideoCodecKind,
    requested_chroma: nndesk_domain::ChromaSubsampling,
    requested_color_depth: nndesk_domain::ColorDepth,
    codec: VideoCodecKind,
    effective: EffectiveVideoFormat,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    generation: u64,
    peer_caps: CodecCapabilities,
    displays: Vec<nndesk_protocol::DisplayDescriptor>,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

/// 供异步恢复任务读取的从属副屏不可变快照。
struct SubordinateRecoverySnapshot {
    requested_codec: VideoCodecKind,
    requested_chroma: nndesk_domain::ChromaSubsampling,
    requested_color_depth: nndesk_domain::ColorDepth,
    effective: EffectiveVideoFormat,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    peer_caps: CodecCapabilities,
    displays: Vec<nndesk_protocol::DisplayDescriptor>,
}

/// 副屏独立恢复所需组合根依赖集合，避免恢复任务参数列表膨胀。
#[derive(Clone)]
struct SubordinateRecoveryRuntime {
    deps: HostRuntimeDeps,
    peer: Arc<IrohPeerTransport>,
    session_cancel: CancellationToken,
}

/// 单会话内按 `display_id` 去重托管的从属副屏 `HostMediaRunner` 映射表与按屏隔离的视频序号分配器。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap {
    inner: Arc<Mutex<HashMap<u16, SubordinateEntry>>>,
    budget: Arc<nndesk_media::pipeline::stream_budget::StreamBudget>,
    wire_seqs: Arc<Mutex<HashMap<u16, u64>>>,
    webrtc_bridge: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    next_generation: Arc<AtomicU64>,
}

impl SubordinateDisplayMap {
    /// 跨控制泵和 ABR 共享连接总量，避免按已分摊的主屏码率再次折半。
    pub(crate) fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        Self {
            budget: Arc::new(nndesk_media::pipeline::stream_budget::StreamBudget::new(
                primary, total,
            )),
            inner: Arc::new(Mutex::new(HashMap::new())),
            wire_seqs: Arc::new(Mutex::new(HashMap::new())),
            webrtc_bridge: Arc::new(Mutex::new(None)),
            next_generation: Arc::new(AtomicU64::new(1)),
        }
    }

    /// 为新建或恢复后的副屏运行器挂载独立编码队列桥接任务。
    fn spawn_entry_bridge(
        &self,
        display_id: u16,
        generation: u64,
        runner: &HostMediaRunner,
        peer: Arc<IrohPeerTransport>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let rx = runner.encoded_receiver().clone();
        let seq_sender = self.clone();
        let c_bridge = cancel;
        tokio::task::spawn_blocking(move || {
            while !c_bridge.is_cancelled() {
                if !seq_sender.owns_generation(display_id, generation) {
                    break;
                }
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(mut frame) => {
                        if !seq_sender.owns_generation(display_id, generation) {
                            break;
                        }
                        frame.header.display_id = display_id;
                        if seq_sender
                            .send_sequenced_video_frame_owned(&peer, frame.header, frame.payload)
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    }

    /// 确认当前映射仍拥有该显示器指定代次，旧候选或已退订实例不得发布。
    fn owns_generation(&self, display_id: u16, generation: u64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| entry.generation == generation)
    }

    /// 取指定代次副屏的恢复快照；代次不匹配时返回 None 以阻止旧恢复任务误替换新实例。
    fn recovery_snapshot(
        &self,
        display_id: u16,
        generation: u64,
    ) -> Option<SubordinateRecoverySnapshot> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.get(&display_id)?;
        if entry.generation != generation {
            return None;
        }
        Some(SubordinateRecoverySnapshot {
            requested_codec: entry.requested_codec,
            requested_chroma: entry.requested_chroma,
            requested_color_depth: entry.requested_color_depth,
            effective: entry.effective,
            prefer_hw: entry.prefer_hw,
            enc_cfg: entry.enc_cfg.clone(),
            peer_caps: entry.peer_caps.clone(),
            displays: entry.displays.clone(),
        })
    }

    /// 监听单个副屏持续编码/重配失败，按共享候选链独立恢复并递增代次挂载新监听者。
    fn spawn_subordinate_recovery_watcher(
        &self,
        display_id: u16,
        generation: u64,
        entry_cancel: CancellationToken,
        runtime: SubordinateRecoveryRuntime,
        mut rx: HostEncoderRecoveryReceiver,
    ) {
        let map = self.clone();
        tokio::spawn(async move {
            let session_cancel = runtime.session_cancel.clone();
            loop {
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    break;
                }
                let failure = if let Some(failure) = rx.borrow_and_update().clone() {
                    failure
                } else {
                    tokio::select! {
                        biased;
                        _ = entry_cancel.cancelled() => break,
                        _ = session_cancel.cancelled() => break,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                };
                let Some(snapshot) = map.recovery_snapshot(display_id, generation) else {
                    break;
                };
                tracing::warn!(
                    display_id,
                    codec = ?failure.codec,
                    kind = failure.kind.as_str(),
                    "副屏编码器持续失败，按候选链尝试下一编码器恢复该屏"
                );
                let request = EncoderSelectionRequest::for_recovery(
                    snapshot.effective,
                    snapshot.enc_cfg.clone(),
                    snapshot.prefer_hw,
                    snapshot.peer_caps.supported_codecs.clone(),
                    resolve_h264_profile_hint(&snapshot.peer_caps),
                );
                let media_config = HostMediaConfig {
                    initial_display_id: display_id,
                    target_fps: snapshot.enc_cfg.target_fps,
                    capture_timeout_ms: 16,
                    encoded_queue_depth: 4,
                    cursor_queue_depth: 4,
                    ..HostMediaConfig::default()
                }
                .with_backpressure_token(runtime.peer.video_send_backpressure_token(display_id));
                let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
                let mut effective_deps = runtime.deps.clone();
                effective_deps.prefer_hardware_encoder = snapshot.prefer_hw;
                effective_deps.prefer_vram_zero_copy =
                    effective_deps.prefer_vram_zero_copy && snapshot.prefer_hw;
                let new_generation = map.next_generation.fetch_add(1, Ordering::AcqRel);
                let mut started = None;
                let mut last_err = None;
                for _attempt in 0..3u8 {
                    if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                        break;
                    }
                    match start_host_media_runner_with_request(
                        &effective_deps,
                        request.clone(),
                        media_config.clone(),
                        pool.clone(),
                        false,
                    )
                    .await
                    {
                        Ok(value) => {
                            started = Some(value);
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(display_id, %err, "副屏运行期恢复失败，重试候选");
                            last_err = Some(err);
                        }
                    }
                }
                let Some(mut started) = started else {
                    tracing::warn!(display_id, err = ?last_err, "副屏恢复候选重试耗尽，恢复任务干净终止");
                    break;
                };
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = started.runner.shutdown(deadline);
                    })
                    .await;
                    break;
                }
                let new_cancel = session_cancel.child_token();
                let new_recovery_rx = started.runner.encoder_recovery_receiver();
                let bridge_task = map.spawn_entry_bridge(
                    display_id,
                    new_generation,
                    &started.runner,
                    Arc::clone(&runtime.peer),
                    new_cancel.clone(),
                );
                let new_effective = started.effective;
                let mut replacement = Some(SubordinateEntry {
                    runner: started.runner,
                    requested_codec: snapshot.requested_codec,
                    requested_chroma: snapshot.requested_chroma,
                    requested_color_depth: snapshot.requested_color_depth,
                    codec: new_effective.codec,
                    effective: new_effective,
                    prefer_hw: snapshot.prefer_hw,
                    enc_cfg: started.encoder_config,
                    generation: new_generation,
                    peer_caps: snapshot.peer_caps,
                    displays: snapshot.displays,
                    cancel: new_cancel.clone(),
                    tasks: vec![bridge_task],
                });
                let old = {
                    let mut guard = map.inner.lock().unwrap_or_else(|p| p.into_inner());
                    match guard.get(&display_id) {
                        Some(existing) if existing.generation == generation => {
                            guard.insert(display_id, replacement.take().expect("replacement entry"))
                        }
                        _ => None,
                    }
                };
                if let Some(old) = old {
                    map.rebalance();
                    map.spawn_subordinate_recovery_watcher(
                        display_id,
                        new_generation,
                        new_cancel,
                        runtime,
                        new_recovery_rx,
                    );
                    tracing::info!(
                        display_id,
                        codec = ?new_effective.codec,
                        hw = new_effective.hw_accelerated,
                        "副屏运行期编码器恢复成功"
                    );
                    stop_entry(old, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
                } else {
                    new_cancel.cancel();
                    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                    if let Some(mut new_entry) = replacement {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = new_entry.runner.shutdown(deadline);
                        })
                        .await;
                    }
                }
                break;
            }
        });
    }
}

/// 单连接从属副屏订阅请求参数包。
pub(crate) struct SubscribeDisplayRequest<'a> {
    pub display_id: u16,
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

/// 主会话画质或软硬编解码偏好变更时同步全量从属副屏运行器的参数包。
pub(crate) struct SyncSubordinatesRequest<'a> {
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

impl SubordinateDisplayMap {
    /// 编码器重建使用当前份额，协商与 ABR 仍保留完整连接预算。
    pub(crate) fn primary_config(&self, mut cfg: EncoderConfig) -> EncoderConfig {
        let count = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 1;
        cfg.bitrate_kbps = nndesk_domain::stream::display_bitrate_kbps(cfg.bitrate_kbps, count);
        cfg
    }

    /// 以同一轮拓扑快照判断是否可以冻结 ABR。
    pub(crate) fn all_idle(&self) -> bool {
        let entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.budget
            .all_idle(entries.values().map(|entry| &entry.runner))
    }

    /// 持锁期间只投递非阻塞命令，防止订阅变更与分配结果交错。
    pub(crate) fn rebalance(&self) {
        let mut entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.budget.rebalance(
            entries
                .iter_mut()
                .map(|(&id, entry)| (id, &entry.runner, &mut entry.enc_cfg)),
        );
    }

    /// 绑定同一会话的直连桥，保证多屏共享传输路径。
    pub(crate) fn attach_webrtc_bridge_slot(
        &mut self,
        slot: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    ) {
        self.webrtc_bridge = slot;
    }

    /// 为主屏与各拆出副屏分别按 `display_id` 分配严格连续递增的 `frame_seq` 并零拷贝同步入队：
    /// 每块屏幕维护独立单调序列，与主控端 `DisplayWireSeqTracker` 严格对齐，彻底根除多屏交错帧触发的虚假丢包与 IDR 风暴；
    /// 若浏览器会话正处于 WebRTC `1.8s` 首帧憋帧期则暂缓中继写入；若 `nndesk-media` 已就绪则 0 中继流量直发 P2P。
    pub(crate) fn send_sequenced_video_frame_owned(
        &self,
        peer: &IrohPeerTransport,
        mut header: nndesk_protocol::VideoFrameHeader,
        payload: Vec<u8>,
    ) -> Result<(), AppError> {
        let maybe_bridge = self
            .webrtc_bridge
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(ref bridge) = maybe_bridge
            && bridge.should_hold_relay_video()
        {
            return Ok(());
        }
        let mut seqs = self
            .wire_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = seqs.entry(header.display_id).or_insert(1);
        header.frame_seq = *entry;
        *entry = entry.saturating_add(1);
        drop(seqs);
        if let Some(bridge) = maybe_bridge
            && bridge.try_send_video_frame(&header, &payload)?
        {
            return Ok(());
        }
        let is_keepalive = (header.flags & nndesk_protocol::FrameFlags::STILL_KEEPALIVE) != 0;
        peer.try_enqueue_video_frame_owned(header, payload, is_keepalive)
    }

    /// 对指定 `display_id` 的从属运行器请求立即输出 IDR 关键帧，返回是否命中。
    pub(crate) fn request_idr_for(&self, display_id: u16) -> bool {
        if let Some(entry) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
        {
            entry.runner.request_idr();
            true
        } else {
            false
        }
    }

    /// 对全部已订阅的从属副屏编码器广播 IDR 请求（供 `peer.set_on_idr_needed` 调用）。
    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }

    /// 订阅指定副屏 `display_id`：若已存在则仅补发 IDR，否则启动独立 `HostMediaRunner` 与 Plane 2 发送泵。
    /// 按加入后的流数预分配，启动成功才提交拓扑变更。
    pub(crate) async fn subscribe_display(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        let SubscribeDisplayRequest {
            display_id,
            codec,
            base_cfg,
            peer_caps,
            displays,
            prefer_hw,
        } = req;
        if self.request_idr_for(display_id) {
            return Ok(());
        }

        let (disp_w, disp_h) = displays
            .iter()
            .find(|d| d.id == display_id)
            .map_or((base_cfg.width, base_cfg.height), |d| (d.width, d.height));
        let mut enc_cfg = base_cfg.clone();
        enc_cfg.width = disp_w.min(peer_caps.max_width).max(64);
        enc_cfg.height = disp_h.min(peer_caps.max_height).max(64);
        let streams = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 2;
        self.budget.apply_share(&mut enc_cfg, streams);

        let mut effective_deps = deps.clone();
        effective_deps.prefer_hardware_encoder = prefer_hw;
        effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

        let media_config = HostMediaConfig {
            initial_display_id: display_id,
            target_fps: enc_cfg.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        }
        .with_backpressure_token(peer.video_send_backpressure_token(display_id));
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        // 异步构建前先保留唯一代次，退订后完成的订阅不得发布或复活。
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let started = start_host_media_runner_with_meta(
            &effective_deps,
            codec,
            enc_cfg.clone(),
            peer_caps,
            media_config,
            pool,
            false,
        )
        .await?;
        let effective_codec = started.effective.codec;
        let effective = started.effective;
        let effective_cfg = started.encoder_config;
        let runner = started.runner;
        runner.request_idr();
        let recovery_rx = runner.encoder_recovery_receiver();
        let sub_cancel = session_cancel.child_token();
        let bridge_task = self.spawn_entry_bridge(
            display_id,
            generation,
            &runner,
            Arc::clone(peer),
            sub_cancel.clone(),
        );

        let duplicate = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.get(&display_id) {
                existing.runner.request_idr();
                Some(SubordinateEntry {
                    runner,
                    requested_codec: codec,
                    requested_chroma: base_cfg.chroma,
                    requested_color_depth: base_cfg.color_depth,
                    codec: effective_codec,
                    effective,
                    prefer_hw,
                    enc_cfg: effective_cfg,
                    generation,
                    peer_caps: peer_caps.clone(),
                    displays: displays.to_vec(),
                    cancel: sub_cancel.clone(),
                    tasks: vec![bridge_task],
                })
            } else {
                guard.insert(
                    display_id,
                    SubordinateEntry {
                        runner,
                        requested_codec: codec,
                        requested_chroma: base_cfg.chroma,
                        requested_color_depth: base_cfg.color_depth,
                        codec: effective_codec,
                        effective,
                        prefer_hw,
                        enc_cfg: effective_cfg,
                        generation,
                        peer_caps: peer_caps.clone(),
                        displays: displays.to_vec(),
                        cancel: sub_cancel.clone(),
                        tasks: vec![bridge_task],
                    },
                );
                None
            }
        };
        self.rebalance();
        if let Some(dup) = duplicate {
            stop_entry(dup, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
        } else {
            self.spawn_subordinate_recovery_watcher(
                display_id,
                generation,
                sub_cancel,
                SubordinateRecoveryRuntime {
                    deps: deps.clone(),
                    peer: Arc::clone(peer),
                    session_cancel: session_cancel.clone(),
                },
                recovery_rx,
            );
        }
        Ok(())
    }

    /// 当主会话执行 `UpdateProfile` 或 `SetHardwareCodec` 时，同步热重配或平滑重建全部活跃从属副屏运行器。
    /// 热切换时保留各屏尺寸，原地重配与重建均只使用单屏份额。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        peer.set_video_target_bitrate_kbps(req.base_cfg.bitrate_kbps);
        self.rebalance();
        let display_ids: Vec<u16> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        if display_ids.is_empty() {
            return;
        }
        for display_id in display_ids {
            let (disp_w, disp_h) = req
                .displays
                .iter()
                .find(|d| d.id == display_id)
                .map_or((req.base_cfg.width, req.base_cfg.height), |d| {
                    (d.width, d.height)
                });
            let mut next_cfg = self.primary_config(req.base_cfg.clone());
            next_cfg.width = disp_w.min(req.peer_caps.max_width).max(64);
            next_cfg.height = disp_h.min(req.peer_caps.max_height).max(64);

            let reconfigured_in_place = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = guard.get_mut(&display_id) {
                    entry.peer_caps = req.peer_caps.clone();
                    entry.displays = req.displays.to_vec();
                    if entry.requested_codec == req.codec && entry.prefer_hw == req.prefer_hw {
                        tracing::trace!(
                            display_id,
                            effective_codec = ?entry.codec,
                            "副屏预算同步保留当前生效编码"
                        );
                        let mut inplace = next_cfg.clone();
                        let explicit_color_change = entry.requested_chroma != next_cfg.chroma
                            || entry.requested_color_depth != next_cfg.color_depth;
                        if explicit_color_change {
                            // 显式色彩变更必须下达到编码器，不能以旧生效降级值覆盖用户请求。
                            entry.requested_chroma = next_cfg.chroma;
                            entry.requested_color_depth = next_cfg.color_depth;
                        } else {
                            // 例行预算同步保留本屏实际已降级的色彩。
                            inplace.chroma = entry.enc_cfg.chroma;
                            inplace.color_depth = entry.enc_cfg.color_depth;
                        }
                        let format_changed = entry.enc_cfg.chroma != inplace.chroma
                            || entry.enc_cfg.color_depth != inplace.color_depth;
                        if let Err(err) = entry.runner.reconfigure(inplace.clone()) {
                            tracing::warn!(%err, display_id, "副屏重配失败，保留原运行配置待恢复重试");
                            continue;
                        }
                        if explicit_color_change {
                            entry.effective.chroma = inplace.chroma;
                            entry.effective.color_depth = inplace.color_depth;
                        }
                        if format_changed {
                            entry.runner.request_idr();
                        }
                        entry.enc_cfg = inplace;
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            };
            if reconfigured_in_place {
                continue;
            }
            // 显式编码/软硬偏好变更时先构建替代运行器，失败则完整保留原健康副屏，
            // 不再先退订破坏既有画面；成功后再原子切换并回收旧实例。
            let mut effective_deps = deps.clone();
            effective_deps.prefer_hardware_encoder = req.prefer_hw;
            effective_deps.prefer_vram_zero_copy =
                effective_deps.prefer_vram_zero_copy && req.prefer_hw;
            let request = EncoderSelectionRequest::new(
                req.codec,
                next_cfg.clone(),
                req.prefer_hw,
                req.peer_caps.supported_codecs.clone(),
                resolve_h264_profile_hint(req.peer_caps),
            );
            let media_config = HostMediaConfig {
                initial_display_id: display_id,
                target_fps: next_cfg.target_fps,
                capture_timeout_ms: 16,
                encoded_queue_depth: 4,
                cursor_queue_depth: 4,
                ..HostMediaConfig::default()
            }
            .with_backpressure_token(peer.video_send_backpressure_token(display_id));
            let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
            match start_host_media_runner_with_request(
                &effective_deps,
                request,
                media_config,
                pool,
                false,
            )
            .await
            {
                Ok(started) => {
                    let new_generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
                    let new_cancel = session_cancel.child_token();
                    let new_rx = started.runner.encoder_recovery_receiver();
                    let new_effective = started.effective;
                    let bridge_task = self.spawn_entry_bridge(
                        display_id,
                        new_generation,
                        &started.runner,
                        Arc::clone(peer),
                        new_cancel.clone(),
                    );
                    let mut replacement = Some(SubordinateEntry {
                        runner: started.runner,
                        requested_codec: req.codec,
                        requested_chroma: req.base_cfg.chroma,
                        requested_color_depth: req.base_cfg.color_depth,
                        codec: new_effective.codec,
                        effective: new_effective,
                        prefer_hw: req.prefer_hw,
                        enc_cfg: started.encoder_config,
                        generation: new_generation,
                        peer_caps: req.peer_caps.clone(),
                        displays: req.displays.to_vec(),
                        cancel: new_cancel.clone(),
                        tasks: vec![bridge_task],
                    });
                    let old = {
                        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                        if let std::collections::hash_map::Entry::Occupied(mut entry) =
                            guard.entry(display_id)
                        {
                            Some(entry.insert(replacement.take().expect("replacement entry")))
                        } else {
                            None
                        }
                    };
                    if let Some(old) = old {
                        self.rebalance();
                        self.spawn_subordinate_recovery_watcher(
                            display_id,
                            new_generation,
                            new_cancel,
                            SubordinateRecoveryRuntime {
                                deps: deps.clone(),
                                peer: Arc::clone(peer),
                                session_cancel: session_cancel.clone(),
                            },
                            new_rx,
                        );
                        stop_entry(old, ShutdownDeadline::from_timeout(Duration::from_secs(2)))
                            .await;
                    } else {
                        new_cancel.cancel();
                        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                        if let Some(mut new_entry) = replacement {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = new_entry.runner.shutdown(deadline);
                            })
                            .await;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, display_id, "副屏重建失败，保留原运行中编码器");
                }
            }
        }
    }

    /// 当虚拟屏拔除或物理拓扑恢复后，自动清理不再存在于拓扑中的从属副屏采集运行器。
    /// 拔屏后立即归还连接带宽，无需等待线程退出。
    pub(crate) async fn prune_removed_displays(&self, active_ids: &HashSet<u16>) {
        let stale: Vec<SubordinateEntry> = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let keys: Vec<u16> = guard
                .keys()
                .copied()
                .filter(|id| !active_ids.contains(id))
                .collect();
            keys.into_iter()
                .filter_map(|id| guard.remove(&id))
                .collect()
        };
        self.rebalance();
        for entry in stale {
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    /// 退订并回收指定 `display_id` 的从属副屏编码器与发送泵（幂等）。
    /// 覆盖主动退订、切屏以及虚拟屏移除三条归还路径。
    pub(crate) async fn unsubscribe_display(&self, display_id: u16) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        if let Some(entry) = removed {
            self.rebalance();
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    /// 会话关闭时并行回收全部从属副屏运行器。
    pub(crate) async fn shutdown_all(&self, deadline: ShutdownDeadline) {
        let entries: Vec<SubordinateEntry> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, e)| e)
            .collect();
        for entry in entries {
            stop_entry(entry, deadline).await;
        }
    }
}

async fn stop_entry(mut entry: SubordinateEntry, deadline: ShutdownDeadline) {
    entry.cancel.cancel();
    let remaining = deadline.remaining();
    let stop_runner = tokio::task::spawn_blocking(move || {
        let _ = entry.runner.shutdown(deadline);
    });
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, stop_runner).await;
    }
    for mut handle in entry.tasks {
        let grace = deadline.remaining().min(Duration::from_millis(200));
        if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
            continue;
        }
        handle.abort();
    }
}
