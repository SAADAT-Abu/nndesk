//! 跨进程硬件编解码能力隔离探针（`--probe-codecs`）：
//!
//! 设计原因与取舍：
//! - Windows 显卡驱动（如 `amdxc64.dll` / `amdh265enc64.dll` / `mfx_mft_*`）在 MFT 激活、D3D11 绑定或
//!   格式协商时可能抛出原生 SEH 硬件异常（如 `0xC0000094` 整数除零、`0xC0000005` 访问违例），
//!   Rust 侧无法在同进程安全拦截；
//! - 本模块复用当前可执行文件自身（与 `--state-watchdog` 同构，零额外二进制分发成本），
//!   以 `CREATE_NO_WINDOW` 无窗子进程运行硬件探测并在子进程内调用 `SetErrorMode(SEM_NOGPFAULTERRORBOX)`
//!   抑制系统崩溃弹窗；父进程并行读取 stdout/stderr（防管道缓冲死锁）并设 15 秒超时上限；
//! - 只有子进程以真实原生崩溃退出码（如 `0xC0000094`、Unix 信号）异常中止时才落盘 `hw_codec_guard.json`
//!   并触发持久熔断；超时、启动失败、输出非法等临时失败仅在当前进程内临时降级且绝不写盘，
//!   下次启动自动重试，同时兼容自动清理历史「`exit_code: null` / `0`」错误落盘的旧熔断文件。
//!
//! @author kongweiguang

use std::{
    env,
    io::{self, Read, Write},
    path::Path,
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use tracing::{info, warn};

use crate::codec::{
    hw_guard::{
        HardwareCodecFaultRecord, HardwareCodecGuardState, clear_driver_fault_record,
        current_gpu_driver_fingerprint, current_unix_secs, describe_probe_exit_code,
        format_exit_code_hex, is_genuine_native_crash_exit_code, is_hardware_codec_disabled_by_cli,
        is_hardware_codec_disabled_by_env, is_hardware_codec_user_enabled,
        load_driver_fault_record, save_driver_fault_record, set_guard_state_snapshot,
        set_hardware_codec_driver_fault, set_hardware_codec_probe_unavailable,
        should_reuse_driver_fault_record,
    },
    probe::{CodecProbeReport, probe_local_codecs_with_stages, software_only_codec_probe_report},
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
};

/// 命令行首参标志：将当前二进制切换为短生命周期硬件编解码隔离探针子进程模式。
pub const CODEC_PROBE_CLI_FLAG: &str = "--probe-codecs";

/// 传递给探针子进程的防递归环境变量标识。
pub const CODEC_PROBE_CHILD_ENV_VAR: &str = "NNDESK_CODEC_PROBE_CHILD";

/// 探针子进程 stderr 阶段标记前缀（用于在硬件异常瞬间精准定位故障阶段）。
pub const CODEC_PROBE_STAGE_PREFIX: &str = "NNDESK_PROBE_STAGE:";

/// 隔离探针子进程默认超时预算（正常机器 30~300ms 完成，15s 兜底慢驱动初始化与临时卡顿）。
pub const DEFAULT_CODEC_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// 隔离硬件编解码探测结果，同时承载最终可用报告、护盾运行态及是否本次首次触发自动熔断。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IsolatedCodecProbeOutcome {
    pub report: CodecProbeReport,
    pub guard_state: HardwareCodecGuardState,
    /// `true` 表示本次启动/重测中刚捕获到新的显卡驱动崩溃并落盘熔断，供 UI 做单次温和提示。
    pub freshly_tripped_fault: bool,
}

/// 统一收口隔离探测结果：同步发布父进程原生 NVENC 准入快照并写入护盾运行态槽，防止遗漏路径造成状态分裂。
fn finish_outcome(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
    freshly_tripped_fault: bool,
) -> IsolatedCodecProbeOutcome {
    update_admitted_native_nvenc_codecs_from_report(&report);
    set_guard_state_snapshot(guard_state.clone());
    IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault,
    }
}

/// 纯函数判断命令行参数是否命中 `<exe> --probe-codecs` 隔离探针子进程入口。
pub fn is_codec_probe_child_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let _exe = it.next();
    it.next()
        .is_some_and(|arg| arg.as_ref() == CODEC_PROBE_CLI_FLAG)
}

