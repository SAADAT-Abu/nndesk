//! Linux 宿主机电源控制、PulseAudio/PipeWire 静音控制与**解耦双层防休眠**适配。
//!
//! 治本设计要点：
//! - **解耦双层防休眠**：System bus `org.freedesktop.login1.Manager.Inhibit("idle:sleep")` 与
//!   Session bus `org.freedesktop.ScreenSaver` / `org.gnome.SessionManager` /
//!   `org.freedesktop.PowerManagement.Inhibit` 彼此独立运行、互不拖累——单层失败绝不阻断另一层生效，
//!   释放时也独立清理、互不遮蔽；
//! - **长连接保持 Session Cookie**：D-Bus Session bus 的 `ScreenSaver`/`gnome.SessionManager` 抑制
//!   cookie 绑定于调用方的 D-Bus 唯一连接名，因此通过独立后台线程持活 `zbus::Connection::session()`，
//!   避免连接过早断开导致防息屏立即失效，并在 `set_inhibited(false)` 或 `Drop` 时调用 `UnInhibit` 后优雅断开；
//! - **真实能力上报**：`capabilities()` 诚实上报 `supports_privacy_screen = false`、
//!   `supports_lock_input = false`、`supports_ctrl_alt_del = false` 等，杜绝假开关。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction, SleepInhibitPort,
    },
};

use crate::{
    error::InfraError,
    platform::{
        linux_service::LinuxPermissionChecker,
        win_apps::{MAX_DISCOVERED_APPS, infer_app_icon_key, validate_launch_path},
    },
};

mod audio;

pub use audio::{
    AlsaMuteBaseline, LinuxAudioBackend, LinuxAudioBaseline, parse_amixer_mute_baseline,
    parse_pactl_muted_output, parse_wpctl_inspect_id, parse_wpctl_muted_output,
};

/// 构造 Linux 宿主机真实平台能力声明（诚实上报当前支持项与缺失权限）。
pub fn linux_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// 清理传入 D-Bus `Inhibit` 的可读原因字符串，空字符串时提供清晰默认值。
pub fn sanitize_linux_inhibit_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "NNDesk remote desktop session active".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Session bus 桌面防息屏提供者枚举（按优先级探测回退）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SessionInhibitProvider {
    /// `org.freedesktop.ScreenSaver`（KDE / XFCE / 标准桌面环境）。
    FreeDesktopScreenSaver,
    /// `org.gnome.SessionManager`（GNOME / Ubuntu Desktop）。
    GnomeSessionManager,
    /// `org.freedesktop.PowerManagement.Inhibit`（MATE / 传统电源管理服务）。
    FreeDesktopPowerManagement,
}

/// 解耦双层防休眠当前激活状态快照，供监控与自动化测试独立核验两层互不拖累。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DualLayerInhibitStatus {
    pub system_bus_active: bool,
    pub session_bus_active: bool,
    pub session_provider: Option<SessionInhibitProvider>,
}

impl DualLayerInhibitStatus {
    /// 只要 System bus 或 Session bus 任一层生效，即判定当前处于防休眠保护状态。
    pub fn is_any_active(&self) -> bool {
        self.system_bus_active || self.session_bus_active
    }
}

/// Linux 解耦双层防休眠底层后端抽象：生产使用真实 `zbus` D-Bus 实现，测试注入确定性双层模拟桩。
pub trait LinuxSleepInhibitBackend: Send + Sync {
    /// 在 System bus 上通过 `org.freedesktop.login1.Manager.Inhibit("idle:sleep")` 申请锁文件描述符。
    fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError>;

    /// 关闭已持有的 System bus `login1` 抑制锁文件描述符。
    fn release_system_inhibit(&self) -> Result<(), InfraError>;

    /// 在 Session bus 上按优先级申请 `ScreenSaver` / `gnome.SessionManager` / `PowerManagement` 抑制 cookie。
    fn acquire_session_inhibit(&self, reason: &str) -> Result<SessionInhibitProvider, InfraError>;

    /// 释放已持有的 Session bus 抑制 cookie 并优雅关闭会话总线连接。
    fn release_session_inhibit(&self) -> Result<(), InfraError>;
}

/// Linux 解耦双层防休眠适配器（`SleepInhibitPort` 实现）：
/// System bus 与 Session bus 各自独立申请与释放，任何一层不可用均不拖累另一层。
pub struct LinuxSleepInhibitor {
    backend: Arc<dyn LinuxSleepInhibitBackend>,
    status: Mutex<DualLayerInhibitStatus>,
}

