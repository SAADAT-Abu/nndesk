//! 主控制台「后台系统服务」桥接实现、非 GUI 线程异步等待与生产环境延迟自重启辅助模块（`ui_bridge` 子模块）：
//! - 0ms 读内存缓存的 `HostServiceStatusSnapshot`（不阻塞 GPUI 渲染线程）；
//! - 点击「启用系统服务」或「停用服务」经受控 UAC 白名单动作（`DriverSetupAction::InstallHostService` /
//!   `UninstallHostService`）调用 `nndesk-host.exe` 完成 SCM 注册或卸载，并回读 SCM 真实状态据实反馈；
//! - 生产环境下切换完成后通过绝对路径 PowerShell + 环境变量传参延迟重启当前 `nnDesk.exe`
//!   （完美兼容含空格路径且零命令注入风险），随后优雅退出当前实例以走唯一干净初始化路径。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use nndesk_domain::DeviceId;
use nndesk_infrastructure::{
    CONFIG_ROOT_ENV_VAR, DriverSetupAction, HostServiceRuntimeState, NNDESK_SERVICE_NAME,
    launch_elevated_host_driver_setup, query_windows_service_status,
};
use nndesk_ui::{
    HardwareCodecMode, HardwareCodecStatusSnapshot, HostServiceStatusSnapshot,
    bridge::HardwareCodecSettingError,
};
use tracing::warn;

use super::DesktopUiBridge;
use crate::{
    runtime::WindowCommand, service_host_client::ServiceHostClient,
    session_bridge::is_real_gui_thread,
};

/// 硬件编解码协调操作（本机隔离探针最长 15s + 服务侧 20s IPC + 快照回读）的总等待预算。
const HARDWARE_CODEC_COORDINATION_TIMEOUT: Duration = Duration::from_secs(45);

/// 在非 GPUI 主渲染线程（后台执行器或无头测试线程）有界等待 Tokio 异步任务完成，全模块严禁使用 `block_on`。
pub(crate) fn await_off_gui<T, E, Fut>(
    runtime_handle: &tokio::runtime::Handle,
    timeout: Duration,
    fut: Fut,
) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + From<String> + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    if is_real_gui_thread() {
        return Err(E::from(
            "内部安全拦截：禁止在 GPUI 主渲染线程同步等待网络或磁盘 I/O".to_owned(),
        ));
    }
    let (tx, rx) = mpsc::sync_channel(1);
    runtime_handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(E::from("等待后台异步操作响应超时".to_owned())),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(E::from("后台异步运行时已关闭".to_owned()))
        }
    }
}

/// 在预算内退避重试服务控制管道连接；若触发 GUI 主线程安全拦截则立即透传错误，
/// 普通未就绪则短暂退避后重试，直至真正进入 `Ready` 或耗尽预算后返回最新在线状态。
fn wait_and_retry_service_ipc(
    svc: &Arc<ServiceHostClient>,
    runtime_handle: &tokio::runtime::Handle,
    budget: Duration,
) -> Result<bool, String> {
    if svc.is_online() {
        return Ok(true);
    }
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let svc_attempt = Arc::clone(svc);
        match await_off_gui(runtime_handle, remaining, async move {
            svc_attempt.retry_connect_await().await.map(|_| ())
        }) {
            Ok(()) => return Ok(svc.is_online()),
            Err(err) if err.starts_with("内部安全拦截：") => return Err(err),
            Err(_) => {
                if svc.is_online() {
                    return Ok(true);
                }
                let sleep_for = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250));
                if sleep_for.is_zero() {
                    break;
                }
                std::thread::sleep(sleep_for);
            }
        }
    }
    Ok(svc.is_online())
}