/// 从探针子进程 `stderr` 文本中提取最后一条 `NNDESK_PROBE_STAGE:<stage>` 阶段名。
pub fn parse_last_probe_stage(stderr_text: &str) -> String {
    stderr_text
        .lines()
        .rev()
        .find_map(|line| {
            line.trim()
                .strip_prefix(CODEC_PROBE_STAGE_PREFIX)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "startup_init".to_owned())
}

/// 供 `nndesk-desktop` / `nndesk-host` 的 `main.rs` 顶部调用的早退入口：
/// - 命中 `--probe-codecs` 时在当前隔离进程内完成硬件探测、将 JSON 输出至 stdout 并返回 `Some(ExitCode::SUCCESS)`；
/// - 常规启动时零开销返回 `None`。
pub fn maybe_run_codec_probe_child_from_args() -> Option<ExitCode> {
    if !is_codec_probe_child_args(env::args()) {
        return None;
    }
    suppress_native_crash_dialogs();
    // 子进程只负责探测真实硬件，清除可能残留的进程内熔断位；但若外部环境变量已显式禁用硬件编解码，
    // 仍必须严格短路返回纯软件报告，确保直接 CLI 调用也绝不触碰显卡驱动。
    set_hardware_codec_driver_fault(None);
    let report = if is_hardware_codec_disabled_by_env() {
        let report = software_only_codec_probe_report();
        update_admitted_native_nvenc_codecs_from_report(&report);
        report
    } else {
        probe_local_codecs_with_stages(|stage| {
            let mut err = io::stderr().lock();
            let _ = writeln!(err, "{CODEC_PROBE_STAGE_PREFIX}{stage}");
            let _ = err.flush();
        })
    };
    match serde_json::to_string(&report) {
        Ok(json) => {
            let mut out = io::stdout().lock();
            if out.write_all(json.as_bytes()).is_ok() && out.flush().is_ok() {
                Some(ExitCode::SUCCESS)
            } else {
                Some(ExitCode::FAILURE)
            }
        }
        Err(_) => Some(ExitCode::FAILURE),
    }
}

/// 供无返回值 `fn main()` 组合根一行接入的便捷入口：命中 `--probe-codecs` 时执行完探测后直接退出。
pub fn run_codec_probe_child_and_exit_if_matched() {
    if let Some(code) = maybe_run_codec_probe_child_from_args() {
        let raw = if code == ExitCode::SUCCESS { 0 } else { 1 };
        std::process::exit(raw);
    }
}

/// 在 Windows 探针子进程内关闭系统错误与 GP 故障弹窗，避免老驱动崩溃时 WER 挂起或弹窗打扰用户。
fn suppress_native_crash_dialogs() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
        };
        // SAFETY: 仅修改当前隔离探针子进程的错误提示模式，不影响父进程与其他进程。
        unsafe {
            let _ = SetErrorMode(
                SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX,
            );
        }
    }
}

/// 执行带全局策略裁决、GPU 驱动指纹熔断缓存与 Windows 子进程隔离的本机编解码探测（生产组合根首选入口）。
pub fn probe_local_codecs_isolated(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    #[cfg(windows)]
    {
        let current_exe = env::current_exe().ok();
        probe_local_codecs_isolated_with_executable(
            current_exe.as_deref(),
            &[CODEC_PROBE_CLI_FLAG],
            state_dir,
            force_reprobe,
            DEFAULT_CODEC_PROBE_TIMEOUT,
        )
    }
    #[cfg(not(windows))]
    {
        probe_local_codecs_in_process_guarded(state_dir, force_reprobe)
    }
}

/// 非 Windows 平台默认进程内策略守卫探测（仍统一尊重 ENV / CLI / 用户偏好 / 熔断清除逻辑）。
#[cfg(not(windows))]
fn probe_local_codecs_in_process_guarded(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }
    // 探测成功后才清理旧熔断文件，避免失败时丢失既有保护记录。
    let report = probe_local_codecs_with_stages(|_| {});
    set_hardware_codec_driver_fault(None);
    if let Some(dir) = state_dir {
        clear_driver_fault_record(dir);
    }
    let guard_state = guard_state_from_report(&report);
    finish_outcome(report, guard_state, false)
}

