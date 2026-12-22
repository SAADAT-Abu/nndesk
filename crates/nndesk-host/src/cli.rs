//! `nndesk-host` 命令行参数解析与运行模式定义。
//!
//! 支持全部生产与运维模式：
//! - `--run-console`：前台调试与 Linux systemd 服务运行模式；
//! - `--run-service`：Windows SCM 服务控制分发模式；
//! - `--worker`：由 Session 0 服务派生在活跃控制台会话中的交互式采集/输入子进程模式；
//! - `--terminal-helper`：仅在真实非 `SYSTEM` 登录用户会话内常驻托管持久化 PTY 池的守护进程模式；
//! - `--install-service` / `--uninstall-service`：Windows SCM 服务注册与卸载；
//! - `--setup-vdd` / `--uninstall-vdd` / `--setup-steam-audio`：受控虚拟显示器与 Steam 虚拟声卡驱动运维。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::NNDESK_SERVICE_NAME;

use crate::terminal_security::is_non_system_interactive_user_sid;

/// 无头被控端进程运行模式。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostRunMode {
    /// 前台控制台模式（调试或 Linux systemd 托管）。
    RunConsole,
    /// Windows SCM 服务分发模式（Session 0 监管器）。
    RunService,
    /// 交互式用户会话 Worker 模式（由 Session 0 服务拉起）。
    RunWorker {
        session_id: Option<u32>,
        desktop: Option<String>,
    },
    /// 登录用户会话持久化终端守护进程模式（跨 UAC/锁屏常驻，严禁在 SYSTEM 令牌下启动）。
    RunTerminalHelper {
        session_id: u32,
        pipe_name: String,
        user_sid: String,
    },
    /// 向 Windows SCM 注册自启动宿主服务。
    InstallService,
    /// 停止并卸载已注册的 Windows 宿主服务。
    UninstallService,
    /// 安装或修复随包虚拟显示器驱动，并为配置目录赋予本地标准用户写权限。
    SetupVdd { driver_dir: Option<PathBuf> },
    /// 仅卸载由 NNDesk 托管安装的虚拟显示器驱动（不误删用户自有第三方驱动）。
    UninstallVdd,
    /// 启用本机已安装的 Steam 官方 WHQL 虚拟音频驱动。
    SetupSteamAudio,
    /// 输出命令行帮助信息。
    ShowHelp,
}

/// 经严格解析与校验后的 `nndesk-host` 启动配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCliOptions {
    pub mode: HostRunMode,
    pub config_root: Option<PathBuf>,
    pub service_name: String,
    pub loopback_only: bool,
    pub disable_hw_codec: bool,
    pub terminal_pipe: Option<String>,
}

