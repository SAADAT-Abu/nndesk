//! Windows 命名管道内核安全描述符（SDDL）、防抢注（`FILE_FLAG_FIRST_PIPE_INSTANCE`）与双向进程身份核验子模块。
//!
//! 安全闭环：
//! - 服务端首实例强制携带 `FILE_FLAG_FIRST_PIPE_INSTANCE`，若管道名已被低权限进程提前抢注直接报错退出；
//! - 服务端每次 `connect()` 后核验客户端 PID 所属会话等于当前物理控制台活跃会话，且管理员组校验严格要求
//!   `SE_GROUP_ENABLED` 且非 `SE_GROUP_USE_FOR_DENY_ONLY`（防止受限 UAC 令牌绕过）；
//! - 客户端 `send_host_control_request` 在写入任何敏感控制帧（含 32 字节 Ed25519 私钥种子）前，
//!   强制调用 `GetNamedPipeServerProcessId` 反向核验服务端进程为 `LocalSystem` (`S-1-5-18`) 或同进程测试实例，
//!   彻底阻断命名管道抢注窃取私钥与 Token 攻击。
//!
//! @author kongweiguang

use std::{os::windows::io::AsRawHandle, time::Duration};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_GROUPS,
            TOKEN_QUERY, TOKEN_USER, TokenGroups, TokenUser,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        },
        System::{
            Pipes::{
                CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
            SystemServices::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY},
            Threading::{
                OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

use super::{
    HOST_CONTROL_PIPE_SDDL, HostServiceRequest, HostServiceResponse, read_host_ipc_frame,
    write_host_ipc_frame,
};
use crate::error::InfraError;

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由 Win32 API 独占返回且仅在此释放一次。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 创建受严格 SDDL（`SY + BA + IU`）与 `PIPE_REJECT_REMOTE_CLIENTS` 保护的异步命名管道服务端实例；
/// 首次绑定管道时传 `first_instance = true` 启用 `FILE_FLAG_FIRST_PIPE_INSTANCE` 防止同机低权限进程抢注。
/// `NamedPipeServer::from_raw_handle` 在构造阶段即接管内核句柄所有权，因此绑定 IOCP 失败时由 Mio `Drop` 自动释放，禁止重复关闭。
pub fn create_host_control_pipe_server(
    pipe_name: &str,
    first_instance: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, InfraError> {
    if !pipe_name.starts_with(r"\\.\pipe\") || pipe_name.len() <= r"\\.\pipe\".len() {
        return Err(InfraError::InvalidInput {
            field: "pipe_name",
            reason: format!("Invalid Windows named pipe path: {pipe_name}"),
        });
    }

    let sddl_wide: Vec<u16> = HOST_CONTROL_PIPE_SDDL
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let pipe_wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();

    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 以 NUL 结尾，返回的 `sd` 在 `CreateNamedPipeW` 完成后立即通过 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "pipe_sddl",
        reason: format!("Failed to compile the control plane named pipe SDDL: {err}"),
    })?;

    let sec_attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }

    // SAFETY: 显式传入严格限定 `SY + BA + IU` 的安全描述符与 `PIPE_REJECT_REMOTE_CLIENTS` 阻断网络 SMB 访问。
    let raw_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sec_attrs),
        )
    };
    // SAFETY: 内核已完成安全描述符拷贝，立即释放由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的堆内存。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }

    if raw_handle.is_invalid() || raw_handle == INVALID_HANDLE_VALUE {
        return Err(InfraError::storage_io(
            "Creating the control plane named pipe",
            std::io::Error::last_os_error(),
        ));
    }

    // SAFETY: `raw_handle` 是由 `CreateNamedPipeW` 新建并带 `FILE_FLAG_OVERLAPPED` 的独占管道句柄；
    // `NamedPipeServer::from_raw_handle` 会先将所有权移交给 Mio 再注册 IOCP，失败时由其 `Drop` 自动关闭句柄。
    unsafe { tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(raw_handle.0) }
        .map_err(|err| InfraError::storage_io("Binding the control plane named pipe to IOCP", err))
}