/// 使用显式指定的探针子进程可执行文件与参数执行完整跨进程隔离探测（供 Windows 生产路径与跨平台故障仿真测试共用）。
///
/// 闭环语义：
/// 1. 优先校验 `NNDESK_DISABLE_HW_CODEC` / `--disable-hw-codec` / 用户关闭开关 -> 0ms 返回软编解；
/// 2. 非强制重测时校验 `hw_codec_guard.json`：仅真实原生崩溃且 GPU 驱动指纹一致才复用熔断；
///    历史非崩溃旧记录（`exit_code: null`/`0`/普通错误）或指纹变更均自动删除旧文件并继续正常探测；
/// 3. 拉起无窗口隔离探针子进程并设超时上限：成功才清除旧熔断并返回实测报告；
///    真实原生崩溃则落盘熔断并置位驱动异常护盾；临时失败仅置位进程内临时门控，绝不写盘且保留既有有效崩溃记录。
pub fn probe_local_codecs_isolated_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> IsolatedCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }

    let current_fp = current_gpu_driver_fingerprint();
    // 强制重测前先快照既有有效崩溃熔断记录；替换探针成功前绝不删除文件，临时失败时原样保留保护。
    let prior_valid_crash_guard = if force_reprobe {
        match state_dir.and_then(load_driver_fault_record) {
            Some(saved) if should_reuse_driver_fault_record(&saved, &current_fp) => Some(saved),
            Some(_) => {
                if let Some(dir) = state_dir {
                    clear_driver_fault_record(dir);
                }
                None
            }
            None => None,
        }
    } else {
        None
    };

    // 防止误在探针子进程内嵌套拉起子进程导致无限递归。
    if env::var_os(CODEC_PROBE_CHILD_ENV_VAR).is_some() {
        let report = probe_local_codecs_with_stages(|_| {});
        let guard_state = guard_state_from_report(&report);
        return finish_outcome(report, guard_state, false);
    }

    let Some(exe) = executable else {
        warn!("无法定位当前可执行文件路径，回退软件编解码兜底以保障稳定启动");
        let report = software_only_codec_probe_report();
        let guard_state = HardwareCodecGuardState::SoftwareOnlyNoHardware;
        return finish_outcome(report, guard_state, false);
    };

    match run_probe_subprocess(exe, probe_args, timeout) {
        Ok(report) => {
            set_hardware_codec_driver_fault(None);
            if let Some(dir) = state_dir {
                clear_driver_fault_record(dir);
            }
            let guard_state = guard_state_from_report(&report);
            info!(
                hw_encoder = report.has_hardware_encoder(),
                hw_decoder = report.has_hardware_decoder(),
                "跨进程硬件编解码隔离探针完成"
            );
            finish_outcome(report, guard_state, false)
        }
        Err(failure) => {
            if is_genuine_native_crash_exit_code(failure.exit_code) {
                let fault = HardwareCodecFaultRecord {
                    exit_code: failure.exit_code,
                    exit_code_hex: failure.exit_code.map(format_exit_code_hex),
                    stage: failure.stage,
                    reason: failure.reason,
                    gpu_fingerprint: current_fp,
                    recorded_at_unix: current_unix_secs(),
                };
                warn!(
                    exit_code = ?fault.exit_code_hex,
                    stage = %fault.stage,
                    reason = %fault.reason,
                    "硬件编解码隔离探针真实崩溃，已自动熔断并降级至 OpenH264 软件编解码"
                );
                set_hardware_codec_driver_fault(Some(fault.clone()));
                if let Some(dir) = state_dir
                    && let Err(err) = save_driver_fault_record(dir, &fault)
                {
                    warn!("持久化显卡驱动异常熔断记录失败（进程内护盾仍已生效）：{err}");
                }
                finish_outcome(
                    software_only_codec_probe_report(),
                    HardwareCodecGuardState::TrippedByDriverFault(fault),
                    true,
                )
            } else if let Some(prior) = prior_valid_crash_guard {
                warn!(
                    stage = %failure.stage,
                    reason = %failure.reason,
                    "强制重测探针临时失败，保留既有有效显卡驱动崩溃熔断保护"
                );
                set_hardware_codec_driver_fault(Some(prior.clone()));
                finish_outcome(
                    software_only_codec_probe_report(),
                    HardwareCodecGuardState::TrippedByDriverFault(prior),
                    false,
                )
            } else {
                warn!(
                    stage = %failure.stage,
                    reason = %failure.reason,
                    "硬件编解码隔离探针临时失败，仅进程内降级至 OpenH264 软件编解码（不落盘熔断）"
                );
                set_hardware_codec_driver_fault(None);
                set_hardware_codec_probe_unavailable(failure.stage.clone(), failure.reason.clone());
                let guard_state = HardwareCodecGuardState::ProbeUnavailable {
                    stage: failure.stage,
                    reason: failure.reason,
                };
                finish_outcome(software_only_codec_probe_report(), guard_state, false)
            }
        }
    }
}

