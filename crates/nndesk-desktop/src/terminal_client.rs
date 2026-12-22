//! 主控端 Plane 3 持久化远程终端桥接实现（`DesktopTerminalBridge`）：
//! - **零 GPUI 主线程阻塞**：预先在异步通道拉取 `SessionsListed` 快照与系统剪贴板文本缓存，
//!   所有 UI 交互（新建/附着/按键输入/缩放/重命名/终止）均以 0ms 写入异步队列；
//! - **断线无损重附着**：窗口关闭仅关闭 Plane 3 转发子流而保留远端持久化 PTY 会话（仅显式关闭页签才发 `Kill`）；
//!   若底层连接闪断，自动通过 `DesktopRuntime::get_or_connect_file_transport` 重连并重新 `Attach` 恢复历史回放！
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    BulkChannelKind, MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalOutputChunk, TerminalSessionInfo,
    ports::{
        system::{ClipboardPayload, ClipboardPort},
        transport::BulkStream,
    },
};
use nndesk_domain::{DeviceId, validate_terminal_dimensions};
use nndesk_protocol::{BulkFrame, RemoteTerminalFrame};
use nndesk_ui::TerminalSessionBridge;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::runtime::DesktopRuntime;

struct TerminalBridgeState {
    sessions: Vec<TerminalSessionInfo>,
    events: VecDeque<TerminalOutputChunk>,
    clipboard_text: Option<String>,
}

/// 生产级持久化远程终端会话桥接器（连接 `TerminalView` 与 Plane 3 `RemoteTerminalFrame`）。
pub struct DesktopTerminalBridge {
    runtime: Arc<DesktopRuntime>,
    state: Arc<Mutex<TerminalBridgeState>>,
    cmd_tx: mpsc::UnboundedSender<RemoteTerminalFrame>,
    cancel: CancellationToken,
}

impl DesktopTerminalBridge {
    /// 在后台 Tokio 任务中建立（或复用）目标设备 Plane 3 `RemoteTerminal` 流，预拉取远端持久会话列表并返回就绪桥接句柄。
    pub async fn connect_and_prefetch(
        runtime: Arc<DesktopRuntime>,
        device_id: DeviceId,
    ) -> Result<Arc<Self>, String> {
        let (_ep, transport, _from_cache) =
            runtime.get_or_connect_file_transport(device_id).await?;
        let stream = transport
            .open_bulk_stream(BulkChannelKind::RemoteTerminal)
            .await
            .map_err(|err| {
                format!("Failed to open the remote terminal encrypted bulk stream: {err}")
            })?;

        let mut initial_sessions = Vec::new();
        let mut initial_events = VecDeque::new();
        stream
            .send_frame(&BulkFrame::RemoteTerminal(
                RemoteTerminalFrame::ListSessions,
            ))
            .await
            .map_err(|err| {
                format!("Failed to request the remote persistent terminal list: {err}")
            })?;

        if let Ok(Ok(Some(BulkFrame::RemoteTerminal(frame)))) =
            tokio::time::timeout(Duration::from_secs(5), stream.recv_frame()).await
        {
            match frame {
                RemoteTerminalFrame::SessionsListed { sessions, .. } => {
                    initial_sessions = sessions;
                }
                RemoteTerminalFrame::Stdout {
                    session_id,
                    is_replay,
                    data,
                } => {
                    initial_events.push_back(TerminalOutputChunk::Stdout {
                        session_id,
                        is_replay,
                        data,
                    });
                }
                RemoteTerminalFrame::Exit {
                    session_id,
                    exit_code,
                    reason,
                } => {
                    if exit_code < 0
                        && let Some(msg) = reason
                    {
                        let _ = stream.close().await;
                        return Err(msg);
                    }
                    initial_events.push_back(TerminalOutputChunk::Exited {
                        session_id,
                        exit_code,
                        reason,
                    });
                }
                _ => {}
            }
        }

        let initial_clip = match runtime.clipboard.read().await {
            Ok(Some(ClipboardPayload::Text(t))) => Some(t),
            _ => None,
        };

        let state = Arc::new(Mutex::new(TerminalBridgeState {
            sessions: initial_sessions,
            events: initial_events,
            clipboard_text: initial_clip,
        }));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        spawn_terminal_io_pump(
            Arc::clone(&runtime),
            device_id,
            stream,
            cmd_rx,
            Arc::clone(&state),
            cancel.child_token(),
        );
        spawn_clipboard_cache_sync(
            Arc::clone(&runtime),
            Arc::clone(&state),
            cancel.child_token(),
        );

        Ok(Arc::new(Self {
            runtime,
            state,
            cmd_tx,
            cancel,
        }))
    }

