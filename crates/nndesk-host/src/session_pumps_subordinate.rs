//! 无头被控端单连接多屏从属编码器注册表（`SubordinateDisplayMap`）、免视频轻量会话空注入器与 Plane 1 Datagram 泵。
//!
//! @author kongweiguang

#[path = "session_pumps_datagram.rs"]
mod datagram;

pub(super) use datagram::{DatagramRxArgs, spawn_datagram_rx_task};

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    AppError, CodecCapabilities, ReliableInputEvent, ShutdownDeadline,
    ports::media::{DisplayInfo, EncoderConfig, InputInjector},
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig, HostMediaRunner,
};
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{SessionPumpDeps, start_host_media_runner};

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
    codec: VideoCodecKind,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

/// 单会话内按 `display_id` 去重托管的从属副屏 `HostMediaRunner` 映射表与按屏隔离的视频序号分配器。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap {
    inner: Arc<Mutex<HashMap<u16, SubordinateEntry>>>,
    budget: Arc<nndesk_media::pipeline::stream_budget::StreamBudget>,
    wire_seqs: Arc<Mutex<HashMap<u16, u64>>>,
    webrtc_bridge: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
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
        }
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

    /// 为主屏与各拆出副屏分别按 `display_id` 分配严格连续递增的 `frame_seq` 并零拷贝同步入队（优先走已升级的 WebRTC P2P）。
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

    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }

    /// 按加入后的流数预分配，启动成功才提交拓扑变更。
    pub(crate) async fn subscribe_display(
        &self,
        deps: &SessionPumpDeps,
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
        let runner = start_host_media_runner(
            &effective_deps,
            codec,
            enc_cfg.clone(),
            media_config,
            pool,
            peer_caps,
        )
        .await?;
        runner.request_idr();

        let sub_cancel = session_cancel.child_token();
        let rx = runner.encoded_receiver().clone();
        let peer_video = Arc::clone(peer);
        let seq_sender = self.clone();
        let c_bridge = sub_cancel.clone();
        let bridge_task = tokio::task::spawn_blocking(move || {
            while !c_bridge.is_cancelled() {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(mut frame) => {
                        frame.header.display_id = display_id;
                        if seq_sender
                            .send_sequenced_video_frame_owned(
                                &peer_video,
                                frame.header,
                                frame.payload,
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) if err.is_timeout() => {}
                    Err(_) => break,
                }
            }
        });

        let duplicate = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.get(&display_id) {
                existing.runner.request_idr();
                Some(SubordinateEntry {
                    runner,
                    codec,
                    prefer_hw,
                    enc_cfg,
                    cancel: sub_cancel,
                    tasks: vec![bridge_task],
                })
            } else {
                guard.insert(
                    display_id,
                    SubordinateEntry {
                        runner,
                        codec,
                        prefer_hw,
                        enc_cfg,
                        cancel: sub_cancel,
                        tasks: vec![bridge_task],
                    },
                );
                None
            }
        };
        self.rebalance();
        if let Some(dup) = duplicate {
            stop_entry(dup, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
        }
        Ok(())
    }

    /// 主会话执行 `UpdateProfile` 或 `SetHardwareCodec` 时同步热更新或重建全部活跃从属副屏运行器。
    /// 热切换时保留各屏尺寸，原地重配与重建均只使用单屏份额。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &SessionPumpDeps,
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

            let reconfigured = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = guard.get_mut(&display_id) {
                    if entry.codec == req.codec && entry.prefer_hw == req.prefer_hw {
                        let fmt_changed = entry.enc_cfg.chroma != next_cfg.chroma
                            || entry.enc_cfg.color_depth != next_cfg.color_depth;
                        if let Err(err) = entry.runner.reconfigure(next_cfg.clone()) {
                            tracing::warn!(%err, display_id, "副屏重配失败");
                            continue;
                        }
                        if fmt_changed {
                            entry.runner.request_idr();
                        }
                        entry.enc_cfg = next_cfg.clone();
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            };
            if reconfigured {
                continue;
            }
            self.unsubscribe_display(display_id).await;
            if let Err(err) = self
                .subscribe_display(
                    deps,
                    peer,
                    session_cancel,
                    SubscribeDisplayRequest {
                        display_id,
                        codec: req.codec,
                        base_cfg: &next_cfg,
                        peer_caps: req.peer_caps,
                        displays: req.displays,
                        prefer_hw: req.prefer_hw,
                    },
                )
                .await
            {
                tracing::warn!(%err, display_id, "副屏重建失败");
            }
        }
    }

    /// 拔除虚拟屏或恢复物理拓扑后自动清理已移除显示器的从属运行器。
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