/// 统一执行外部禁用、用户关闭与同指纹历史熔断短路判定；命中时 0ms 返回软编解结果，无需启动子进程。
fn evaluate_policy_short_circuit(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> Option<IsolatedCodecProbeOutcome> {
    if is_hardware_codec_disabled_by_env() {
        let guard_state = HardwareCodecGuardState::DisabledByEnv;
        return Some(finish_outcome(
            software_only_codec_probe_report(),
            guard_state,
            false,
        ));
    }
    if is_hardware_codec_disabled_by_cli() {
        let guard_state = HardwareCodecGuardState::DisabledByCli;
        return Some(finish_outcome(
            software_only_codec_probe_report(),
            guard_state,
            false,
        ));
    }
    if !is_hardware_codec_user_enabled() {
        let guard_state = HardwareCodecGuardState::DisabledByUser;
        return Some(finish_outcome(
            software_only_codec_probe_report(),
            guard_state,
            false,
        ));
    }

    if !force_reprobe
        && let Some(dir) = state_dir
        && let Some(saved) = load_driver_fault_record(dir)
    {
        let current_fp = current_gpu_driver_fingerprint();
        if should_reuse_driver_fault_record(&saved, &current_fp) {
            warn!(
                exit_code = ?saved.exit_code_hex,
                stage = %saved.stage,
                "命中同版本显卡驱动真实崩溃熔断记录，跳过硬件探测并安全使用 OpenH264 软件编解码"
            );
            set_hardware_codec_driver_fault(Some(saved.clone()));
            return Some(finish_outcome(
                software_only_codec_probe_report(),
                HardwareCodecGuardState::TrippedByDriverFault(saved),
                false,
            ));
        }
        info!(
            exit_code = ?saved.exit_code,
            stage = %saved.stage,
            "检测到过期或非原生崩溃的历史熔断记录，自动清理后重新执行隔离硬件编解码探测"
        );
        clear_driver_fault_record(dir);
        set_hardware_codec_driver_fault(None);
    }

    None
}

/// 根据探针返回的报告推导当前护盾运行态。
fn guard_state_from_report(report: &CodecProbeReport) -> HardwareCodecGuardState {
    let hw_encoder = report.has_hardware_encoder();
    let hw_decoder = report.has_hardware_decoder();
    if hw_encoder || hw_decoder {
        HardwareCodecGuardState::Active {
            hw_encoder,
            hw_decoder,
        }
    } else {
        HardwareCodecGuardState::SoftwareOnlyNoHardware
    }
}

struct SubprocessProbeFailure {
    exit_code: Option<i32>,
    stage: String,
    reason: String,
}

/// 启动隔离探针子进程，并行排空 stdout/stderr 管道防死锁，并在超时后强制回收。
fn run_probe_subprocess(
    exe: &Path,
    probe_args: &[&str],
    timeout: Duration,
) -> Result<CodecProbeReport, SubprocessProbeFailure> {
    let mut cmd = Command::new(exe);
    cmd.args(probe_args)
        .env(CODEC_PROBE_CHILD_ENV_VAR, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| SubprocessProbeFailure {
        exit_code: None,
        stage: "spawn_probe_child".to_owned(),
        reason: format!("启动硬件编解码探针子进程失败：{err}"),
    })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    let last_stage = parse_last_probe_stage(&stderr_text);

    let Some(status) = status else {
        return Err(SubprocessProbeFailure {
            exit_code: None,
            stage: last_stage,
            reason: format!(
                "硬件编解码探测在 {}s 内未响应（疑似驱动初始化超时）",
                timeout.as_secs().max(1)
            ),
        });
    };

    if !status.success() {
        let code = {
            let raw = status.code();
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                raw.or_else(|| status.signal().map(|signal| -(signal as i32)))
            }
            #[cfg(not(unix))]
            {
                raw
            }
        };
        let detail = code.map_or_else(|| "进程被信号异常终止".to_owned(), describe_probe_exit_code);
        return Err(SubprocessProbeFailure {
            exit_code: code,
            stage: last_stage,
            reason: format!("硬件编解码探测异常退出：{detail}"),
        });
    }

    serde_json::from_slice::<CodecProbeReport>(&stdout_bytes).map_err(|err| {
        SubprocessProbeFailure {
            exit_code: status.code(),
            stage: last_stage,
            reason: format!("解析硬件编解码探测结果失败：{err}"),
        }
    })
}