    /// 终端窗口关闭时停止本地转发流与剪贴板同步（远端持久化 PTY 会话保持后台常驻不销毁）。
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

fn spawn_terminal_io_pump(
    runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    mut active_stream: Box<dyn BulkStream>,
    mut cmd_rx: mpsc::UnboundedReceiver<RemoteTerminalFrame>,
    state: Arc<Mutex<TerminalBridgeState>>,
    cancel: CancellationToken,
) {
    let rt_handle = runtime.runtime_handle.clone();
    rt_handle.spawn(async move {
        loop {
            let stream_broken = loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = active_stream.close().await;
                        return;
                    }
                    maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                        Some(frame) => {
                            if active_stream
                                .send_frame(&BulkFrame::RemoteTerminal(frame))
                                .await
                                .is_err()
                            {
                                break true;
                            }
                        }
                        None => {
                            let _ = active_stream.close().await;
                            return;
                        }
                    },
                    inbound = active_stream.recv_frame() => match inbound {
                        Ok(Some(BulkFrame::RemoteTerminal(frame))) => {
                            apply_inbound_terminal_frame(&state, frame);
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break true,
                    }
                }
            };

            let _ = active_stream.close().await;
            if !stream_broken || cancel.is_cancelled() {
                break;
            }

            // 底层连接闪断时自动重连并按当前存活会话重发 Attach 以恢复历史环形缓冲。
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(600)) => {}
            }
            let Ok((_, transport, _)) = runtime.get_or_connect_file_transport(device_id).await
            else {
                continue;
            };
            let Ok(reconnected) = transport
                .open_bulk_stream(BulkChannelKind::RemoteTerminal)
                .await
            else {
                continue;
            };
            active_stream = reconnected;
            let active_tabs: Vec<(String, u16, u16)> = state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .sessions
                .iter()
                .filter(|s| s.alive)
                .map(|s| (s.session_id.clone(), s.rows, s.cols))
                .collect();
            let _ = active_stream
                .send_frame(&BulkFrame::RemoteTerminal(
                    RemoteTerminalFrame::ListSessions,
                ))
                .await;
            for (sid, rows, cols) in active_tabs {
                let _ = active_stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Attach {
                        session_id: sid,
                        rows,
                        cols,
                    }))
                    .await;
            }
            debug!(%device_id, "The remote terminal bulk stream reattached losslessly after a brief drop");
        }
    });
}

fn apply_inbound_terminal_frame(state: &Mutex<TerminalBridgeState>, frame: RemoteTerminalFrame) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match frame {
        RemoteTerminalFrame::SessionsListed { sessions, .. } => {
            guard.sessions = sessions;
        }
        RemoteTerminalFrame::Stdout {
            session_id,
            is_replay,
            data,
        } => {
            guard.events.push_back(TerminalOutputChunk::Stdout {
                session_id,
                is_replay,
                data,
            });
        }
        RemoteTerminalFrame::Exit {
            session_id,
            exit_code,
            reason,
        } => {
            if let Some(item) = guard
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
            {
                item.alive = false;
            }
            guard.events.push_back(TerminalOutputChunk::Exited {
                session_id,
                exit_code,
                reason,
            });
        }
        _ => {}
    }
}