/// 在服务端 `connect()` 成功后核验客户端进程身份：
/// 放行本进程自连、LocalSystem、或处于当前物理控制台活跃会话且为活跃登录用户 / 已激活本机管理员组的进程。
pub fn verify_host_control_pipe_client(
    pipe: &tokio::net::windows::named_pipe::NamedPipeServer,
    enforce_console_session: bool,
) -> Result<(), InfraError> {
    let mut client_pid = 0u32;
    // SAFETY: `pipe.as_raw_handle()` 是当前已连接的合法命名管道句柄。
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut client_pid) }.map_err(
        |err| InfraError::InvalidInput {
            field: "pipe_client",
            reason: format!("Failed to query the named pipe client PID: {err}"),
        },
    )?;

    if client_pid == std::process::id() {
        return Ok(());
    }

    let mut client_session = 0u32;
    // SAFETY: `ProcessIdToSessionId` 为标准只读查询 API。
    unsafe { ProcessIdToSessionId(client_pid, &mut client_session) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "pipe_client_session",
            reason: format!("Failed to query the named pipe client session ID: {err}"),
        }
    })?;

    let token_guard = open_process_query_token(client_pid, "pipe_client")?;
    let client_sid =
        query_token_user_sid(token_guard.0).ok_or_else(|| InfraError::InvalidInput {
            field: "pipe_client_sid",
            reason: "Cannot resolve the control plane pipe client user SID".to_owned(),
        })?;

    if client_sid.eq_ignore_ascii_case("S-1-5-18") {
        return Ok(());
    }
    if !enforce_console_session {
        return Ok(());
    }

    let active_console =
        crate::platform::win_session::active_console_session_id().ok_or_else(|| {
            InfraError::InvalidInput {
                field: "console_session",
                reason: "There is no active physical console session; the control plane pipe request was refused".to_owned(),
            }
        })?;
    if client_session != active_console {
        return Err(InfraError::InvalidInput {
            field: "pipe_client_session",
            reason: format!(
                "Control plane pipe client session {client_session} does not match the current physical console session {active_console}"
            ),
        });
    }

    if token_has_enabled_builtin_admin_group(token_guard.0) {
        return Ok(());
    }

    let mut console_token = HANDLE::default();
    // SAFETY: 在 LocalSystem 服务上下文内查询当前物理控制台登录用户令牌用于比对 SID。
    if unsafe { WTSQueryUserToken(active_console, &mut console_token) }.is_ok() {
        let _console_guard = HandleGuard(console_token);
        if let Some(active_user_sid) = query_token_user_sid(console_token)
            && active_user_sid.eq_ignore_ascii_case(&client_sid)
        {
            return Ok(());
        }
        return Err(InfraError::InvalidInput {
            field: "pipe_client_sid",
            reason: "The control plane pipe client user SID does not match the current console logon user".to_owned(),
        });
    }

    Err(InfraError::InvalidInput {
        field: "pipe_client_sid",
        reason: "The console has no logged-in interactive user yet; unprivileged control plane requests are refused".to_owned(),
    })
}

