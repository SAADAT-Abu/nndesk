//! 单应用视频绑定与解码。
//! @author kongweiguang

use crate::viewer_pumps::ViewerFrameRecoveryGate;
use nndesk_application::{
    AppError, ControlMessage, StreamNegotiation,
    ports::{
        media::{DecodedFrame, EncodedFrame},
        transport::PeerTransport,
    },
};
use nndesk_media::{
    AtomicLatestFrameSlot, DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool,
    ViewerMediaRunner,
};
use nndesk_protocol::{FrameFlags, RemoteAppWindowCommand};
use nndesk_transport::{IrohPeerTransport, VideoRecvEvent};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::Notify,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

type Slot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Binding {
    window_id: u64,
    stream_slot: u16,
    generation: u64,
}
struct Decoder {
    binding: Binding,
    runner: ViewerMediaRunner,
    gate: ViewerFrameRecoveryGate,
}
#[derive(Default)]
struct State {
    decoders: HashMap<u16, Decoder>,
    used_slots: HashSet<u16>,
}

impl State {
    /// 视频与测试共用同一门禁：未绑定帧直接丢弃，单槽断链只刷新对应解码器。
    fn dispatch(
        &mut self,
        event: VideoRecvEvent,
        rtt: u64,
        idr: &IdrQueue,
        _cancel: &CancellationToken,
    ) {
        match event {
            VideoRecvEvent::Frame(frame) => {
                if let Some(decoder) = self.decoders.get_mut(&frame.header.display_id) {
                    let now = Instant::now();
                    let key = frame.header.flags & FrameFlags::KEY_FRAME != 0;
                    let decoder_request = decoder.runner.take_decoder_idr_request()
                        && decoder.gate.on_submit_dropped(rtt, now);
                    let decision =
                        decoder
                            .gate
                            .on_incoming_frame(frame.header.frame_seq, key, rtt, now);
                    let mut request = decoder_request || decision.request_idr;
                    if decision.submit_to_decoder
                        && !decoder.runner.try_submit_encoded(EncodedFrame {
                            header: frame.header,
                            payload: frame.payload,
                        })
                    {
                        request |= decoder.gate.on_submit_dropped(rtt, now);
                    }
                    if request {
                        request_idr(idr, decoder.binding);
                    }
                }
            }
            VideoRecvEvent::StreamReset { display_id } => {
                for decoder in self.decoders.values_mut().filter(|decoder| {
                    display_id.is_none_or(|slot| slot == decoder.binding.stream_slot)
                }) {
                    decoder.runner.request_flush();
                    decoder.gate.reset_awaiting_idr();
                    request_idr(idr, decoder.binding);
                }
            }
        }
    }
}

/// 每个槽位只保留最新一次关键帧请求；重复请求/队列满不得升级为整条连接取消。
#[derive(Default)]
struct IdrQueue {
    pending: Mutex<BTreeMap<u16, Binding>>,
    notify: Notify,
}

impl IdrQueue {
    /// 按槽位覆盖旧请求，保证连续丢包或流重置期间内存有界。
    fn request(&self, binding: Binding) {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(binding.stream_slot, binding);
        self.notify.notify_one();
    }

    /// 异步取出一个待发送请求，取消后不再继续投递。
    async fn next(&self, cancel: &CancellationToken) -> Option<Binding> {
        loop {
            if let Some((_, binding)) = self
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pop_first()
            {
                return Some(binding);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                _ = self.notify.notified() => {}
            }
        }
    }
}

/// 关键帧请求改为可合并投递，任何瞬时压力都不取消共享连接。
fn request_idr(queue: &IdrQueue, binding: Binding) {
    queue.request(binding);
}

/// 视频流终止必须撤销共享会话令牌，确保控制管理器及时启动重连。
fn received_event(
    result: Result<Option<VideoRecvEvent>, AppError>,
    cancel: &CancellationToken,
) -> Option<VideoRecvEvent> {
    match result {
        Ok(Some(event)) => Some(event),
        Ok(None) => {
            cancel.cancel();
            None
        }
        Err(error) => {
            tracing::warn!(%error, "Failed to receive the app window video");
            cancel.cancel();
            None
        }
    }
}