fn spawn_clipboard_cache_sync(
    runtime: Arc<DesktopRuntime>,
    state: Arc<Mutex<TerminalBridgeState>>,
    cancel: CancellationToken,
) {
    let clip = Arc::clone(&runtime.clipboard);
    let rt_handle = runtime.runtime_handle.clone();
    rt_handle.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(600));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Ok(Some(ClipboardPayload::Text(text))) = clip.read().await {
                        state.lock().unwrap_or_else(|p| p.into_inner()).clipboard_text = Some(text);
                    }
                }
            }
        }
    });
}

impl TerminalSessionBridge for DesktopTerminalBridge {
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, String> {
        let _ = self.cmd_tx.send(RemoteTerminalFrame::ListSessions);
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .clone())
    }

    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let alive_count = guard.sessions.iter().filter(|s| s.alive).count();
        if alive_count >= MAX_PERSISTENT_TERMINAL_SESSIONS {
            return Err(format!(
                "The persistent terminal session limit was reached (at most {MAX_PERSISTENT_TERMINAL_SESSIONS}). Please close an idle session first"
            ));
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            name: name.clone(),
            shell: shell.clone().unwrap_or_else(|| "default".to_owned()),
            rows,
            cols,
            created_at_unix_secs: now_secs,
            alive: true,
        };
        info.validate().map_err(|e| e.to_string())?;
        guard.sessions.push(info.clone());
        drop(guard);

        self.cmd_tx
            .send(RemoteTerminalFrame::Open {
                session_id,
                name,
                shell,
                rows,
                cols,
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())?;
        Ok(info)
    }

    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        let info = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let entry = guard
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
                .ok_or_else(|| "Target persistent terminal session not found".to_owned())?;
            entry.rows = rows;
            entry.cols = cols;
            entry.clone()
        };
        self.cmd_tx
            .send(RemoteTerminalFrame::Attach {
                session_id: session_id.to_owned(),
                rows,
                cols,
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())?;
        Ok((info, Vec::new()))
    }

    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), String> {
        let trimmed = new_name.trim().to_owned();
        if trimmed.is_empty() {
            return Err("The terminal session name cannot be empty".to_owned());
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
            {
                entry.name = trimmed.clone();
            }
        }
        self.cmd_tx
            .send(RemoteTerminalFrame::Rename {
                session_id: session_id.to_owned(),
                new_name: trimmed,
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())
    }

    fn send_stdin(&self, session_id: &str, data: Vec<u8>) -> Result<(), String> {
        self.cmd_tx
            .send(RemoteTerminalFrame::Stdin {
                session_id: session_id.to_owned(),
                data,
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())
    }

    fn resize_session(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
            {
                entry.rows = rows;
                entry.cols = cols;
            }
        }
        self.cmd_tx
            .send(RemoteTerminalFrame::Resize {
                session_id: session_id.to_owned(),
                rows,
                cols,
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())
    }

    fn kill_session(&self, session_id: &str) -> Result<(), String> {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.sessions.retain(|s| s.session_id != session_id);
        }
        self.cmd_tx
            .send(RemoteTerminalFrame::Kill {
                session_id: session_id.to_owned(),
            })
            .map_err(|_| "The remote terminal transport channel is closed".to_owned())
    }

    fn poll_events(&self) -> Vec<TerminalOutputChunk> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .events
            .drain(..)
            .collect()
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clipboard_text = Some(text.to_owned());
        let clip = Arc::clone(&self.runtime.clipboard);
        let payload = ClipboardPayload::Text(text.to_owned());
        self.runtime.runtime_handle.spawn(async move {
            if let Err(err) = clip.write(&payload).await {
                warn!("Failed to write the copied terminal text to the system clipboard: {err}");
            }
        });
        Ok(())
    }

    fn read_clipboard_text(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clipboard_text
            .clone()
    }
}