/// 纯函数：将基础设施层 `HostServiceRuntimeState` 与当前桌面委派/IPC 状态映射为 UI 只读快照。
pub fn map_host_service_state_to_snapshot_with_ipc(
    state: HostServiceRuntimeState,
    delegated_active: bool,
    ipc_online: bool,
) -> HostServiceStatusSnapshot {
    match state {
        HostServiceRuntimeState::Unsupported => HostServiceStatusSnapshot {
            supported: false,
            installed: false,
            running: false,
            delegated_active: false,
            ipc_online: false,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::NotInstalled => HostServiceStatusSnapshot {
            supported: true,
            installed: false,
            running: false,
            delegated_active,
            ipc_online: false,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::Stopped | HostServiceRuntimeState::StopPending => {
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: false,
                delegated_active,
                ipc_online: false,
                starting: false,
                stopping: matches!(state, HostServiceRuntimeState::StopPending),
                ipc_connection_failed: false,
                desired_config_revision: 0,
                synced_config_revision: 0,
            }
        }
        HostServiceRuntimeState::Running => HostServiceStatusSnapshot {
            supported: true,
            installed: true,
            running: true,
            delegated_active,
            ipc_online,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::StartPending => HostServiceStatusSnapshot {
            supported: true,
            installed: true,
            running: true,
            delegated_active,
            ipc_online: false,
            starting: true,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
    }
}

/// 兼容既有二参调用：默认以委派态推导 IPC 在线态，供旧测试与简单展示场景使用。
pub fn map_host_service_state_to_snapshot(
    state: HostServiceRuntimeState,
    delegated_active: bool,
) -> HostServiceStatusSnapshot {
    map_host_service_state_to_snapshot_with_ipc(state, delegated_active, delegated_active)
}

/// 查询 SCM 后台系统服务状态并投影为 UI 快照；SCM 查询失败时显式报错，绝不误报为「未安装」。
pub fn probe_host_service_snapshot_with_ipc(
    delegated_active: bool,
    ipc_online: bool,
) -> Result<HostServiceStatusSnapshot, String> {
    if !cfg!(windows) {
        return Ok(HostServiceStatusSnapshot::default());
    }
    let state = query_windows_service_status(NNDESK_SERVICE_NAME)
        .map_err(|err| format!("查询 Windows 后台系统服务状态失败：{err}"))?;
    Ok(map_host_service_state_to_snapshot_with_ipc(
        state,
        delegated_active,
        ipc_online,
    ))
}

/// 兼容既有单参入口：SCM 查询异常时返回「已安装但未运行」保护态而非误报未安装。
pub fn probe_host_service_snapshot(delegated_active: bool) -> HostServiceStatusSnapshot {
    match probe_host_service_snapshot_with_ipc(delegated_active, delegated_active) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            warn!("{err}");
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: false,
                delegated_active,
                ipc_online: false,
                starting: false,
                stopping: false,
                ipc_connection_failed: false,
                desired_config_revision: 0,
                synced_config_revision: 0,
            }
        }
    }
}

