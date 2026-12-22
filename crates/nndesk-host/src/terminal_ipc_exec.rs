//! `PersistentTerminalPort` 命令分发与增量输出收集（`terminal_ipc` 子模块）。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use nndesk_application::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, PersistentTerminalPort, TerminalOutputChunk,
};
use nndesk_protocol::RemoteTerminalFrame;

/// 在持久化 PTY 端口上执行单条 `RemoteTerminalFrame` 命令并收集即时响应帧。
pub(super) async fn execute_port_command(
    port: &Arc<dyn PersistentTerminalPort>,
    attached_ids: &mut HashSet<String>,
    frame: RemoteTerminalFrame,
) -> Vec<RemoteTerminalFrame> {
    let mut out = Vec::new();
    match frame {
        RemoteTerminalFrame::ListSessions => out.push(listed_frame(port)),
        RemoteTerminalFrame::Open {
            session_id,
            name,
            shell,
            rows,
            cols,
        } => {
            let p = Arc::clone(port);
            let sid = session_id.clone();
            match tokio::task::spawn_blocking(move || p.open_session(sid, name, shell, rows, cols))
                .await
            {
                Ok(Ok(_)) => {
                    attached_ids.insert(session_id);
                    out.push(listed_frame(port));
                    out.extend(collect_port_outputs(port, attached_ids));
                }
                Ok(Err(e)) => out.push(exit_err_frame(session_id, e.to_string())),
                Err(e) => out.push(exit_err_frame(
                    session_id,
                    format!("Starting the terminal failed: {e}"),
                )),
            }
        }
        RemoteTerminalFrame::Attach {
            session_id,
            rows,
            cols,
        } => {
            let p = Arc::clone(port);
            let sid = session_id.clone();
            match tokio::task::spawn_blocking(move || p.attach_session(&sid, rows, cols)).await {
                Ok(Ok((_, replay))) => {
                    attached_ids.insert(session_id.clone());
                    if !replay.is_empty() {
                        out.push(RemoteTerminalFrame::Stdout {
                            session_id,
                            is_replay: true,
                            data: replay,
                        });
                    }
                    out.push(listed_frame(port));
                }
                Ok(Err(e)) => out.push(exit_err_frame(session_id, e.to_string())),
                Err(e) => out.push(exit_err_frame(
                    session_id,
                    format!("Attaching the terminal failed: {e}"),
                )),
            }
        }
        RemoteTerminalFrame::Rename {
            session_id,
            new_name,
        } => {
            let _ = port.rename_session(&session_id, new_name);
            out.push(listed_frame(port));
        }
        RemoteTerminalFrame::Stdin { session_id, data } => {
            if let Err(e) = port.write_stdin(&session_id, &data) {
                out.push(exit_err_frame(session_id, e.to_string()));
            }
        }
        RemoteTerminalFrame::Resize {
            session_id,
            rows,
            cols,
        } => {
            let _ = port.resize_session(&session_id, rows, cols);
        }
        RemoteTerminalFrame::Kill { session_id } => {
            attached_ids.remove(&session_id);
            let p = Arc::clone(port);
            let sid = session_id;
            let _ = tokio::task::spawn_blocking(move || p.kill_session(&sid)).await;
            out.push(listed_frame(port));
        }
        _ => {}
    }
    out
}

/// 非阻塞拉取已附着会话的新增输出与进程退出事件。
pub(super) fn collect_port_outputs(
    port: &Arc<dyn PersistentTerminalPort>,
    attached_ids: &mut HashSet<String>,
) -> Vec<RemoteTerminalFrame> {
    let ids: Vec<String> = attached_ids.iter().cloned().collect();
    let mut out = Vec::new();
    let mut exited = Vec::new();
    for sid in ids {
        let Ok(chunks) = port.drain_output(&sid) else {
            exited.push(sid);
            continue;
        };
        for chunk in chunks {
            match chunk {
                TerminalOutputChunk::Stdout {
                    session_id,
                    is_replay,
                    data,
                } => out.push(RemoteTerminalFrame::Stdout {
                    session_id,
                    is_replay,
                    data,
                }),
                TerminalOutputChunk::Exited {
                    session_id,
                    exit_code,
                    reason,
                } => {
                    exited.push(session_id.clone());
                    out.push(RemoteTerminalFrame::Exit {
                        session_id,
                        exit_code,
                        reason,
                    });
                }
            }
        }
    }
    for sid in exited {
        attached_ids.remove(&sid);
    }
    out
}

fn listed_frame(port: &Arc<dyn PersistentTerminalPort>) -> RemoteTerminalFrame {
    RemoteTerminalFrame::SessionsListed {
        sessions: port.list_sessions().unwrap_or_default(),
        max_sessions: MAX_PERSISTENT_TERMINAL_SESSIONS as u8,
    }
}

fn exit_err_frame(session_id: String, reason: String) -> RemoteTerminalFrame {
    RemoteTerminalFrame::Exit {
        session_id,
        exit_code: -1,
        reason: Some(reason),
    }
}
