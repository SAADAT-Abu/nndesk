//! 控制泵只向有界队列投递；窗口工作者独占发现、输入、媒体和恢复顺序。
//! @author kongweiguang

use nndesk_application::{
    ControlMessage as Message, HostSessionRecord,
    ports::{media::EncoderConfig, system::HostPowerControlPort},
};
use nndesk_infrastructure::HostViewportFitController;
use nndesk_transport::{AbrConfig, IrohPeerTransport};
use std::sync::{
    Arc,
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
    pub system: Arc<dyn HostPowerControlPort>,
    pub viewport: Option<Arc<HostViewportFitController>>,
    pub hardware: bool,
    pub vram: bool,
    pub config: EncoderConfig,
    pub abr: AbrConfig,
    pub cancel: CancellationToken,
    pub withdraw: Box<dyn Fn() + Send>,
}

#[derive(Clone)]
pub(crate) struct AppPump {
    sender: mpsc::SyncSender<Message>,
    cancel: CancellationToken,
    clean: Arc<AtomicBool>,
    done: CancellationToken,
}

impl AppPump {
    /// 只在独立应用连接上启动一个阻塞工作者，避免占用 Tokio I/O 线程。
    pub fn start(start: Start) -> Self {
        let (sender, receiver) = mpsc::sync_channel(256);
        let pump = Self {
            sender,
            cancel: start.cancel.clone(),
            clean: Arc::new(false.into()),
            done: CancellationToken::new(),
        };
        let done = pump.done.clone().drop_guard();
        let clean = pump.clean.clone();
        tokio::task::spawn_blocking(move || {
            let _done = done;
            #[cfg(windows)]
            windows::run(start, receiver, clean);
            #[cfg(not(windows))]
            {
                start.cancel.cancel();
                (start.withdraw)();
                drop((
                    start.peer,
                    start.record,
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

    /// 可靠输入不能丢失抬起事件，队列耗尽时撤销整条连接的权限。
    pub fn submit(&self, message: Message) {
        if nndesk_application::host::standalone_app::resize_preview(&message) {
            return;
        }
        if matches!(message, Message::SessionClosing { .. }) {
            self.clean.store(true, Ordering::Release);
            self.cancel.cancel();
        } else if self.sender.try_send(message).is_err() {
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
                        tracing::warn!(%error,"图标提取失败");
                        None
                    }
                }
            })
        });
        tokio::select! {
            _=cancel.cancelled()=>{},
            result=tokio::time::timeout(std::time::Duration::from_secs(6),task)=>{
                let reply=match result{Ok(Ok(message))=>message,_=>Message::AppIconsResponse{icons:vec![]}};
                if let Err(error)=slot.send_control_prefer_p2p(&peer,&reply).await {tracing::warn!(%error,"图标回包失败");}
            }
        }
    });
}