impl Default for LinuxSleepInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxSleepInhibitor {
    /// 构造默认 Linux 双层防休眠适配器（Linux 使用真实 `zbus` 后端，非 Linux 返回不支持错误）。
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let backend: Arc<dyn LinuxSleepInhibitBackend> =
            Arc::new(linux_dbus::ZbusDualLayerInhibitBackend::new());
        #[cfg(not(target_os = "linux"))]
        let backend: Arc<dyn LinuxSleepInhibitBackend> = Arc::new(UnsupportedLinuxSleepBackend);
        Self::with_backend(backend)
    }

    /// 注入自定义双层后端（供跨平台离线单元测试验证解耦降级与 Drop 清理行为）。
    pub fn with_backend(backend: Arc<dyn LinuxSleepInhibitBackend>) -> Self {
        Self {
            backend,
            status: Mutex::new(DualLayerInhibitStatus::default()),
        }
    }

    /// 返回当前 System bus 与 Session bus 两层防休眠的独立激活快照。
    pub fn layer_status(&self) -> DualLayerInhibitStatus {
        self.status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl SleepInhibitPort for LinuxSleepInhibitor {
    /// 独立启用或释放 System bus 与 Session bus 两层防休眠；启用时任一层成功即成功，双层均失败才报错。
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError> {
        let mut status = self.status.lock().map_err(|_| {
            AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "Linux 防休眠状态锁已中毒".to_owned(),
            })
        })?;

        if inhibited {
            let safe_reason = sanitize_linux_inhibit_reason(reason);
            let mut failures = Vec::new();

            if !status.system_bus_active {
                match self.backend.acquire_system_inhibit(&safe_reason) {
                    Ok(()) => status.system_bus_active = true,
                    Err(err) => failures.push(format!("System bus(login1) 失败：{err}")),
                }
            }

            if !status.session_bus_active {
                match self.backend.acquire_session_inhibit(&safe_reason) {
                    Ok(provider) => {
                        status.session_bus_active = true;
                        status.session_provider = Some(provider);
                    }
                    Err(err) => failures.push(format!("Session bus 失败：{err}")),
                }
            }

            if status.is_any_active() {
                if !failures.is_empty() {
                    tracing::warn!(
                        system_bus_active = status.system_bus_active,
                        session_bus_active = status.session_bus_active,
                        detail = %failures.join("；"),
                        "Linux 双层防休眠已部分生效，单层不可用未影响另一层运行"
                    );
                }
                return Ok(());
            }

            return Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!(
                    "Linux System/Session 双层防休眠均不可用：{}",
                    failures.join("；")
                ),
            }));
        }

        // 释放阶段：两层严格独立释放，单层失败绝不阻断另一层释放。
        let mut failures = Vec::new();
        if status.system_bus_active {
            match self.backend.release_system_inhibit() {
                Ok(()) => status.system_bus_active = false,
                Err(err) => failures.push(format!("释放 System bus(login1) 失败：{err}")),
            }
        }
        if status.session_bus_active {
            match self.backend.release_session_inhibit() {
                Ok(()) => {
                    status.session_bus_active = false;
                    status.session_provider = None;
                }
                Err(err) => failures.push(format!("释放 Session bus 失败：{err}")),
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: failures.join("；"),
            }))
        }
    }

    /// 返回当前是否至少有一层防休眠处于激活状态。
    fn is_inhibited(&self) -> bool {
        self.status
            .lock()
            .map(|guard| guard.is_any_active())
            .unwrap_or(false)
    }
}

impl Drop for LinuxSleepInhibitor {
    /// 销毁时自动释放全部活跃的 System/Session 防休眠锁，避免文件描述符或 D-Bus cookie 泄漏。
    fn drop(&mut self) {
        let _ = self.set_inhibited(false, "drop");
    }
}

/// 非 Linux 平台默认防休眠占位后端，显式返回不支持错误。
#[cfg(not(target_os = "linux"))]
struct UnsupportedLinuxSleepBackend;

#[cfg(not(target_os = "linux"))]
impl LinuxSleepInhibitBackend for UnsupportedLinuxSleepBackend {
    fn acquire_system_inhibit(&self, _reason: &str) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason: "当前非 Linux 平台，不支持 login1 System bus 防休眠".to_owned(),
        })
    }

    fn release_system_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn acquire_session_inhibit(&self, _reason: &str) -> Result<SessionInhibitProvider, InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason: "当前非 Linux 平台，不支持 D-Bus Session bus 防息屏".to_owned(),
        })
    }

    fn release_session_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }
}

