//! 无头被控端单入站会话运行句柄（`RunningHostSession`）与有界优雅回收实现（拆离自 `session_pumps.rs`）。
//!
//! 设计约束：
//! - 确保单会话断开、重连顶替或宿主机整体关闭时，同步撤回会话级虚拟文件剪贴板挂载与授权货架，
//!   释放修饰键、还原默认麦克风与系统安全控制，并按 `ShutdownDeadline` 回收主/副屏媒体线程与后台任务。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AudioEndpointPort, ShutdownDeadline,
    ports::{
        media::{AudioPlayer, InputInjector},
        system::HostPowerControlPort,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_media::HostMediaRunner;
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::subordinate::SubordinateDisplayMap;
use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    session_control::{SessionControlState, restore_system_control_bounded},
    session_vclip_bridge::HostVirtualClipboardMount,
};

/// 单个入站会话运行句柄。
pub struct RunningHostSession {
    pub(super) app: Option<super::app::AppPump>,
    pub(super) session_id: SessionId,
    pub(crate) interactive: bool,
    pub(super) peer: Arc<IrohPeerTransport>,
    pub(super) webrtc_slot: WebRtcSessionSlot,
    pub(super) granted_mode: AccessMode,
    pub(super) cancel: CancellationToken,
    pub(super) reclaim_notify: CancellationToken,
    pub(super) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(super) subordinate_runners: SubordinateDisplayMap,
    pub(super) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(super) system_control: Arc<dyn HostPowerControlPort>,
    pub(super) audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub(super) control_state: Arc<SessionControlState>,
    pub(super) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(super) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(super) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(super) voice_intercom_enabled: Arc<AtomicBool>,
    pub(super) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(super) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(super) tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回当前运行会话的唯一会话 ID。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 返回当前会话绑定的底层 `IrohPeerTransport` 句柄。
    pub fn peer(&self) -> &Arc<IrohPeerTransport> {
        &self.peer
    }

    /// 返回本会话的子取消令牌副本。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 返回控制泵完成有序清理（释放超级屏并按 `handled_closing` 恢复账本/显示）后才触发的回收通知令牌。
    pub fn reclaim_token(&self) -> CancellationToken {
        self.reclaim_notify.clone()
    }

    /// 返回本会话是否已进入取消态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 按绝对截止时间执行正常退出的全量资源与系统状态有界回收。
    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.shutdown_inner(deadline, true).await;
    }

    /// 同对端重连顶替旧会话时回收旧管线：保留视口账本交由新会话继承，避免闪退还原窗口。
    pub async fn shutdown_for_reconnect(self, deadline: ShutdownDeadline) {
        self.control_state
            .viewport_fit_touched
            .store(false, Ordering::SeqCst);
        self.shutdown_inner(deadline, false).await;
    }

    /// 统一回收逻辑：撤回虚拟剪贴板挂载与货架、清理语音与输入修饰键、按 `active_client_exit` 恢复系统控制并关闭媒体与任务。
    async fn shutdown_inner(self, deadline: ShutdownDeadline, active_client_exit: bool) {
        self.cancel.cancel();
        self.reclaim_notify.cancel();
        if let Some(app) = self.app {
            if tokio::time::timeout(deadline.remaining(), app.shutdown())
                .await
                .is_err()
            {
                tracing::error!("The separate app pump took longer than the deadline to close");
            }
            self.vclip_mount.withdraw();
            let _ = self.virtual_clip_shelf.clear_and_withdraw();
            self.webrtc_slot.shutdown();
            for mut task in self.tasks {
                if tokio::time::timeout(deadline.remaining(), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            }
            return;
        }
        self.vclip_mount.withdraw();
        let _ = self.virtual_clip_shelf.clear_and_withdraw();
        self.webrtc_slot.shutdown();
        let voice_wait = deadline.remaining().min(Duration::from_secs(2));
        let _voice_guard = if voice_wait.is_zero() {
            None
        } else {
            tokio::time::timeout(voice_wait, self.voice_op_lock.lock())
                .await
                .ok()
        };
        self.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        self.voice_intercom_enabled.store(false, Ordering::SeqCst);
        *self.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(ref ep) = self.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }
        drop(_voice_guard);
        if self.granted_mode == AccessMode::FullControl {
            let _ = self
                .injector
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release_all_modifiers();
            restore_system_control_bounded(
                self.system_control.clone(),
                Arc::clone(&self.control_state),
                active_client_exit,
            )
            .await;
        }
        self.subordinate_runners.shutdown_all(deadline).await;
        let runner = self
            .media_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}