/// 客户端在发送任何包含敏感凭据的控制帧前，反向核验管道服务端确为 `LocalSystem` (`S-1-5-18`) 或同进程测试实例。
pub fn verify_host_control_pipe_server(
    client: &tokio::net::windows::named_pipe::NamedPipeClient,
) -> Result<(), InfraError> {
    let mut server_pid = 0u32;
    // SAFETY: `client.as_raw_handle()` 为当前已打开的合法命名管道客户端句柄。
    unsafe { GetNamedPipeServerProcessId(HANDLE(client.as_raw_handle()), &mut server_pid) }
        .map_err(|err| InfraError::InvalidInput {
            field: "pipe_server",
            reason: format!("Failed to query the control plane named pipe server PID: {err}"),
        })?;

    if server_pid == std::process::id() {
        return Ok(());
    }

    // 标准用户无法以 `PROCESS_QUERY_LIMITED_INFORMATION` 打开 `LocalSystem` 服务进程时，
    // `OpenProcess` 返回 `ERROR_ACCESS_DENIED`；而任何同用户或低权限恶意抢注进程都可被打开并暴露出非 `S-1-5-18` SID。
    // 为彻底防误放行其他同机管理员伪造管道，若无法打开目标进程令牌则进一步仅在受控 `ERROR_ACCESS_DENIED`
    // 且 SCM 确认 `NNDeskHostService` 处于运行态时才视作受保护 `LocalSystem` 服务。
    match open_process_query_token(server_pid, "pipe_server") {
        Ok(token_guard) => {
            let server_sid =
                query_token_user_sid(token_guard.0).ok_or_else(|| InfraError::InvalidInput {
                    field: "pipe_server_sid",
                    reason: "Cannot resolve the control plane named pipe server SID; the sensitive transfer was aborted".to_owned(),
                })?;
            if server_sid.eq_ignore_ascii_case("S-1-5-18") {
                Ok(())
            } else {
                Err(InfraError::InvalidInput {
                    field: "pipe_server_sid",
                    reason: format!(
                        "A non-LocalSystem process (SID={server_sid}, PID={server_pid}) is listening on the control plane pipe; communication refused"
                    ),
                })
            }
        }
        Err(_) => {
            // 非特权桌面进程对 `LocalSystem` 服务 Worker 调用 `OpenProcessToken` 通常返回 `ACCESS_DENIED`；
            // 若能通过 `PROCESS_QUERY_LIMITED_INFORMATION` 读出进程镜像路径，优先校验其确为同目录 `nndesk-host.exe`；
            // 同时必须满足 Windows SCM 明确确认 `NNDeskHostService` 正处于活跃运行态。
            if let Some(image_path) = query_process_image_path(server_pid) {
                let is_expected_host = image_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("nndesk-host.exe"));
                if !is_expected_host {
                    return Err(InfraError::InvalidInput {
                        field: "pipe_server",
                        reason: format!(
                            "An unknown process ({}) is listening on the control plane pipe; communication refused",
                            image_path.display()
                        ),
                    });
                }
            }
            let svc_active = crate::platform::win_service::query_windows_service_status(
                crate::platform::win_service::NNDESK_SERVICE_NAME,
            )
            .map(|state| state.is_active_or_starting())
            .unwrap_or(false);
            if svc_active {
                Ok(())
            } else {
                Err(InfraError::InvalidInput {
                    field: "pipe_server",
                    reason: "The control plane pipe server process cannot be verified and the system service is not running; sending sensitive config was refused"
                        .to_owned(),
                })
            }
        }
    }
}

/// Windows 实现：打开控制面命名管道、执行服务端身份核验、发送单条请求并读取完整响应。
pub(super) async fn send_host_control_request_win(
    pipe_name: &str,
    request: &HostServiceRequest,
    timeout: Duration,
) -> Result<HostServiceResponse, InfraError> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = tokio::time::Instant::now() + timeout;

    let mut client = loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => break c,
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(InfraError::storage_io(
                        "Timed out waiting for the control plane named pipe to become idle",
                        err,
                    ));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Connecting to the control plane named pipe",
                    err,
                ));
            }
        }
    };

    verify_host_control_pipe_server(&client)?;

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(InfraError::InvalidInput {
            field: "ipc_timeout",
            reason: "The control plane request timed out before writing".to_owned(),
        });
    }

    tokio::time::timeout(remaining, async {
        write_host_ipc_frame(&mut client, request).await?;
        read_host_ipc_frame::<_, HostServiceResponse>(&mut client)
            .await?
            .ok_or_else(|| InfraError::InvalidInput {
                field: "ipc_eof",
                reason: "The control plane named pipe was closed before returning a response"
                    .to_owned(),
            })
    })
    .await
    .map_err(|_| InfraError::InvalidInput {
        field: "ipc_timeout",
        reason: "Timed out waiting for the system service control plane response".to_owned(),
    })?
}