/// Linux 宿主机电源与外放静音控制适配器（`login1` D-Bus + PipeWire/PulseAudio）。
#[derive(Default)]
pub struct LinuxPowerControl {
    permission_checker: LinuxPermissionChecker,
    audio_controller: audio::AudioMuteController,
}

impl LinuxPowerControl {
    /// 构造默认 Linux 电源与音频控制适配器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl HostPowerControlPort for LinuxPowerControl {
    /// 诚实上报 Linux 宿主机支持能力与实时缺失的 Portal/会话权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let perms = self.permission_checker.check_permissions();
        linux_host_capabilities(perms.missing_permissions)
    }

    /// 通过 `org.freedesktop.login1` 执行锁屏、注销、重启与关机；`SendCtrlAltDel` 诚实返回不支持。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "Linux 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "linux")]
        {
            match action {
                RemotePowerAction::LockScreen => linux_dbus::lock_session(),
                RemotePowerAction::SignOut => linux_dbus::terminate_session(),
                RemotePowerAction::Restart => linux_dbus::reboot_system(),
                RemotePowerAction::Shutdown => linux_dbus::power_off_system(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "linux_power_action",
                reason: format!("当前非 Linux 平台，无法执行 Linux 电源动作 {action:?}"),
            }))
        }
    }

    /// Linux 桌面环境无统一安全的被控隐私黑屏接口，诚实拒绝。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "Linux 暂不支持被控端隐私黑屏保护".to_owned(),
        }))
    }

    /// Linux 无跨 X11/Wayland 通用的系统级物理输入锁定接口，诚实拒绝。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "Linux 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 PipeWire/PulseAudio/ALSA 切换默认输出静音。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.audio_controller.set_muted(muted)
    }

    /// 断开会话时按保存的后端与 sink 标识恢复精确原静音态。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.restore()
    }

    /// 显式放弃已保存的 Linux 音频基线，防止 Drop 反向恢复用户刻意保留的静音。
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.discard()
    }

    /// 枚举 `/usr/share/applications` 与 `~/.local/share/applications` 中的 `.desktop` 常用桌面应用。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        let mut roots = vec![PathBuf::from("/usr/share/applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join(".local").join("share").join("applications"));
        }
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        for root in roots {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_desktop = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"));
                if !is_desktop {
                    continue;
                }
                let Ok(content) = fs::read_to_string(&path) else {
                    continue;
                };
                if let Some((name, exec_path)) = parse_linux_desktop_entry(&content)
                    && seen.insert(name.to_ascii_lowercase())
                {
                    let icon_key = infer_app_icon_key(&name, &exec_path);
                    apps.push(InstalledAppDescriptor {
                        name,
                        executable_path: exec_path,
                        icon_key,
                    });
                }
            }
        }
        apps.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        apps.truncate(MAX_DISCOVERED_APPS);
        Ok(apps)
    }

    /// 在 Linux 桌面会话中非阻塞拉起指定可执行文件。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new(trimmed)
                .args(args)
                .spawn()
                .map(|_| ())
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "launch_remote_app",
                        reason: format!("Linux 启动应用 {name}（{trimmed}）失败：{err}"),
                    })
                })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 Linux 平台，无法执行 Linux 桌面应用启动".to_owned(),
            }))
        }
    }
}

/// 从 XDG `.desktop` 文件的 `[Desktop Entry]` 段提取可读名称与首个可执行命令路径，自动跳过隐藏项。
fn parse_linux_desktop_entry(content: &str) -> Option<(String, String)> {
    let mut in_main_section = false;
    let mut name: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main_section = line == "[Desktop Entry]";
            continue;
        }
        if !in_main_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("NoDisplay=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if let Some(val) = line.strip_prefix("Hidden=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if name.is_none()
            && let Some(val) = line.strip_prefix("Name=")
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                name = Some(trimmed.to_owned());
            }
        }
        if exec_raw.is_none()
            && let Some(val) = line.strip_prefix("Exec=")
        {
            let cleaned = val
                .split_whitespace()
                .find(|token| !token.starts_with('%'))
                .map(|token| token.trim_matches('"'));
            if let Some(cmd) = cleaned
                && !cmd.is_empty()
            {
                exec_raw = Some(cmd.to_owned());
            }
        }
    }
    Some((name?, exec_raw?))
}

