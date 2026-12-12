//! 主控端活跃会话内部运行任务与主/副屏解码线程集合（拆离自 `viewer_session_lifecycle.rs`）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::ShutdownDeadline;
use nndesk_media::ViewerMediaRunner;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 主控端活跃会话内部运行任务与主/副屏解码线程集合。
pub struct ActiveViewerPipelines {
    pub(crate) local_clip_shelf: Arc<nndesk_application::tools::VirtualClipboardShelf>,
    pub(crate) cancel: CancellationToken,
    pub(crate) decoder_runner: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(crate) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(crate) tasks: Vec<JoinHandle<()>>,
}

impl ActiveViewerPipelines {
    /// 单独停止并回收指定拆出副屏的从属解码 OS 线程。
    pub(crate) async fn stop_secondary_decoder(&self, display_id: u16) {
        let runner = self
            .secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        if let Some(mut runner) = runner {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking(move || {
                    let _ = runner.shutdown(stop_deadline);
                }),
            )
            .await;
        }
    }

    /// 先取消再撤销本代授权，即使共享截止时间已耗尽也不会跳过货架清理。
    pub(crate) async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        self.local_clip_shelf.clear_and_withdraw();
        let mut runners: Vec<ViewerMediaRunner> = self
            .secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, r)| r)
            .collect();
        if let Some(primary) = self
            .decoder_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            runners.push(primary);
        }
        for mut runner in runners {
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