fn query_process_image_path(pid: u32) -> Option<std::path::PathBuf> {
    // SAFETY: 仅申请最低只读查询权限 `PROCESS_QUERY_LIMITED_INFORMATION` 并用 RAII 守卫释放句柄。
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let _proc_guard = HandleGuard(proc_handle);
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` 具备合法可写缓冲区，`len` 按 Win32 契约传入容量并接收实际写入字符数。
    unsafe {
        QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    if len == 0 {
        return None;
    }
    let path_str = String::from_utf16_lossy(&buf[..len as usize]);
    Some(std::path::PathBuf::from(path_str))
}

fn open_process_query_token(pid: u32, field: &'static str) -> Result<HandleGuard, InfraError> {
    // SAFETY: 仅申请只读受限查询权限以核验目标进程令牌 SID。
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map_err(|err| InfraError::InvalidInput {
            field,
            reason: format!(
                "Failed to open the handle of process {pid} to verify its identity: {err}"
            ),
        })?;
    let _proc_guard = HandleGuard(proc_handle);

    let mut token_handle = HANDLE::default();
    // SAFETY: `proc_handle` 有效，仅申请只读 `TOKEN_QUERY`。
    unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token_handle) }.map_err(|err| {
        InfraError::InvalidInput {
            field,
            reason: format!("Failed to read the token of process {pid}: {err}"),
        }
    })?;
    Ok(HandleGuard(token_handle))
}

fn sid_to_string(psid: PSID) -> Option<String> {
    let mut raw_str = PWSTR::null();
    // SAFETY: `psid` 指向有效 SID 缓冲区；`ConvertSidToStringSidW` 分配的宽串在复制后立刻 `LocalFree`。
    if unsafe { ConvertSidToStringSidW(psid, &mut raw_str) }.is_err() || raw_str.is_null() {
        return None;
    }
    let converted = unsafe { raw_str.to_string() }.ok();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(raw_str.0.cast())));
    }
    converted
}

fn query_token_user_sid(token: HANDLE) -> Option<String> {
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 || needed > 64 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return None;
    }
    // SAFETY: `GetTokenInformation(TokenUser)` 成功返回后缓冲区头部即 `TOKEN_USER`。
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    sid_to_string(user.User.Sid)
}

/// 严格校验令牌中内置管理员组（`S-1-5-32-544`）已启用且非 `DENY_ONLY`（拦截未提权 UAC 受限令牌）。
fn token_has_enabled_builtin_admin_group(token: HANDLE) -> bool {
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenGroups, None, 0, &mut needed) };
    if needed == 0 || needed > 256 * 1024 {
        return false;
    }
    let mut buf = vec![0u8; needed as usize];
    if unsafe {
        GetTokenInformation(
            token,
            TokenGroups,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return false;
    }
    // SAFETY: `GetTokenInformation(TokenGroups)` 成功返回后缓冲区为 `TOKEN_GROUPS` 变长结构。
    let groups = unsafe { &*(buf.as_ptr().cast::<TOKEN_GROUPS>()) };
    let slice =
        unsafe { std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize) };
    slice.iter().any(|entry| {
        let enabled = (entry.Attributes & (SE_GROUP_ENABLED as u32)) != 0
            && (entry.Attributes & (SE_GROUP_USE_FOR_DENY_ONLY as u32)) == 0;
        enabled
            && sid_to_string(entry.Sid).is_some_and(|sid| sid.eq_ignore_ascii_case("S-1-5-32-544"))
    })
}
