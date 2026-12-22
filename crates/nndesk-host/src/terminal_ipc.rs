//! Session 0 `--terminal-helper` 严格 DACL 命名管道服务端与 `--worker` Plane 3 转发桥接（`terminal_ipc`）。
//!
//! @author kongweiguang

#[path = "terminal_ipc_exec.rs"]
mod exec;

use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

use nndesk_application::{AppError, PersistentTerminalPort, ports::transport::BulkStream};
#[cfg(windows)]
use nndesk_protocol::ProtocolError;
use nndesk_protocol::{BulkFrame, RemoteTerminalFrame};
#[cfg(windows)]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
#[cfg(windows)]
use tracing::warn;

use exec::{collect_port_outputs, execute_port_command};

use crate::terminal_security::TerminalPipeManifest;
#[cfg(windows)]
use crate::terminal_security::build_terminal_pipe_sddl;

#[cfg(windows)]
const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// 无头被控端（含前台控制台与 Session 0 Worker）的远程终端后端策略。
#[derive(Clone)]
pub enum RemoteTerminalBackend {
    Disabled { reason: String },
    Local(Arc<dyn PersistentTerminalPort>),
    NamedPipe { pipe_name: String },
    ManifestDir { root: PathBuf, session_id: u32 },
}

impl Default for RemoteTerminalBackend {
    fn default() -> Self {
        Self::Disabled {
            reason: "This host has not enabled the persistent remote terminal or has no interactive signed-in user yet".to_owned(),
        }
    }
}

/// 在 `--terminal-helper` 进程中运行严格限定 `LocalSystem + user_sid` DACL 的命名管道服务端循环。
pub async fn run_terminal_helper_pipe_server(
    pipe_name: &str,
    user_sid: &str,
    port: Arc<dyn PersistentTerminalPort>,
    cancel: CancellationToken,
) -> Result<(), AppError> {
    #[cfg(windows)]
    {
        let mut next_server = create_dacl_named_pipe_server(pipe_name, user_sid)?;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                res = next_server.connect() => {
                    if let Err(err) = res {
                        warn!("--terminal-helper failed while waiting for a named pipe client connection: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        next_server = create_dacl_named_pipe_server(pipe_name, user_sid)?;
                        continue;
                    }
                    let connected = next_server;
                    next_server = create_dacl_named_pipe_server(pipe_name, user_sid)?;
                    let port_conn = Arc::clone(&port);
                    let conn_cancel = cancel.child_token();
                    tokio::spawn(async move {
                        serve_pipe_connection(connected, port_conn, conn_cancel).await;
                    });
                }
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, user_sid, port, cancel);
        Err(AppError::InvalidState(
            "This platform is not Windows, so the named pipe --terminal-helper is not supported"
                .to_owned(),
        ))
    }
}

/// 处理来自主控端的单条 Plane 3 `RemoteTerminal` 批量流。
pub async fn handle_remote_terminal_bulk_stream(
    stream: Box<dyn BulkStream>,
    backend: RemoteTerminalBackend,
    cancel: CancellationToken,
) {
    match backend {
        RemoteTerminalBackend::Disabled { reason } => {
            reject_remote_terminal_stream(&*stream, &reason).await;
            let _ = stream.close().await;
        }
        RemoteTerminalBackend::Local(port) => {
            serve_bulk_with_local_port(stream, port, cancel).await;
        }
        RemoteTerminalBackend::NamedPipe { pipe_name } => {
            bridge_bulk_to_named_pipe(stream, &pipe_name, cancel).await;
        }
        RemoteTerminalBackend::ManifestDir { root, session_id } => {
            match TerminalPipeManifest::read_validated(&root, session_id) {
                Some(manifest) => {
                    bridge_bulk_to_named_pipe(stream, &manifest.pipe_name, cancel).await;
                }
                None => {
                    reject_remote_terminal_stream(
                        &*stream,
                        "The host currently has no signed-in interactive user session (creating a terminal is strictly forbidden on the lock screen/SYSTEM secure state)",
                    )
                    .await;
                    let _ = stream.close().await;
                }
            }
        }
    }
}

