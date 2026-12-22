//! 无头被控端主媒体线程不可恢复退出时的会话关闭通知子模块。
//!
//! 设计原因：媒体采集/编码 OS 线程因不可恢复采集错误退出后，编码输出通道永久断开；
//! 若无主动通知，控制泵与视频桥会静默存活并让主控端无限等待首帧。此监听任务消费
//! `HostMediaRunner` 的致命退出原因，向主控端发送可读 `SessionClosing`、断开编排器并取消会话任务，
//! 使控制/视频桥按正常关闭路径退出而非在 `Disconnected` 上空转。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    ControlMessage, HostSessionOrchestrator, ShutdownDeadline, ports::transport::PeerTransport,
};
use nndesk_domain::SessionId;
use nndesk_media::HostFatalExitReceiver;
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// 启动单会话主媒体线程致命退出监听任务；正常取消或热重建丢弃旧 runner 时静默退出。
pub(crate) fn spawn_host_media_fatal_watcher(
    mut fatal_exit_rx: HostFatalExitReceiver,
    peer: Arc<IrohPeerTransport>,
    orchestrator: Arc<HostSessionOrchestrator>,
    session_id: SessionId,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(reason) = wait_for_host_media_fatal_exit(&mut fatal_exit_rx, &cancel).await else {
            return;
        };
        if cancel.is_cancelled() {
            return;
        }
        warn!(
            %session_id,
            %reason,
            "The headless host media thread hit an unrecoverable error; sending SessionClosing to the controller and reclaiming the session"
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            peer.send_control(&ControlMessage::SessionClosing {
                reason: reason.clone(),
            }),
        )
        .await;
        let _ = orchestrator
            .disconnect_session(
                session_id,
                &reason,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        cancel.cancel();
        debug!(%session_id, "The headless host fatal media exit triggered session cancellation");
    })
}

/// 等待媒体线程写入可读致命原因；收到会话取消或新旧 runner 替换导致通道关闭时返回 `None`。
async fn wait_for_host_media_fatal_exit(
    fatal_exit_rx: &mut HostFatalExitReceiver,
    cancel: &CancellationToken,
) -> Option<String> {
    loop {
        if let Some(reason) = fatal_exit_rx.borrow().clone() {
            return Some(reason);
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            changed = fatal_exit_rx.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
        }
    }
}