impl DesktopUiBridge {
    /// 轮换本机临时验证码：服务委派模式下经命名管道通知系统服务轮换（GUI 主线程零阻塞投递），内嵌模式下本地同步轮换。
    pub(super) fn refresh_temporary_pin_impl(&self) -> Result<String, String> {
        if let Some(ref svc) = self.runtime.service_host {
            if is_real_gui_thread() {
                let svc_bg = Arc::clone(svc);
                self.runtime.runtime_handle.spawn(async move {
                    let _ = svc_bg.rotate_pin().await;
                });
                return Ok(svc.temporary_pin());
            }
            let svc_bg = Arc::clone(svc);
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(4),
                async move { svc_bg.rotate_pin().await },
            );
        }
        self.runtime.rotate_pin().map_err(|err| err.to_string())
    }

    /// 向主窗口事件循环投递打开指定设备端口映射抽屉指令。
    pub(super) fn open_port_forward_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenConsolePortForwardDrawer {
                device_id: Some(device_id),
            })
            .map_err(|err| format!("发送打开端口映射抽屉指令失败：{err}"))
    }

    /// 向主窗口事件循环投递打开指定设备独立文件传输窗口指令。
    pub(super) fn open_file_transfer_window_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenFileTransferWindow { device_id })
            .map_err(|err| format!("发送打开文件传输窗口指令失败：{err}"))
    }

    /// 受控 UAC 提权安装并启动 Windows 后台系统服务，回读 SCM 确认运行后自动重启桌面端切入服务委派模式；
    /// 若服务已在运行而当前实例尚未切入委派态（如用户从外部启动了服务），免提权直接重启生效；
    /// 若已委派但控制通道暂未就绪，在 5s 预算内退避重连，仍未就绪则返回可操作提示而非粗暴自重启桌面端。
    pub(super) fn enable_host_service_impl(&self) -> Result<String, String> {
        let delegated = self.runtime.is_service_delegated();
        let initial_ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let initial_ipc_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        let mut current = probe_host_service_snapshot_with_ipc(delegated, initial_ipc_online)?;
        let current_scm_running = current.running && !current.starting && !current.stopping;
        current.ipc_online = current.ipc_online && current_scm_running;
        current.ipc_connection_failed =
            !current.ipc_online && current_scm_running && initial_ipc_failed;

        if current.stopping {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok("后台系统服务正在停用，请稍候…".to_owned());
        }
        if current.starting {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok("后台系统服务正在启动，请稍候…".to_owned());
        }
        if current.running && !delegated && !is_isolated_runtime() {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已就绪，正在重启应用切换至服务托管模式…".to_owned());
            }
            return Err(
                "后台系统服务已在运行，但自动重启未成功；请手动重启 nnDesk 以切换至服务托管模式"
                    .to_owned(),
            );
        }
        if current.running && delegated {
            if !current.ipc_online {
                if let Some(svc) = self.runtime.service_host.as_ref() {
                    wait_and_retry_service_ipc(
                        svc,
                        &self.runtime.runtime_handle,
                        Duration::from_secs(5),
                    )?;
                }
                let retry_ipc_online = self
                    .runtime
                    .service_host
                    .as_ref()
                    .is_some_and(|svc| svc.is_online());
                let retry_ipc_failed = self
                    .runtime
                    .service_host
                    .as_ref()
                    .is_some_and(|svc| svc.connection_failed());
                current.ipc_online = retry_ipc_online;
                current.ipc_connection_failed = !retry_ipc_online && retry_ipc_failed;
                *self
                    .runtime
                    .cached_host_service_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = current.clone();
                if retry_ipc_online {
                    return Ok("后台系统服务已启用并运行".to_owned());
                }
                return Err(
                    "后台系统服务正在运行，但控制管道连接尚未就绪，请点击「重试连接」或稍后再试"
                        .to_owned(),
                );
            }
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok("后台系统服务已启用并运行".to_owned());
        }
        launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService)
            .map_err(|err| format!("启用后台系统服务失败：{err}"))?;
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let mut fresh = probe_host_service_snapshot_with_ipc(delegated, ipc_online)
            .map_err(|err| format!("启用后查询后台系统服务状态失败：{err}"))?;
        if delegated
            && fresh.running
            && !fresh.starting
            && !fresh.stopping
            && let Some(svc) = self.runtime.service_host.as_ref()
        {
            wait_and_retry_service_ipc(svc, &self.runtime.runtime_handle, Duration::from_secs(5))?;
        }
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let ipc_connection_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        let scm_confirmed_running = fresh.running && !fresh.starting && !fresh.stopping;
        fresh.ipc_online = ipc_online && scm_confirmed_running;
        fresh.ipc_connection_failed =
            !fresh.ipc_online && scm_confirmed_running && ipc_connection_failed;
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if !fresh.running {
            return Err(
                "后台系统服务未能进入运行态，请检查系统事件日志或以管理员身份重试".to_owned(),
            );
        }
        if fresh.starting {
            return Ok("后台系统服务正在启动，请稍候…".to_owned());
        }
        if !delegated && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已启用，正在重启应用切换至服务托管模式…".to_owned());
            }
            return Err(
                "后台系统服务已启用，但自动重启未成功；请手动重启 nnDesk 以切换至服务托管模式"
                    .to_owned(),
            );
        }
        Ok("后台系统服务已启用并运行".to_owned())
    }

    /// 协调持久化用户硬件编解码偏好并同步本机与后台系统服务，串行等待服务侧完成重测与快照更新。
    pub(super) fn set_hardware_codec_enabled_impl(
        &self,
        enabled: bool,
    ) -> Result<HardwareCodecStatusSnapshot, HardwareCodecSettingError> {
        let current = self.runtime.hardware_codec_status();
        if enabled && current.mode == HardwareCodecMode::PlatformUnsupported {
            return Ok(current);
        }
        self.runtime
            .persist_hardware_codec_preference(enabled)
            .map_err(|err| {
                HardwareCodecSettingError::local(format!("保存硬件编解码加速偏好失败：{err}"))
            })?;
        let _local = self.runtime.apply_local_hardware_codec_toggle(enabled);
        let service_result = if let Some(svc) = self.runtime.service_host.clone() {
            // 在 spawn 前记录意图，成功、失败和超时都指向同一个原操作 revision。
            let revision = svc.record_hardware_codec_preference(enabled);
            await_off_gui(
                &self.runtime.runtime_handle,
                HARDWARE_CODEC_COORDINATION_TIMEOUT,
                async move {
                    let snap = svc.converge_hardware_codec_preference_await().await?;
                    if enabled
                        && snap.hardware_codec.as_ref().is_some_and(|dto| {
                            dto.user_enabled
                                && dto.mode
                                    == nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware
                                && !dto.hw_encoder
                        })
                        && let Err(err) = svc.await_hardware_codec_probe_await().await
                    {
                        tracing::warn!(
                            "等待后台系统服务在途硬件编解码探测收敛未完成（保持已收敛偏好）：{err}"
                        );
                    }
                    Ok::<(), String>(())
                },
            )
            .map_err(|err| (revision, err))
        } else {
            Ok(())
        };
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        match service_result {
            Ok(()) => Ok(self.runtime.hardware_codec_status()),
            Err((revision, err)) => Err(HardwareCodecSettingError::service(
                revision,
                format!("已保存本机设置，但同步后台系统服务硬件编解码开关失败：{err}"),
            )),
        }
    }

    /// 顺序执行本机强制隔离重测与后台系统服务强制重测，避免并发 GPU 探测互相干扰。
    pub(super) fn reprobe_hardware_codecs_impl(
        &self,
    ) -> Result<HardwareCodecStatusSnapshot, String> {
        let current = self.runtime.hardware_codec_status();
        if current.mode == HardwareCodecMode::PlatformUnsupported {
            return Ok(current);
        }
        let local_status = self.runtime.reprobe_hardware_codecs(true);
        let service_result = if let Some(svc) = self.runtime.service_host.clone() {
            await_off_gui(
                &self.runtime.runtime_handle,
                HARDWARE_CODEC_COORDINATION_TIMEOUT,
                async move { svc.reprobe_hardware_codecs_await().await.map(|_| ()) },
            )
        } else {
            Ok(())
        };
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        match service_result {
            Ok(()) => Ok(self.runtime.hardware_codec_status()),
            Err(err) => {
                let _ = local_status;
                Err(format!(
                    "本机重新检测已完成，但后台系统服务重新检测硬件编解码失败：{err}"
                ))
            }
        }
    }

    /// 设置页「重试连接」：立即触发一次委派 IPC 权威重连与快照刷新并回写 SCM 状态缓存。
    pub(super) fn retry_host_service_connection_impl(
        &self,
    ) -> Result<HostServiceStatusSnapshot, String> {
        let Some(svc) = self.runtime.service_host.clone() else {
            return Ok(self.host_service_status_impl());
        };
        let result = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(30),
            async move { svc.retry_connect_await().await.map(|_| ()) },
        );
        let delegated = self.runtime.is_service_delegated();
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let ipc_connection_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        match probe_host_service_snapshot_with_ipc(delegated, ipc_online) {
            Ok(mut fresh) => {
                let scm_confirmed_running = fresh.running && !fresh.starting && !fresh.stopping;
                fresh.ipc_online = fresh.ipc_online && scm_confirmed_running;
                fresh.ipc_connection_failed =
                    !fresh.ipc_online && scm_confirmed_running && ipc_connection_failed;
                *self
                    .runtime
                    .cached_host_service_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = fresh.clone();
            }
            Err(err) => {
                warn!("重试连接后回读 SCM 服务状态失败，保留已有状态：{err}");
            }
        }
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        result?;
        Ok(self.host_service_status_impl())
    }

    /// 受控 UAC 提权停用并卸载 Windows 后台系统服务（未安装时跳过 UAC），回读 SCM 确认已停止后自动重启桌面端切回普通单进程模式。
    pub(super) fn disable_host_service_impl(&self) -> Result<String, String> {
        let delegated = self.runtime.is_service_delegated();
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let current = probe_host_service_snapshot_with_ipc(delegated, ipc_online)?;
        if current.installed {
            launch_elevated_host_driver_setup(DriverSetupAction::UninstallHostService)
                .map_err(|err| format!("停用后台系统服务失败：{err}"))?;
        }
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let fresh = probe_host_service_snapshot_with_ipc(delegated, ipc_online)
            .map_err(|err| format!("停用后查询后台系统服务状态失败：{err}"))?;
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if fresh.running || fresh.stopping {
            return Err("后台系统服务仍在停止中或未能停止，请稍后重试".to_owned());
        }
        if let Some(ref svc) = self.runtime.service_host {
            svc.transition_connected_online(false);
            let _ = self
                .runtime
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        if self.runtime.is_service_delegated() && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok("后台系统服务已停用，正在重启应用切换回普通模式…".to_owned());
            }
            return Err(
                "后台系统服务已停用，但自动重启未成功；请手动重启 nnDesk 以切回普通模式".to_owned(),
            );
        }
        Ok("后台系统服务已停用".to_owned())
    }
}