/// 在权限不足或无登录用户时读取首帧并回发 v3 `RemoteTerminalFrame::Exit` 拒绝帧。
pub async fn reject_remote_terminal_stream(stream: &dyn BulkStream, reason: &str) {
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

#[cfg(windows)]
fn create_dacl_named_pipe_server(
    pipe_name: &str,
    user_sid: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, AppError> {
    use windows_sys::Win32::{
        Foundation::{INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX},
        System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        },
    };

    let sddl = build_terminal_pipe_sddl(user_sid)?;
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(core::iter::once(0)).collect();
    let pipe_wide: Vec<u16> = pipe_name
        .encode_utf16()
        .chain(core::iter::once(0))
        .collect();

    let mut sd_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
    // SAFETY: `sddl_wide` 为合法 NUL 结尾 SDDL 宽字符串；返回的 `sd_ptr` 在创建管道后立即释放。
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd_ptr,
            core::ptr::null_mut(),
        )
    };
    if sd_ok == 0 || sd_ptr.is_null() {
        return Err(AppError::PermissionDenied(
            "Failed to compile the terminal named pipe SDDL security descriptor".to_owned(),
        ));
    }

    let sec_attrs = SECURITY_ATTRIBUTES {
        nLength: core::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd_ptr,
        bInheritHandle: 0,
    };

    // SAFETY: 显式传入严格限定 `SY + UserSid` 的 DACL 与 `PIPE_REJECT_REMOTE_CLIENTS` 防网络 SMB 访问。
    let raw_handle = unsafe {
        CreateNamedPipeW(
            pipe_wide.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &sec_attrs,
        )
    };
    // SAFETY: 内核已完成安全描述符拷贝，立即释放 `sd_ptr`。
    unsafe {
        let _ = LocalFree(sd_ptr);
    }

    if raw_handle.is_null() || raw_handle == INVALID_HANDLE_VALUE {
        return Err(AppError::Transport(format!(
            "Failed to create the protected terminal named pipe {pipe_name}"
        )));
    }

    // SAFETY: `raw_handle` 是带 `FILE_FLAG_OVERLAPPED` 的新建独占命名管道句柄。
    unsafe {
        tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(raw_handle.cast())
            .map_err(|err| {
                AppError::Transport(format!(
                    "Failed to bind the async named pipe server to IOCP: {err}"
                ))
            })
    }
}

