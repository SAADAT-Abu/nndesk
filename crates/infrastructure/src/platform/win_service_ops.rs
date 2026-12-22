//! Windows SCM 服务运行态只读查询、幂等安装/路径校准、崩溃自动重启配置与机器级数据目录 ACL 保护子模块。
//!
//! 设计约束：
//! - `query_windows_service_status` 仅申请 `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS`，普通标准用户进程可直接只读探测；
//! - `ensure_service_data_dir_acl` 使用语言无关内置 SID（`*S-1-5-18` `SYSTEM` 与 `*S-1-5-32-544` `Administrators`），
//!   跨中/英/日文 Windows 一致锁定 `%ProgramData%\nnDesk\host`，杜绝非特权本地用户读取服务 Vault 密钥；
//! - `install_or_update_windows_service` 幂等支持“首次安装”与“升级覆盖路径校准”，并自动配置崩溃后 5s 重启策略并等待进入运行态。
//!
//! @author kongweiguang

use std::path::Path;

use crate::error::InfraError;

use super::{WindowsServiceConfig, validate_service_name};

/// Windows 后台系统服务（`NNDeskHostService`）当前运行状态分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostServiceRuntimeState {
    /// 尚未在 Windows SCM 中注册服务。
    NotInstalled,
    /// 已注册服务，但当前处于停止态。
    Stopped,
    /// 服务正在启动过渡中。
    StartPending,
    /// 服务正在稳定运行。
    Running,
    /// 服务正在停止过渡中。
    StopPending,
    /// 非 Windows 平台不支持 Windows SCM 系统服务。
    Unsupported,
}

impl HostServiceRuntimeState {
    /// 判断服务是否已处于运行或正在启动态（桌面端据此进入委派等待而非启动重复内置监听）。
    pub const fn is_active_or_starting(self) -> bool {
        matches!(self, Self::Running | Self::StartPending)
    }
}