/// 判断当前进程是否通过 `NNDESK_CONFIG_ROOT` 运行在显式隔离目录模式（如双开测试或验收沙盒），
/// 隔离模式下禁止自动切入机器级 SCM 系统服务或拉起自重启。
pub(crate) fn is_isolated_runtime() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR).is_some_and(|v| !v.is_empty())
}

/// 在 Windows 生产环境通过绝对路径 PowerShell 与环境变量传递目标可执行路径，延迟拉起新实例并请求当前实例优雅退出：
/// 彻底规避 `cmd.exe /C` 对含空格路径（如 `C:\Program Files\nnDesk\nnDesk.exe`）的引号转义失效及元字符注入风险。
pub(crate) fn schedule_self_relaunch_and_quit(
    window_cmd_tx: &crossbeam_channel::Sender<WindowCommand>,
) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use tracing::{info, warn};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        let Ok(exe_path) = std::env::current_exe() else {
            return false;
        };
        let system_root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ps_exe = system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");

        let current_pid = std::process::id().to_string();
        // 显式等待旧 PID 退出后再以可执行文件所在目录为工作目录拉起新实例，彻底消除 1.2s 盲睡导致的单实例竞态双杀。
        match Command::new(&ps_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "Wait-Process -Id ([int]$env:NNDESK_OLD_PID) -Timeout 12 -ErrorAction SilentlyContinue; $wd = Split-Path -Parent $env:NNDESK_RELAUNCH_EXE; Start-Process -FilePath $env:NNDESK_RELAUNCH_EXE -WorkingDirectory $wd",
            ])
            .env("NNDESK_OLD_PID", &current_pid)
            .env("NNDESK_RELAUNCH_EXE", &exe_path)
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => {
                if window_cmd_tx.send(WindowCommand::QuitApplication).is_ok() {
                    info!(exe = %exe_path.display(), "已安排桌面端延迟自重启以完成服务托管模式切换");
                    true
                } else {
                    warn!("桌面端窗口命令通道已关闭，无法触发自动退出重启，请手动重启 nnDesk");
                    false
                }
            }
            Err(err) => {
                warn!("安排桌面端自动重启失败，请手动重启 nnDesk：{err}");
                false
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window_cmd_tx;
        false
    }
}