async fn bridge_bulk_to_named_pipe(
    stream: Box<dyn BulkStream>,
    pipe_name: &str,
    cancel: CancellationToken,
) {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut client_opt = None;
        for _ in 0..10 {
            if let Ok(c) = ClientOptions::new().open(pipe_name) {
                client_opt = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let Some(pipe_client) = client_opt else {
            reject_remote_terminal_stream(
                &*stream,
                "Cannot connect to the persistent terminal daemon pipe of the signed-in user session (the user may have signed out)",
            )
            .await;
            let _ = stream.close().await;
            return;
        };

        let (mut pipe_r, mut pipe_w) = tokio::io::split(pipe_client);
        let stream: Arc<dyn BulkStream> = Arc::from(stream);
        let c_up = cancel.child_token();
        let c_down = c_up.clone();
        let stop_on_up = c_up.clone();
        let stop_on_down = c_up.clone();

        let s_up = Arc::clone(&stream);
        let up_task = tokio::spawn(async move {
            loop {
                let inbound = tokio::select! {
                    _ = c_up.cancelled() => break,
                    res = s_up.recv_frame() => match res {
                        Ok(Some(BulkFrame::RemoteTerminal(f))) => f,
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(_) => break,
                    }
                };
                if write_ipc_frame(&mut pipe_w, &inbound).await.is_err() {
                    break;
                }
            }
            stop_on_up.cancel();
        });

        let s_down = Arc::clone(&stream);
        let down_task = tokio::spawn(async move {
            loop {
                let outbound = tokio::select! {
                    _ = c_down.cancelled() => break,
                    res = read_ipc_frame(&mut pipe_r) => match res {
                        Ok(Some(f)) => f,
                        Ok(None) | Err(_) => break,
                    }
                };
                if s_down
                    .send_frame(&BulkFrame::RemoteTerminal(outbound))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            stop_on_down.cancel();
        });

        let _ = tokio::join!(up_task, down_task);
        let _ = stream.close().await;
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, cancel);
        reject_remote_terminal_stream(
            &*stream,
            "This platform does not support the Windows named pipe terminal bridge",
        )
        .await;
        let _ = stream.close().await;
    }
}

#[cfg(windows)]
async fn serve_pipe_connection(
    mut pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    port: Arc<dyn PersistentTerminalPort>,
    cancel: CancellationToken,
) {
    let mut attached_ids: HashSet<String> = HashSet::new();
    let mut poll_tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            inbound = read_ipc_frame(&mut pipe) => {
                match inbound {
                    Ok(Some(frame)) => {
                        for reply in execute_port_command(&port, &mut attached_ids, frame).await {
                            if write_ipc_frame(&mut pipe, &reply).await.is_err() {
                                return;
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            _ = poll_tick.tick(), if !attached_ids.is_empty() => {
                for reply in collect_port_outputs(&port, &mut attached_ids) {
                    if write_ipc_frame(&mut pipe, &reply).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

async fn serve_bulk_with_local_port(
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
                        for reply in execute_port_command(&port, &mut attached_ids, frame).await {
                            if stream.send_frame(&BulkFrame::RemoteTerminal(reply)).await.is_err() {
                                let _ = stream.close().await;
                                return;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            _ = poll_tick.tick(), if !attached_ids.is_empty() => {
                for reply in collect_port_outputs(&port, &mut attached_ids) {
                    if stream.send_frame(&BulkFrame::RemoteTerminal(reply)).await.is_err() {
                        let _ = stream.close().await;
                        return;
                    }
                }
            }
        }
    }
    let _ = stream.close().await;
}

#[cfg(windows)]
async fn write_ipc_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &RemoteTerminalFrame,
) -> Result<(), AppError> {
    let payload = serde_json::to_vec(frame).map_err(|e| {
        AppError::Protocol(ProtocolError::Codec(format!(
            "Failed to encode the terminal IPC frame: {e}"
        )))
    })?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(AppError::Protocol(ProtocolError::Codec(
            "The terminal IPC frame exceeds the 4MiB safety limit".to_owned(),
        )));
    }
    writer
        .write_u32_le(payload.len() as u32)
        .await
        .map_err(|e| {
            AppError::Transport(format!(
                "Failed to write the terminal IPC frame length: {e}"
            ))
        })?;
    writer.write_all(&payload).await.map_err(|e| {
        AppError::Transport(format!("Failed to write the terminal IPC payload: {e}"))
    })?;
    writer
        .flush()
        .await
        .map_err(|e| AppError::Transport(format!("Failed to flush the terminal IPC pipe: {e}")))
}

#[cfg(windows)]
async fn read_ipc_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<RemoteTerminalFrame>, AppError> {
    let len = match reader.read_u32_le().await {
        Ok(n) => n as usize,
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => {
            return Err(AppError::Transport(format!(
                "Reading the terminal IPC frame header ended: {err}"
            )));
        }
    };
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(AppError::Protocol(ProtocolError::Codec(format!(
            "Illegal terminal IPC frame length: {len}"
        ))));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(|e| {
        AppError::Transport(format!("Failed to read the terminal IPC payload: {e}"))
    })?;
    serde_json::from_slice(&buf).map(Some).map_err(|e| {
        AppError::Protocol(ProtocolError::Codec(format!(
            "Failed to decode the terminal IPC frame: {e}"
        )))
    })
}
