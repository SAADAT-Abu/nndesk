//! 桌面内嵌被控端 Plane 3 `RemoteTerminalFrame` 与本地 `PersistentTerminalPort` 桥接执行器（`host_bulk` 子模块）：
//! - 桌面态被控端运行在当前登录交互用户上下文中，直接托管本地持久化 PTY 池（最多 5 个命名会话）；
//! - 传输流断开仅停止本连接输出拉取，绝不杀死后台 PTY 会话；仅收到显式 `Kill` 才销毁对应会话。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use nndesk_application::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, PersistentTerminalPort, TerminalOutputChunk,
    ports::transport::BulkStream,
};
use nndesk_protocol::{BulkFrame, RemoteTerminalFrame};
use tokio_util::sync::CancellationToken;

/// 在权限不足或终端未启用时回发明确 v3 `RemoteTerminalFrame::Exit` 拒绝帧。
pub(crate) async fn reject_remote_terminal_stream(stream: &dyn BulkStream, reason: &str) {
    if let Ok(Ok(Some(BulkFrame::RemoteTerminal(first)))) =
        tokio::time::timeout(Duration::from_secs(2), stream.recv_frame()).await
    {
        let sid = match first {
            RemoteTerminalFrame::Open { session_id, .. }
            | RemoteTerminalFrame::Attach { session_id, .. }
            | RemoteTerminalFrame::Stdin { session_id, .. }
            | RemoteTerminalFrame::Resize { session_id, .. }
            | RemoteTerminalFrame::Rename { session_id, .. }
            | RemoteTerminalFrame::Kill { session_id } => session_id,
            RemoteTerminalFrame::ListSessions => "list".to_owned(),
            _ => "rejected".to_owned(),
        };
        let _ = stream
            .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                session_id: sid,
                exit_code: -1,
                reason: Some(reason.to_owned()),
            }))
            .await;
    }
}

/// 驱动单条 Plane 3 持久化远程终端双向转发流。
pub(crate) async fn handle_persistent_terminal_stream(
    stream: Box<dyn BulkStream>,
    port: Arc<dyn PersistentTerminalPort>,
    cancel: CancellationToken,
) {
    let mut attached_ids: HashSet<String> = HashSet::new();
    let mut poll_tick = tokio::time::interval(Duration::from_millis(20));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            inbound = stream.recv_frame() => {
                match inbound {
                    Ok(Some(BulkFrame::RemoteTerminal(frame))) => {
                        if !handle_inbound_frame(&*stream, &port, &mut attached_ids, frame).await {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            _ = poll_tick.tick(), if !attached_ids.is_empty() => {
                if !drain_attached_outputs(&*stream, &port, &mut attached_ids).await {
                    break;
                }
            }
        }
    }

    let _ = stream.close().await;
}

async fn handle_inbound_frame(
    stream: &dyn BulkStream,
    port: &Arc<dyn PersistentTerminalPort>,
    attached_ids: &mut HashSet<String>,
    frame: RemoteTerminalFrame,
) -> bool {
    match frame {
        RemoteTerminalFrame::ListSessions => send_sessions_listed(stream, port).await,
        RemoteTerminalFrame::Open {
            session_id,
            name,
            shell,
            rows,
            cols,
        } => {
            let port_cl = Arc::clone(port);
            let sid = session_id.clone();
            let open_res = tokio::task::spawn_blocking(move || {
                port_cl.open_session(sid, name, shell, rows, cols)
            })
            .await;
            match open_res {
                Ok(Ok(_info)) => {
                    attached_ids.insert(session_id);
                    if !send_sessions_listed(stream, port).await {
                        return false;
                    }
                    drain_attached_outputs(stream, port, attached_ids).await
                }
                Ok(Err(err)) => send_exit_error(stream, session_id, err.to_string()).await,
                Err(err) => {
                    send_exit_error(
                        stream,
                        session_id,
                        format!("Failed to start the terminal: {err}"),
                    )
                    .await
                }
            }
        }
        RemoteTerminalFrame::Attach {
            session_id,
            rows,
            cols,
        } => {
            let port_cl = Arc::clone(port);
            let sid = session_id.clone();
            let attach_res =
                tokio::task::spawn_blocking(move || port_cl.attach_session(&sid, rows, cols)).await;
            match attach_res {
                Ok(Ok((_info, replay))) => {
                    attached_ids.insert(session_id.clone());
                    if !replay.is_empty()
                        && stream
                            .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdout {
                                session_id,
                                is_replay: true,
                                data: replay,
                            }))
                            .await
                            .is_err()
                    {
                        return false;
                    }
                    send_sessions_listed(stream, port).await
                }
                Ok(Err(err)) => send_exit_error(stream, session_id, err.to_string()).await,
                Err(err) => {
                    send_exit_error(
                        stream,
                        session_id,
                        format!("Failed to attach the terminal: {err}"),
                    )
                    .await
                }
            }
        }
        RemoteTerminalFrame::Rename {
            session_id,
            new_name,
        } => {
            let _ = port.rename_session(&session_id, new_name);
            send_sessions_listed(stream, port).await
        }
        RemoteTerminalFrame::Stdin { session_id, data } => {
            if let Err(err) = port.write_stdin(&session_id, &data) {
                return send_exit_error(stream, session_id, err.to_string()).await;
            }
            true
        }
        RemoteTerminalFrame::Resize {
            session_id,
            rows,
            cols,
        } => {
            let _ = port.resize_session(&session_id, rows, cols);
            true
        }
        RemoteTerminalFrame::Kill { session_id } => {
            attached_ids.remove(&session_id);
            let port_cl = Arc::clone(port);
            let sid = session_id.clone();
            let _ = tokio::task::spawn_blocking(move || port_cl.kill_session(&sid)).await;
            send_sessions_listed(stream, port).await
        }
        _ => true,
    }
}

async fn drain_attached_outputs(
    stream: &dyn BulkStream,
    port: &Arc<dyn PersistentTerminalPort>,
    attached_ids: &mut HashSet<String>,
) -> bool {
    let ids: Vec<String> = attached_ids.iter().cloned().collect();
    let mut exited_ids = Vec::new();
    for sid in ids {
        let Ok(chunks) = port.drain_output(&sid) else {
            exited_ids.push(sid);
            continue;
        };
        for chunk in chunks {
            match chunk {
                TerminalOutputChunk::Stdout {
                    session_id,
                    is_replay,
                    data,
                } => {
                    if stream
                        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdout {
                            session_id,
                            is_replay,
                            data,
                        }))
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                TerminalOutputChunk::Exited {
                    session_id,
                    exit_code,
                    reason,
                } => {
                    exited_ids.push(session_id.clone());
                    if stream
                        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                            session_id,
                            exit_code,
                            reason,
                        }))
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
            }
        }
    }
    for sid in exited_ids {
        attached_ids.remove(&sid);
    }
    true
}

async fn send_sessions_listed(
    stream: &dyn BulkStream,
    port: &Arc<dyn PersistentTerminalPort>,
) -> bool {
    let sessions = port.list_sessions().unwrap_or_default();
    stream
        .send_frame(&BulkFrame::RemoteTerminal(
            RemoteTerminalFrame::SessionsListed {
                sessions,
                max_sessions: MAX_PERSISTENT_TERMINAL_SESSIONS as u8,
            },
        ))
        .await
        .is_ok()
}

async fn send_exit_error(stream: &dyn BulkStream, session_id: String, reason: String) -> bool {
    stream
        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
            session_id,
            exit_code: -1,
            reason: Some(reason),
        }))
        .await
        .is_ok()
}