/// 单连接的解码资源由同一个控制器持有；断线后必须创建新实例。
pub(crate) struct Video {
    transport: Arc<dyn PeerTransport>,
    negotiated: StreamNegotiation,
    prefer_hardware: bool,
    cancel: CancellationToken,
    state: Arc<Mutex<State>>,
    idr: Arc<IdrQueue>,
    worker: Option<JoinHandle<()>>,
    control: JoinHandle<()>,
    retired: JoinSet<()>,
}

impl Video {
    /// Iroh 强类型事件区分重置与关闭，禁止把重置误判为整条连接终止。
    pub(crate) fn start(&mut self, peer: Arc<IrohPeerTransport>) {
        if self.worker.is_some() {
            return;
        }
        let state = Arc::clone(&self.state);
        let cancel = self.cancel.clone();
        let idr = self.idr.clone();
        let transport = Arc::clone(&self.transport);
        self.worker = Some(tokio::spawn(async move {
            loop {
                let event = tokio::select! { _ = cancel.cancelled() => break, event = peer.recv_video_event() => event };
                match received_event(event, &cancel) {
                    Some(event) => state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .dispatch(event, u64::from(transport.stats().rtt_ms), &idr, &cancel),
                    None => break,
                }
            }
        }));
    }
}

impl Video {
    /// 控制发送采用独立有界队列，不能让网络背压阻塞视频接收。
    pub(crate) fn new(
        transport: Arc<dyn PeerTransport>,
        negotiated: StreamNegotiation,
        prefer_hardware: bool,
        cancel: CancellationToken,
    ) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let idr = Arc::new(IdrQueue::default());
        let control_state = Arc::clone(&state);
        let control_transport = Arc::clone(&transport);
        let control_cancel = cancel.clone();
        let control_idr = Arc::clone(&idr);
        let control = tokio::spawn(async move {
            while let Some(binding) = control_idr.next(&control_cancel).await {
                let current = control_state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .decoders
                    .get(&binding.stream_slot)
                    .is_some_and(|decoder| decoder.binding == binding);
                if current {
                    let message = ControlMessage::AppWindowCommand {
                        window_id: binding.window_id,
                        generation: binding.generation,
                        command: RemoteAppWindowCommand::RequestIdr,
                    };
                    let result = tokio::select! {
                        _ = control_cancel.cancelled() => break,
                        result = super::send_control(&control_transport, &message) => result,
                    };
                    if let Err(error) = result {
                        tracing::warn!(%error, "Failed to request an app window key frame");
                        control_cancel.cancel();
                        break;
                    }
                }
            }
        });
        Self {
            transport,
            negotiated,
            prefer_hardware,
            cancel,
            state,
            idr,
            worker: None,
            control,
            retired: JoinSet::new(),
        }
    }

    /// 帧头没有代次，连接内禁止重复使用槽位，才能拒绝迟到的旧窗口帧。
    pub(crate) async fn bind(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        width: u32,
        height: u32,
    ) -> Result<Slot, AppError> {
        if window_id == 0 || stream_slot == 0 || generation == 0 || width == 0 || height == 0 {
            return Err(AppError::InvalidState("Invalid app video binding".into()));
        }
        let binding = Binding {
            window_id,
            stream_slot,
            generation,
        };
        {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(decoder) = state
                .decoders
                .get(&stream_slot)
                .filter(|decoder| decoder.binding == binding)
            {
                return Ok(decoder.runner.latest_frame_slot());
            }
            if state.used_slots.contains(&stream_slot) {
                return Err(AppError::InvalidState(
                    "The app video slot was reused within the same connection".into(),
                ));
            }
        }
        let codec = self.negotiated.selected_codec;
        let prefer_hardware = self.prefer_hardware;
        let runner = tokio::task::spawn_blocking(move || {
            let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
            match DecoderFactory::create(codec, prefer_hardware) {
                Ok((_, decoder)) => ViewerMediaRunner::spawn(decoder, 8, Some(pool)),
                Err(err) => {
                    tracing::warn!(
                        ?codec,
                        "Failed to create the initial decoder for the app window; switching to lazy start on the first packet: {err}"
                    );
                    ViewerMediaRunner::spawn_lazy(prefer_hardware, 8, Some(pool))
                }
            }
        })
        .await
        .map_err(|error| AppError::Media(format!("Failed to initialize the app decoder: {error}")))??;
        let sender = Arc::clone(&self.idr);
        runner.set_on_idr_needed(Arc::new(move || {
            request_idr(&sender, binding);
        }));
        let slot = runner.latest_frame_slot();
        let mut gate = ViewerFrameRecoveryGate::new();
        gate.reset_awaiting_idr();
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if self.cancel.is_cancelled() || !state.used_slots.insert(stream_slot) {
                drop(state);
                retire(
                    &mut self.retired,
                    Decoder {
                        binding,
                        runner,
                        gate,
                    },
                );
                return Err(AppError::Cancelled(
                    "The app video binding has expired".into(),
                ));
            }
            let old = state.decoders.iter().find_map(|(&slot, decoder)| {
                (decoder.binding.window_id == window_id).then_some(slot)
            });
            let removed = old.and_then(|slot| state.decoders.remove(&slot));
            state.decoders.insert(
                stream_slot,
                Decoder {
                    binding,
                    runner,
                    gate,
                },
            );
            removed
        };
        if let Some(old) = removed {
            retire(&mut self.retired, old);
        }
        request_idr(&self.idr, binding);
        Ok(slot)
    }

    /// 先关闭旧帧槽再异步回收解码线程，避免窗口继续消费迟到帧。
    pub(crate) fn unbind(&mut self, window_id: u64) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let slot = state.decoders.iter().find_map(|(&slot, decoder)| {
                (decoder.binding.window_id == window_id).then_some(slot)
            });
            slot.and_then(|slot| state.decoders.remove(&slot))
        };
        if let Some(old) = removed {
            retire(&mut self.retired, old);
        }
    }

    /// 取消所有接收并立即封存帧槽，线程汇合在阻塞池执行且受统一时限约束。
    pub(crate) async fn shutdown(&mut self) {
        self.cancel.cancel();
        let decoders = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut state.decoders)
        };
        for (_, decoder) in decoders {
            retire(&mut self.retired, decoder);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        if let Some(mut worker) = self.worker.take() {
            match tokio::time::timeout_at(deadline, &mut worker).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(%error, "The app video receive thread exited abnormally")
                }
                Err(_) => {
                    worker.abort();
                    tracing::error!(
                        "The app video receive thread did not finish before the deadline"
                    );
                }
            }
        }
        match tokio::time::timeout_at(deadline, &mut self.control).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(%error, "The app video control thread exited abnormally")
            }
            Err(_) => {
                self.control.abort();
                tracing::error!("The app video control thread did not finish before the deadline");
            }
        }
        while !self.retired.is_empty() {
            match tokio::time::timeout_at(deadline, self.retired.join_next()).await {
                Ok(Some(Err(error))) => {
                    tracing::error!(%error, "Failed to reclaim the app decode thread")
                }
                Ok(_) => {}
                Err(_) => {
                    tracing::error!("The app decode thread was not reclaimed before the deadline");
                    self.retired.abort_all();
                    break;
                }
            }
        }
    }
}

impl Drop for Video {
    /// 异常退出也撤销所有帧槽，防止遗留视频任务和窗口继续接收旧会话数据。
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
        self.control.abort();
        let decoders = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut state.decoders)
        };
        for (_, decoder) in decoders {
            retire(&mut self.retired, decoder);
        }
        if !self.retired.is_empty() {
            tracing::warn!("The app video did not wait for the revoked decoder to finish");
        }
    }
}

/// 关闭旧槽后才释放解码器，确保其在途输出不会写入已失效窗口。
fn retire(retired: &mut JoinSet<()>, decoder: Decoder) {
    while let Some(result) = retired.try_join_next() {
        if let Err(error) = result {
            tracing::error!(%error, "Failed to reclaim the app decode thread");
        }
    }
    let slot = decoder.runner.latest_frame_slot();
    slot.close();
    slot.clear();
    retired.spawn_blocking(move || drop(decoder));
}

#[cfg(test)]
#[path = "../../tests/suites/standalone_video.rs"]
mod tests;