/// 只读探测指定 Windows 服务在 SCM 中的当前状态（普通标准用户进程可调用，无副作用）。
#[cfg(windows)]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, GetLastError},
        System::Services::{
            OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
            SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
            SERVICE_STOP_PENDING, SERVICE_STOPPED,
        },
    };
    use windows::core::PCWSTR;

    use super::{ScHandleGuard, to_wide_null};

    validate_service_name(service_name)?;
    let name_w = to_wide_null(service_name);

    // SAFETY: 仅申请只读连接权限打开本机 SCM，句柄立即交由 RAII 守卫释放。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|err| InfraError::InvalidInput {
            field: "scm",
            reason: format!("Failed to connect to the Windows Service Control Manager to query the status: {err}"),
        })?;
    let _scm_guard = ScHandleGuard(scm);

    // SAFETY: `name_w` 以 NUL 结尾，仅请求只读 `SERVICE_QUERY_STATUS`。
    let service = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) }
    {
        Ok(handle) => handle,
        Err(err) => {
            let last = unsafe { GetLastError() };
            if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                || last == ERROR_SERVICE_DOES_NOT_EXIST
            {
                return Ok(HostServiceRuntimeState::NotInstalled);
            }
            return Err(InfraError::InvalidInput {
                field: "service",
                reason: format!("Failed to query Windows service {service_name}: {err}"),
            });
        }
    };
    let _svc_guard = ScHandleGuard(service);

    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` 句柄有效且具备 `SERVICE_QUERY_STATUS` 权限。
    unsafe { QueryServiceStatus(service, &mut status) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "service_status",
            reason: format!("Failed to read the status of Windows service {service_name}: {err}"),
        }
    })?;

    Ok(match status.dwCurrentState {
        SERVICE_RUNNING => HostServiceRuntimeState::Running,
        SERVICE_START_PENDING => HostServiceRuntimeState::StartPending,
        SERVICE_STOP_PENDING => HostServiceRuntimeState::StopPending,
        SERVICE_STOPPED => HostServiceRuntimeState::Stopped,
        _ => HostServiceRuntimeState::Stopped,
    })
}

/// 非 Windows 平台始终返回 `HostServiceRuntimeState::Unsupported`。
#[cfg(not(windows))]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    validate_service_name(service_name)?;
    Ok(HostServiceRuntimeState::Unsupported)
}

/// 创建机器级系统服务数据目录并施加仅限 `SYSTEM` + `Administrators` 访问的 NTFS ACL（防止标准用户读取服务 Vault）。
#[cfg(windows)]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SYSTEM_SID_ACL: &str = "*S-1-5-18:(OI)(CI)F";
    const ADMINS_SID_ACL: &str = "*S-1-5-32-544:(OI)(CI)F";

    std::fs::create_dir_all(dir)
        .map_err(|err| InfraError::storage_io("Creating the system service data directory", err))?;

    let system_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    let icacls_path = system_root.join("System32").join("icacls.exe");
    let output = Command::new(&icacls_path)
        .arg(dir)
        .args(["/inheritance:r", "/grant:r", SYSTEM_SID_ACL, ADMINS_SID_ACL])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| InfraError::SystemControl {
            action: "service_dir_acl",
            reason: format!(
                "Calling {} to lock the service data directory permissions failed: {err}",
                icacls_path.display()
            ),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(InfraError::SystemControl {
            action: "service_dir_acl",
            reason: format!(
                "Configuring the ACL of service data directory {} failed (exit={:?}): {} {}",
                dir.display(),
                output.status.code(),
                stdout.trim(),
                stderr.trim()
            ),
        });
    }
    Ok(())
}

/// 非 Windows 平台按常规目录创建处理。
#[cfg(not(windows))]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    std::fs::create_dir_all(dir)
        .map_err(|err| InfraError::storage_io("Creating the system service data directory", err))
}

/// 等待 Windows 服务退出过渡态的轮询步长（250ms）。
#[cfg(windows)]
const SERVICE_STOP_POLL_INTERVAL_MS: u64 = 250;

/// 等待 Windows 服务停止或退出 `STOP_PENDING` 的最大轮询次数（48 × 250ms = 12s）。
#[cfg(windows)]
const SERVICE_STOP_POLL_MAX_ATTEMPTS: usize = 48;

/// `CreateServiceW` 遇到 `ERROR_SERVICE_MARKED_FOR_DELETE` 时的最大退避重试次数（20 × 250ms = 5s）。
#[cfg(windows)]
const CREATE_SERVICE_DELETE_RETRY_LIMIT: usize = 20;

/// 幂等安装或更新 Windows 宿主服务、配置崩溃自动重启策略并立即启动至运行态（需要管理员权限）。
///
/// 关键稳健性处理：
/// - 打开 SCM 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE`，确保既有服务更新与新建均具合法权限；
/// - `CreateServiceW` / `OpenServiceW` 取得的句柄在循环内立即由 `ScHandleGuard` 接管，避免 `ChangeServiceConfigW` 失败时句柄泄漏；
/// - `CreateServiceW` 若遇 `ERROR_SERVICE_MARKED_FOR_DELETE`（1072），最多退避 20 × 250ms 等待 SCM 清理；
/// - 若现有服务处于 `SERVICE_STOP_PENDING`，等待预算放宽至 12s（48 × 250ms），超时仍未退出停止态直接报错；
/// - `StartServiceW` 若遇 `ERROR_SERVICE_ALREADY_RUNNING`（1056），立即复查 SCM 真实状态：
///   若已运行则直接成功返回，若处于 `SERVICE_STOP_PENDING` 则等待停止后再重试启动，若已为 `SERVICE_STOPPED` 则单次重试启动再等待就绪。
#[cfg(windows)]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    use std::time::{Duration, Instant};

    use windows::Win32::{
        Foundation::{
            ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
            GetLastError,
        },
        System::Services::{
            ChangeServiceConfig2W, ChangeServiceConfigW, CreateServiceW, OpenSCManagerW,
            OpenServiceW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART, SC_MANAGER_CONNECT,
            SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
            SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
            SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP_PENDING,
            SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{ScHandleGuard, to_wide_null};

    if let Some(root) = &config.config_root {
        ensure_service_data_dir_acl(root)?;
    }

    // 幂等启用 SoftwareSASGeneration（位 0），确保 Windows Server 锁屏下 SendSAS(FALSE) 可直接弹出密码框；
    // 若域组策略只读锁定则仅记录告警，不阻断系统服务安装本身。
    if let Err(err) = crate::platform::win_power_win32::ensure_software_sas_generation_enabled() {
        tracing::warn!(
            %err,
            "安装 Windows 服务时自动启用 SoftwareSASGeneration 策略失败，锁屏 Ctrl+Alt+Del 可能受组策略限制"
        );
    }

    let cmd_line = config.build_service_command_line()?;
    let service_name_w = to_wide_null(&config.service_name);
    let display_name_w = to_wide_null(&config.display_name);
    let cmd_line_w = to_wide_null(&cmd_line);

    // SAFETY: 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE` 打开本机 SCM（需要管理员权限），立即交由 RAII 守卫释放。
    let scm = unsafe {
        OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "scm",
        reason: format!("Failed to open the Windows Service Control Manager (run with administrator rights): {err}"),
    })?;
    let _scm_guard = ScHandleGuard(scm);

    let mut marked_delete_retries = 0usize;
    let service = loop {
        // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活；返回的句柄立即交由 `ScHandleGuard` 释放。
        match unsafe {
            CreateServiceW(
                scm,
                PCWSTR(service_name_w.as_ptr()),
                PCWSTR(display_name_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(cmd_line_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        } {
            Ok(handle) => break ScHandleGuard(handle),
            Err(err) => {
                let last = unsafe { GetLastError() };
                if (err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult()
                    || last == ERROR_SERVICE_MARKED_FOR_DELETE)
                    && marked_delete_retries < CREATE_SERVICE_DELETE_RETRY_LIMIT
                {
                    marked_delete_retries += 1;
                    std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
                    continue;
                }
                if err.code() == ERROR_SERVICE_EXISTS.to_hresult() || last == ERROR_SERVICE_EXISTS {
                    // 已存在同名服务：立即以 `ScHandleGuard` 包装句柄并幂等校准配置，防止配置更新失败时泄漏句柄。
                    let existing = ScHandleGuard(
                        unsafe {
                            OpenServiceW(scm, PCWSTR(service_name_w.as_ptr()), SERVICE_ALL_ACCESS)
                        }
                        .map_err(|open_err| InfraError::InvalidInput {
                            field: "service",
                            reason: format!(
                                "Failed to open the existing Windows service {}: {open_err}",
                                config.service_name
                            ),
                        })?,
                    );
                    // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活。
                    unsafe {
                        ChangeServiceConfigW(
                            existing.0,
                            SERVICE_WIN32_OWN_PROCESS,
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(cmd_line_w.as_ptr()),
                            PCWSTR::null(),
                            None,
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR(display_name_w.as_ptr()),
                        )
                    }
                    .map_err(|cfg_err| InfraError::InvalidInput {
                        field: "service",
                        reason: format!(
                            "Failed to update the startup config of Windows service {}: {cfg_err}",
                            config.service_name
                        ),
                    })?;
                    break existing;
                }
                return Err(InfraError::InvalidInput {
                    field: "service",
                    reason: format!(
                        "Failed to register Windows service {}: {err}",
                        config.service_name
                    ),
                });
            }
        }
    };

    // 配置 SCM 崩溃自愈恢复策略：1/2/后续异常退出分别延迟 5s 自动拉起，1 天无崩溃复位计数。
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
    ];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure_actions` 与 `actions` 栈上存活，长度与指针精确匹配。
    let _ = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast()),
        )
    };

    // 若服务恰处于 STOP_PENDING，有界等待至多 12s（48 × 250ms）待其退出停止过渡态后再启动；
    // 若等待结束后仍停留在 STOP_PENDING，则直接返回超时错误，避免盲目调 StartServiceW。
    let mut last_stop_poll_state = None;
    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_err() {
            last_stop_poll_state = None;
            break;
        }
        last_stop_poll_state = Some(status.dwCurrentState);
        if status.dwCurrentState == SERVICE_RUNNING {
            return Ok(());
        }
        if status.dwCurrentState != SERVICE_STOP_PENDING {
            break;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    if last_stop_poll_state == Some(SERVICE_STOP_PENDING) {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if status.dwCurrentState == SERVICE_STOP_PENDING {
                return Err(InfraError::InvalidInput {
                    field: "service_start",
                    reason: "The Windows service is stopping and did not finish within the timeout. Try again later".to_owned(),
                });
            }
        }
    }

    // SAFETY: 无额外启动参数；若服务返回 1056（ERROR_SERVICE_ALREADY_RUNNING），
    // 立即查询 SCM 真实状态区分「已在运行」「正在停止过渡」与「刚停止退出」竞态窗口。
    if let Err(err) = unsafe { StartServiceW(service.0, None) } {
        let last = unsafe { GetLastError() };
        if err.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
            || last == ERROR_SERVICE_ALREADY_RUNNING
        {
            let mut status = SERVICE_STATUS::default();
            if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
                if status.dwCurrentState == SERVICE_RUNNING {
                    return Ok(());
                }
                let should_retry_start = match status.dwCurrentState {
                    SERVICE_STOP_PENDING => {
                        if !wait_service_stopped_bounded(service.0) {
                            return Err(InfraError::InvalidInput {
                                field: "service_start",
                                reason: "The Windows service is stopping and did not finish within the timeout. Try again later"
                                    .to_owned(),
                            });
                        }
                        true
                    }
                    SERVICE_STOPPED => true,
                    _ => false,
                };
                if should_retry_start
                    && let Err(retry_err) = unsafe { StartServiceW(service.0, None) }
                {
                    let retry_last = unsafe { GetLastError() };
                    if retry_err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
                        && retry_last != ERROR_SERVICE_ALREADY_RUNNING
                    {
                        return Err(InfraError::InvalidInput {
                            field: "service_start",
                            reason: format!(
                                "Failed to start Windows service {}: {retry_err}",
                                config.service_name
                            ),
                        });
                    }
                }
            }
        } else {
            return Err(InfraError::InvalidInput {
                field: "service_start",
                reason: format!(
                    "Failed to start Windows service {}: {err}",
                    config.service_name
                ),
            });
        }
    }

    // 有界等待至多 8s 确认服务进入 `SERVICE_RUNNING`；若服务启动后立即退回 `SERVICE_STOPPED` 或超时未就绪则返回错误。
    let start_deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_start_pending = false;
    let mut last_state = SERVICE_STOPPED;
    while Instant::now() < start_deadline {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            last_state = status.dwCurrentState;
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if status.dwCurrentState == SERVICE_START_PENDING {
                saw_start_pending = true;
            } else if status.dwCurrentState == SERVICE_STOPPED && saw_start_pending {
                return Err(InfraError::InvalidInput {
                    field: "service_start",
                    reason: format!(
                        "Windows service {} stopped unexpectedly after starting (win32_exit={})",
                        config.service_name, status.dwWin32ExitCode
                    ),
                });
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(InfraError::InvalidInput {
        field: "service_start",
        reason: format!(
            "Timed out waiting for Windows service {} to reach the running state (last state code: {:?})",
            config.service_name, last_state
        ),
    })
}

/// 非 Windows 平台对 SCM 安装/更新返回明确未支持提示。
#[cfg(not(windows))]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    let _ = config.build_service_command_line()?;
    Err(InfraError::invalid_input(
        "platform",
        "This is not Windows, so SCM service installation is not supported",
    ))
}

/// 在卸载服务前轮询等待服务到达 `SERVICE_STOPPED`（上限 12 秒，48 × 250ms），
/// 确认停止返回 `true`，超时或无法查询返回 `false`，防止立刻删除触发挂起标记阻断重装。
#[cfg(windows)]
pub(super) fn wait_service_stopped_bounded(
    service: windows::Win32::System::Services::SC_HANDLE,
) -> bool {
    use std::time::Duration;
    use windows::Win32::System::Services::{QueryServiceStatus, SERVICE_STATUS, SERVICE_STOPPED};

    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
            && status.dwCurrentState == SERVICE_STOPPED
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
        && status.dwCurrentState == SERVICE_STOPPED
}
