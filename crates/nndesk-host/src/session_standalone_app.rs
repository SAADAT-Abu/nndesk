//! 控制泵只向有界队列投递；窗口工作者独占发现、输入、媒体和恢复顺序。
//! @author kongweiguang

use nndesk_application::{
    ControlMessage as Message, HostSessionRecord,
    host::standalone_app::{PointerCoalescer, is_coalescible_pointer},
    ports::{media::EncoderConfig, system::HostPowerControlPort},
};
use nndesk_infrastructure::HostViewportFitController;
use nndesk_transport::{AbrConfig, IrohPeerTransport};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
#[path = "standalone_windows.rs"]
mod windows;

pub(crate) struct Start {
    pub peer: Arc<IrohPeerTransport>,
    pub record: HostSessionRecord,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub system: Arc<dyn HostPowerControlPort>,
    pub viewport: Option<Arc<HostViewportFitController>>,
    pub hardware: bool,
    pub vram: bool,
    pub config: EncoderConfig,
    pub abr: AbrConfig,
    pub cancel: CancellationToken,
    pub withdraw: Box<dyn Fn() + Send>,
}

/// 输入提交门锁 + 可替换指针合并区；保证指针先于后续点击/按键投入有序通道。
#[derive(Clone, Default)]
pub(crate) struct InputPumpState {
    gate: Arc<Mutex<()>>,
    pointers: Arc<Mutex<PointerCoalescer>>,
}

impl InputPumpState {
    fn drain_pointers(&self, sender: &mpsc::SyncSender<Message>) {
        let mut pending = std::mem::take(
            &mut *self
                .pointers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        for message in pending.take() {
            // 指针可替换，瞬时满队直接丢弃旧移动，绝不因此中止会话。
            if sender.try_send(message).is_err() {
                break;
            }
        }
    }

    /// 仅失效指定绑定的待发指针移动，保留兄弟窗口排队事件与顺序屏障。
    #[cfg(windows)]
    pub(crate) fn remove_pointers_binding(
        &self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
    ) {
        let _gate = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.pointers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove_binding(window_id, stream_slot, generation);
    }

    /// 工作线程与提交方共用同一门锁，保证取出的最新指针不会越过已入队的点击/按键。
    /// 只有 Windows 窗口工作者会在自建消息循环里摘取合并指针，其他平台没有调用方。
    #[cfg(windows)]
    pub(crate) fn take_pointers(&self) -> Vec<Message> {
        let _gate = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.pointers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

#[derive(Clone)]
pub(crate) struct AppPump {
    sender: mpsc::SyncSender<Message>,
    input: InputPumpState,
    cancel: CancellationToken,
    clean: Arc<AtomicBool>,
    done: CancellationToken,
}

impl AppPump {
    /// 只在独立应用连接上启动一个阻塞工作者，避免占用 Tokio I/O 线程。
    pub fn start(start: Start) -> Self {
        let (sender, receiver) = mpsc::sync_channel(256);
        let input = InputPumpState::default();
        let pump = Self {
            sender,
            input: input.clone(),
            cancel: start.cancel.clone(),
            clean: Arc::new(false.into()),
            done: CancellationToken::new(),
        };
        let done = pump.done.clone().drop_guard();
        let clean = pump.clean.clone();
        tokio::task::spawn_blocking(move || {
            let _done = done;
            #[cfg(windows)]
            windows::run(start, receiver, clean, input);
            #[cfg(not(windows))]
            {
                start.cancel.cancel();
                (start.withdraw)();
                drop((
                    start.peer,
                    start.record,
                    // 非 Windows 只有 Windows 工作者会读该字段；显式取出以完成释放，避免死代码告警。
                    start.orchestrator,
                    start.system,
                    start.viewport,
                    start.hardware,
                    start.vram,
                    start.config,
                    start.abr,
                    receiver,
                    clean,
                ));
            }
        });
        pump
    }

    /// 指针移动按绑定合并，点击/按键/释放屏障保持有界有序；只有不可合并队列真正溢出才撤销连接。
    pub fn submit(&self, message: Message) {
        if nndesk_application::host::standalone_app::resize_preview(&message) {
            return;
        }
        if matches!(message, Message::SessionClosing { .. }) {
            self.clean.store(true, Ordering::Release);
            self.cancel.cancel();
            return;
        }
        if is_coalescible_pointer(&message) {
            let _ = self
                .input
                .pointers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(message);
            return;
        }
        let _gate = self
            .input
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.input.drain_pointers(&self.sender);
        if self.sender.try_send(message).is_err() {
            tracing::warn!(
                cancellation_reason = "InputQueueFull",
                queue_depth = 256,
                "The single app reliable input queue is exhausted; cancelling the session to avoid losing the key-up barrier"
            );
            self.cancel.cancel();
        }
    }

    /// 控制 EOF 与主动关停进入同一个有序清理路径。
    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.done.cancelled().await;
    }
}

/// 运行期探测不能用编译平台代替，锁屏和服务桌面都不能授权。
pub(crate) fn interactive() -> bool {
    #[cfg(windows)]
    {
        windows::desktop().is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 图标只能从本机目录提取，限制并发避免阻塞 OS 线程池。
pub(crate) fn icons(
    peer: Arc<IrohPeerTransport>,
    system: Arc<dyn HostPowerControlPort>,
    paths: Vec<String>,
    cancel: CancellationToken,
    slot: crate::host_ext_handlers::WebRtcSessionSlot,
) {
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(permit) = LIMIT.try_acquire() else {
        slot.try_enqueue_or_p2p(&peer, Message::AppIconsResponse { icons: vec![] });
        return;
    };
    tokio::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            nndesk_application::host::standalone_app::app_icons(paths, |path| {
                match system.extract_app_icon_png(path) {
                    Ok(icon) => icon,
                    Err(error) => {
                        tracing::warn!(%error,"Icon extraction failed");
                        None
                    }
                }
            })
        });
        tokio::select! {
            _=cancel.cancelled()=>{},
            result=tokio::time::timeout(std::time::Duration::from_secs(6),task)=>{
                let reply=match result{Ok(Ok(message))=>message,_=>Message::AppIconsResponse{icons:vec![]}};
                if let Err(error)=slot.send_control_prefer_p2p(&peer,&reply).await {tracing::warn!(%error,"Icon response failed");}
            }
        }
    });
}