#[cfg(target_os = "linux")]
mod linux_dbus {
    use std::{
        future::Future,
        os::fd::OwnedFd,
        process::Command,
        sync::{Mutex, mpsc},
        thread::{self, JoinHandle},
    };

    use zbus::{Connection, zvariant::OwnedObjectPath};

    use super::{LinuxSleepInhibitBackend, SessionInhibitProvider};
    use crate::error::InfraError;

    /// Session bus 长驻抑制线程句柄：保持 `zbus::Connection::session()` 存活，释放时发送 `UnInhibit`。
    struct SessionInhibitWorker {
        stop_tx: Option<mpsc::Sender<()>>,
        join: Option<JoinHandle<Result<(), InfraError>>>,
    }

    impl SessionInhibitWorker {
        /// 通知后台 Session bus 抑制线程调用 `UnInhibit` 并优雅退出。
        fn stop(&mut self) -> Result<(), InfraError> {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(join) = self.join.take() {
                return join.join().map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "Session bus 防息屏工作线程异常 panic".to_owned(),
                })?;
            }
            Ok(())
        }
    }

    /// 基于真实 `zbus` 的解耦双层 Linux 防休眠后端。
    pub(super) struct ZbusDualLayerInhibitBackend {
        system_fd: Mutex<Option<OwnedFd>>,
        session_worker: Mutex<Option<SessionInhibitWorker>>,
    }

    impl ZbusDualLayerInhibitBackend {
        pub(super) fn new() -> Self {
            Self {
                system_fd: Mutex::new(None),
                session_worker: Mutex::new(None),
            }
        }
    }

    impl LinuxSleepInhibitBackend for ZbusDualLayerInhibitBackend {
        /// 通过 System bus `org.freedesktop.login1.Manager.Inhibit("idle:sleep", ...)` 获取并持有抑制 FD。
        fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError> {
            let reason_owned = reason.to_owned();
            let fd = run_dbus_blocking("linux_sleep_inhibit", async move {
                let conn = Connection::system()
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("连接 D-Bus System bus 失败：{err}"),
                    })?;
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "Inhibit",
                        &("idle:sleep", "NNDesk", reason_owned.as_str(), "block"),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("调用 login1.Manager.Inhibit 失败：{err}"),
                    })?;
                let zfd: zbus::zvariant::OwnedFd =
                    reply
                        .body()
                        .deserialize()
                        .map_err(|err| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: format!("解析 login1.Manager.Inhibit 返回 FD 失败：{err}"),
                        })?;
                Ok(OwnedFd::from(zfd))
            })?;

            let mut guard = self
                .system_fd
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "System bus FD 锁已中毒".to_owned(),
                })?;
            *guard = Some(fd);
            Ok(())
        }

        /// 释放持有的 `login1` 抑制 FD（Drop `OwnedFd` 即刻向内核关闭描述符并解除抑制）。
        fn release_system_inhibit(&self) -> Result<(), InfraError> {
            let mut guard = self
                .system_fd
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "System bus FD 锁已中毒".to_owned(),
                })?;
            let _ = guard.take();
            Ok(())
        }

        /// 启动独立轻量后台线程维持 `zbus::Connection::session()` 存活，并按优先级申请桌面防息屏 cookie。
        fn acquire_session_inhibit(
            &self,
            reason: &str,
        ) -> Result<SessionInhibitProvider, InfraError> {
            let reason_owned = reason.to_owned();
            let (ready_tx, ready_rx) =
                mpsc::channel::<Result<SessionInhibitProvider, InfraError>>();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();

            let join = thread::Builder::new()
                .name("nndesk-dbus-session-inhibit".to_owned())
                .spawn(move || -> Result<(), InfraError> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: format!("创建 D-Bus Session bus 运行时失败：{err}"),
                        })?;

                    let acquired = rt.block_on(acquire_session_cookie(&reason_owned));
                    let (conn, provider, cookie) = match acquired {
                        Ok(tuple) => {
                            let _ = ready_tx.send(Ok(tuple.1));
                            tuple
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return Ok(());
                        }
                    };

                    // 阻塞等待释放信号；期间 `conn` 保持打开状态，防止 D-Bus 自动吊销抑制 cookie。
                    let _ = stop_rx.recv();
                    rt.block_on(release_session_cookie(&conn, provider, cookie))
                })
                .map_err(|err| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: format!("启动 Session bus 防息屏线程失败：{err}"),
                })?;

            let provider = ready_rx.recv().map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "Session bus 防息屏线程在初始化前异常退出".to_owned(),
            })??;

            let mut guard = self
                .session_worker
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "Session bus 工作线程锁已中毒".to_owned(),
                })?;
            *guard = Some(SessionInhibitWorker {
                stop_tx: Some(stop_tx),
                join: Some(join),
            });
            Ok(provider)
        }

        /// 通知后台线程执行 `UnInhibit` 并回收线程。
        fn release_session_inhibit(&self) -> Result<(), InfraError> {
            let mut worker = {
                let mut guard =
                    self.session_worker
                        .lock()
                        .map_err(|_| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: "Session bus 工作线程锁已中毒".to_owned(),
                        })?;
                guard.take()
            };
            if let Some(ref mut active) = worker {
                active.stop()?;
            }
            Ok(())
        }
    }

    /// 依次尝试 `ScreenSaver`、`gnome.SessionManager`、`PowerManagement.Inhibit` 获取桌面抑制 cookie。
    async fn acquire_session_cookie(
        reason: &str,
    ) -> Result<(Connection, SessionInhibitProvider, u32), InfraError> {
        let conn = Connection::session()
            .await
            .map_err(|err| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!("连接 D-Bus Session bus 失败：{err}"),
            })?;

        let mut errors = Vec::new();

        // 1. org.freedesktop.ScreenSaver
        match conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &("NNDesk", reason),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((conn, SessionInhibitProvider::FreeDesktopScreenSaver, cookie));
                }
            }
            Err(err) => errors.push(format!("ScreenSaver: {err}")),
        }

        // 2. org.gnome.SessionManager（flags = 4 suspend | 8 idle = 12）
        match conn
            .call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("com.kongweiguang.nndesk", 0u32, reason, 12u32),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((conn, SessionInhibitProvider::GnomeSessionManager, cookie));
                }
            }
            Err(err) => errors.push(format!("gnome.SessionManager: {err}")),
        }

        // 3. org.freedesktop.PowerManagement.Inhibit
        match conn
            .call_method(
                Some("org.freedesktop.PowerManagement.Inhibit"),
                "/org/freedesktop/PowerManagement/Inhibit",
                Some("org.freedesktop.PowerManagement.Inhibit"),
                "Inhibit",
                &("NNDesk", reason),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((
                        conn,
                        SessionInhibitProvider::FreeDesktopPowerManagement,
                        cookie,
                    ));
                }
            }
            Err(err) => errors.push(format!("PowerManagement: {err}")),
        }

        Err(InfraError::SystemControl {
            action: "linux_sleep_inhibit",
            reason: format!(
                "所有 Session bus 防息屏接口均不可用（{}）",
                errors.join("; ")
            ),
        })
    }

    /// 向对应的 Session bus 提供者调用配对的 `UnInhibit`/`Uninhibit` 释放抑制 cookie。
    async fn release_session_cookie(
        conn: &Connection,
        provider: SessionInhibitProvider,
        cookie: u32,
    ) -> Result<(), InfraError> {
        let (dest, path, iface, method) = match provider {
            SessionInhibitProvider::FreeDesktopScreenSaver => (
                "org.freedesktop.ScreenSaver",
                "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "UnInhibit",
            ),
            SessionInhibitProvider::GnomeSessionManager => (
                "org.gnome.SessionManager",
                "/org/gnome/SessionManager",
                "org.gnome.SessionManager",
                "Uninhibit",
            ),
            SessionInhibitProvider::FreeDesktopPowerManagement => (
                "org.freedesktop.PowerManagement.Inhibit",
                "/org/freedesktop/PowerManagement/Inhibit",
                "org.freedesktop.PowerManagement.Inhibit",
                "UnInhibit",
            ),
        };
        conn.call_method(Some(dest), path, Some(iface), method, &(cookie,))
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!("调用 {iface}.{method}({cookie}) 失败：{err}"),
            })
    }

    /// 锁定当前用户桌面会话：优先 `org.freedesktop.login1.Session.Lock`，失败回落 `loginctl lock-session`。
    pub(super) fn lock_session() -> Result<(), InfraError> {
        call_login1_current_session_method("lock_screen", "Lock")
            .or_else(|_| run_command_checked("lock_screen", "loginctl", &["lock-session"]))
    }

    /// 注销当前用户桌面会话：优先 `org.freedesktop.login1.Session.Terminate`，失败回落 `loginctl terminate-session`。
    pub(super) fn terminate_session() -> Result<(), InfraError> {
        call_login1_current_session_method("sign_out", "Terminate").or_else(|_| {
            let session_id = std::env::var("XDG_SESSION_ID").unwrap_or_default();
            if session_id.trim().is_empty() {
                Err(InfraError::SystemControl {
                    action: "sign_out",
                    reason: "无法定位当前 Linux 会话 ID（XDG_SESSION_ID 为空且 login1 解析失败）"
                        .to_owned(),
                })
            } else {
                run_command_checked(
                    "sign_out",
                    "loginctl",
                    &["terminate-session", session_id.trim()],
                )
            }
        })
    }

    /// 通过 `org.freedesktop.login1.Manager.Reboot(false)` 执行宿主机重启。
    pub(super) fn reboot_system() -> Result<(), InfraError> {
        run_dbus_blocking("restart", async {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "restart",
                    reason: format!("连接 D-Bus System bus 失败：{err}"),
                })?;
            conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Reboot",
                &(false,),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "restart",
                reason: format!("调用 login1.Manager.Reboot 失败：{err}"),
            })
        })
    }

    /// 通过 `org.freedesktop.login1.Manager.PowerOff(false)` 执行宿主机关机。
    pub(super) fn power_off_system() -> Result<(), InfraError> {
        run_dbus_blocking("shutdown", async {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "shutdown",
                    reason: format!("连接 D-Bus System bus 失败：{err}"),
                })?;
            conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "PowerOff",
                &(false,),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "shutdown",
                reason: format!("调用 login1.Manager.PowerOff 失败：{err}"),
            })
        })
    }

    /// 在 `org.freedesktop.login1` 上定位当前会话对象路径并调用指定会话方法（`Lock` / `Terminate`）。
    fn call_login1_current_session_method(
        action: &'static str,
        method: &'static str,
    ) -> Result<(), InfraError> {
        let session_id = std::env::var("XDG_SESSION_ID")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let pid = std::process::id();

        run_dbus_blocking(action, async move {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("连接 D-Bus System bus 失败：{err}"),
                })?;

            let session_path: OwnedObjectPath = if let Some(ref sid) = session_id {
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSession",
                        &(sid.as_str(),),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("login1.GetSession({sid}) 失败：{err}"),
                    })?;
                reply
                    .body()
                    .deserialize()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("解析 login1 会话路径失败：{err}"),
                    })?
            } else {
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSessionByPID",
                        &(pid,),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("login1.GetSessionByPID({pid}) 失败：{err}"),
                    })?;
                reply
                    .body()
                    .deserialize()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("解析 login1 会话路径失败：{err}"),
                    })?
            };

            conn.call_method(
                Some("org.freedesktop.login1"),
                session_path.as_str(),
                Some("org.freedesktop.login1.Session"),
                method,
                &(),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("调用 login1.Session.{method} 失败：{err}"),
            })
        })
    }

    /// 在独立单线程 Tokio 运行时上执行短周期 D-Bus 异步调用，避免在外部已有 Tokio 运行时线程内直接 `block_on` 引发 panic。
    fn run_dbus_blocking<F, T>(action: &'static str, future: F) -> Result<T, InfraError>
    where
        F: Future<Output = Result<T, InfraError>> + Send + 'static,
        T: Send + 'static,
    {
        let join = thread::Builder::new()
            .name("nndesk-dbus-call".to_owned())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("创建临时 Tokio D-Bus 运行时失败：{err}"),
                    })?;
                rt.block_on(future)
            })
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("启动 D-Bus 执行线程失败：{err}"),
            })?;

        join.join().map_err(|_| InfraError::SystemControl {
            action,
            reason: "D-Bus 执行线程异常 panic".to_owned(),
        })?
    }

    /// 执行外部系统命令并检查退出码。
    pub(super) fn run_command_checked(
        action: &'static str,
        program: &str,
        args: &[&str],
    ) -> Result<(), InfraError> {
        let output =
            Command::new(program)
                .args(args)
                .output()
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("执行 {program} 失败：{err}"),
                })?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(InfraError::SystemControl {
                action,
                reason: format!(
                    "执行 {program} 返回非零退出码（{}）：{}",
                    output.status,
                    stderr.trim()
                ),
            })
        }
    }
}