impl Default for HostCliOptions {
    fn default() -> Self {
        Self {
            mode: HostRunMode::RunConsole,
            config_root: None,
            service_name: NNDESK_SERVICE_NAME.to_owned(),
            loopback_only: false,
            disable_hw_codec: false,
            terminal_pipe: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingModeTag {
    ShowHelp,
    RunConsole,
    RunService,
    RunWorker,
    RunTerminalHelper,
    InstallService,
    UninstallService,
    SetupVdd,
    UninstallVdd,
    SetupSteamAudio,
}

/// 解析命令行参数列表（不含 `argv[0]`），拒绝未知选项、重复互斥模式、SYSTEM SID 及非法会话编号。
pub fn parse_cli_args<I, S>(args: I) -> Result<HostCliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode_tag: Option<PendingModeTag> = None;
    let mut config_root: Option<PathBuf> = None;
    let mut service_name = NNDESK_SERVICE_NAME.to_owned();
    let mut loopback_only = false;
    let mut disable_hw_codec = false;
    let mut session_id: Option<u32> = None;
    let mut worker_desktop: Option<String> = None;
    let mut terminal_pipe: Option<String> = None;
    let mut helper_user_sid: Option<String> = None;
    let mut driver_dir: Option<PathBuf> = None;

    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => set_exclusive_tag(&mut mode_tag, PendingModeTag::ShowHelp)?,
            "--run-console" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunConsole)?,
            "--run-service" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunService)?,
            "--worker" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunWorker)?,
            "--terminal-helper" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::RunTerminalHelper)?;
            }
            "--install-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::InstallService)?;
            }
            "--uninstall-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::UninstallService)?;
            }
            "--setup-vdd" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::SetupVdd)?;
            }
            "--uninstall-vdd" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::UninstallVdd)?;
            }
            "--setup-steam-audio" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::SetupSteamAudio)?;
            }
            "--driver-dir" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--driver-dir` argument is missing a directory path value".to_owned()
                })?;
                if raw.trim().is_empty() {
                    return Err("The `--driver-dir` directory path cannot be empty".to_owned());
                }
                driver_dir = Some(PathBuf::from(raw));
            }
            "--loopback-only" => {
                loopback_only = true;
            }
            "--disable-hw-codec" => {
                disable_hw_codec = true;
            }
            "--config-root" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--config-root` argument is missing a directory path value".to_owned()
                })?;
                if raw.trim().is_empty() {
                    return Err("The `--config-root` directory path cannot be empty".to_owned());
                }
                config_root = Some(PathBuf::from(raw));
            }
            "--service-name" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--service-name` argument is missing a service name value".to_owned()
                })?;
                nndesk_infrastructure::validate_service_name(&raw)
                    .map_err(|err| format!("Invalid service name: {err}"))?;
                service_name = raw;
            }
            "--session-id" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--session-id` argument is missing a session number".to_owned()
                })?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|_| format!("`--session-id` must be a non-negative integer: {raw}"))?;
                session_id = Some(parsed);
            }
            "--desktop" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--desktop` argument is missing a desktop name".to_owned()
                })?;
                if raw.trim().is_empty() {
                    return Err("The `--desktop` argument cannot be empty".to_owned());
                }
                worker_desktop = Some(raw);
            }
            "--terminal-pipe" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--terminal-pipe` argument is missing a named pipe path".to_owned()
                })?;
                if raw.trim().is_empty() {
                    return Err("The `--terminal-pipe` argument cannot be empty".to_owned());
                }
                terminal_pipe = Some(raw);
            }
            "--user-sid" => {
                let raw = iter.next().ok_or_else(|| {
                    "The `--user-sid` argument is missing the interactive logon user SID".to_owned()
                })?;
                if !is_non_system_interactive_user_sid(&raw) {
                    return Err(format!(
                        "Rejecting an illegal or privileged system `--user-sid` (SYSTEM elevation is strictly forbidden): {raw}"
                    ));
                }
                helper_user_sid = Some(raw);
            }
            other => {
                return Err(format!(
                    "Unknown command line argument: {other} (use `--help` to see usage)"
                ));
            }
        }
    }

    let selected_tag = mode_tag.unwrap_or(PendingModeTag::RunConsole);
    if driver_dir.is_some() && selected_tag != PendingModeTag::SetupVdd {
        return Err("`--driver-dir` can only be used with `--setup-vdd`".to_owned());
    }

    let resolved_mode = match selected_tag {
        PendingModeTag::RunWorker => {
            if helper_user_sid.is_some() {
                return Err("`--user-sid` can only be used with `--terminal-helper`".to_owned());
            }
            HostRunMode::RunWorker {
                session_id,
                desktop: worker_desktop,
            }
        }
        PendingModeTag::RunTerminalHelper => {
            if worker_desktop.is_some() {
                return Err("`--desktop` can only be used with `--worker`".to_owned());
            }
            let sid = session_id
                .ok_or_else(|| "`--terminal-helper` requires `--session-id` as well".to_owned())?;
            let pipe = terminal_pipe.take().ok_or_else(|| {
                "`--terminal-helper` requires `--terminal-pipe` as well".to_owned()
            })?;
            let user_sid = helper_user_sid.ok_or_else(|| {
                "`--terminal-helper` requires a non-SYSTEM `--user-sid` as well".to_owned()
            })?;
            HostRunMode::RunTerminalHelper {
                session_id: sid,
                pipe_name: pipe,
                user_sid,
            }
        }
        other => {
            if session_id.is_some()
                || worker_desktop.is_some()
                || helper_user_sid.is_some()
                || terminal_pipe.is_some()
            {
                return Err(
                    "`--session-id`, `--desktop`, `--terminal-pipe` and `--user-sid` can only be used with `--worker` or `--terminal-helper`".to_owned(),
                );
            }
            match other {
                PendingModeTag::ShowHelp => HostRunMode::ShowHelp,
                PendingModeTag::RunConsole => HostRunMode::RunConsole,
                PendingModeTag::RunService => HostRunMode::RunService,
                PendingModeTag::InstallService => HostRunMode::InstallService,
                PendingModeTag::UninstallService => HostRunMode::UninstallService,
                PendingModeTag::SetupVdd => HostRunMode::SetupVdd { driver_dir },
                PendingModeTag::UninstallVdd => HostRunMode::UninstallVdd,
                PendingModeTag::SetupSteamAudio => HostRunMode::SetupSteamAudio,
                PendingModeTag::RunWorker | PendingModeTag::RunTerminalHelper => unreachable!(),
            }
        }
    };

    Ok(HostCliOptions {
        mode: resolved_mode,
        config_root,
        service_name,
        loopback_only,
        disable_hw_codec,
        terminal_pipe,
    })
}

/// Builds the concise English usage text printed by `--help`.
pub fn format_usage() -> &'static str {
    "NNDesk headless host and system service (nndesk-host)\n\
Usage:\n\
  nndesk-host --run-console [--config-root <DIR>] [--loopback-only] [--disable-hw-codec]\n\
  nndesk-host --run-service [--service-name <NAME>] [--config-root <DIR>] [--disable-hw-codec]\n\
  nndesk-host --worker [--session-id <ID>] [--desktop <NAME>] [--terminal-pipe <PIPE>] [--config-root <DIR>] [--disable-hw-codec]\n\
  nndesk-host --terminal-helper --session-id <ID> --terminal-pipe <PIPE> --user-sid <SID> [--config-root <DIR>]\n\
  nndesk-host --install-service [--service-name <NAME>] [--config-root <DIR>]\n\
  nndesk-host --uninstall-service [--service-name <NAME>]\n\
  nndesk-host --setup-vdd [--driver-dir <DIR>]\n\
  nndesk-host --uninstall-vdd\n\
  nndesk-host --setup-steam-audio\n\
\n\
Environment variables:\n\
  NNDESK_DISABLE_HW_CODEC=1    Disable all hardware codec probing and creation and force OpenH264 software encoding\n"
}

fn set_exclusive_tag(
    slot: &mut Option<PendingModeTag>,
    next: PendingModeTag,
) -> Result<(), String> {
    if let Some(existing) = slot {
        return Err(format!(
            "Mutually exclusive run mode arguments detected: {existing:?} was already given, so {next:?} cannot be given too"
        ));
    }
    *slot = Some(next);
    Ok(())
}
