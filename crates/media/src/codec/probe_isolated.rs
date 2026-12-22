//! Cross-process hardware codec capability isolation probe (`--probe-codecs`):
//!
//! Design and trade-offs:
//! - Windows GPU drivers (such as `amdxc64.dll` / `amdh265enc64.dll` / `mfx_mft_*`) may raise
//!   native SEH hardware exceptions
//!   (such as `0xC0000094` integer divide by zero, `0xC0000005` access violation) during MFT
//!   activation, D3D11 binding or format negotiation,
//!   which the Rust side cannot intercept safely in the same process;
//! - this module reuses the current executable itself (the same shape as `--state-watchdog`, with
//!   zero extra binary distribution cost),
//!   running the hardware probe in a windowless `CREATE_NO_WINDOW` child process that calls
//!   `SetErrorMode(SEM_NOGPFAULTERRORBOX)`
//!   to suppress system crash dialogs; the parent reads stdout/stderr in parallel (preventing pipe
//!   buffer deadlock) with a 15 second timeout cap;
//! - `hw_codec_guard.json` is persisted and a lasting circuit break triggered only when the child
//!   process aborts with a real native crash exit code (such as `0xC0000094`, a Unix signal);
//!   temporary failures such as timeouts, start failures or invalid output only degrade temporarily
//!   within the current process and are never written to disk,
//!   retrying automatically on next startup, while also cleaning up old circuit breaker files
//!   wrongly persisted as "`exit_code: null` / `0`" in the past.
//!
//! @author kongweiguang

use std::{
    env,
    io::{self, Read, Write},
    path::Path,
    process::{Command, ExitCode, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use tracing::{info, warn};

use crate::codec::{
    hw_guard::{
        HardwareCodecFaultRecord, HardwareCodecGuardState, clear_driver_fault_record,
        current_gpu_driver_fingerprint, current_unix_secs, describe_probe_exit_code,
        format_exit_code_hex, in_memory_driver_fault_record, is_genuine_native_crash_exit_code,
        is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
        is_hardware_codec_user_enabled, load_driver_fault_record,
        platform_supports_hardware_codecs, save_driver_fault_record,
        set_hardware_codec_driver_fault, should_reuse_driver_fault_record,
    },
    probe::{CodecProbeReport, probe_local_codecs_with_stages, software_only_codec_probe_report},
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
};

/// First command-line argument flag: switches the current binary into the short-lived hardware
/// codec isolation probe child process mode.
pub const CODEC_PROBE_CLI_FLAG: &str = "--probe-codecs";

/// Anti-recursion environment variable marker passed to the probe child process.
pub const CODEC_PROBE_CHILD_ENV_VAR: &str = "NNDESK_CODEC_PROBE_CHILD";

/// Prefix of the probe child process stderr stage markers (to pinpoint the failing stage the
/// instant a hardware exception happens).
pub const CODEC_PROBE_STAGE_PREFIX: &str = "NNDESK_PROBE_STAGE:";

/// Default timeout budget of the isolated probe child process (normal machines finish in 30~300ms;
/// 15s covers slow driver initialization and temporary stalls).
pub const DEFAULT_CODEC_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Isolated hardware codec probe result, carrying the final usable report, the shield runtime state
/// and whether this run tripped the automatic circuit breaker for the first time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IsolatedCodecProbeOutcome {
    pub report: CodecProbeReport,
    pub guard_state: HardwareCodecGuardState,
    /// `true` means a new GPU driver crash was just caught and a circuit break persisted during
    /// this startup/retest, for the UI to show a single gentle notice.
    pub freshly_tripped_fault: bool,
}

pub use super::probe_deferred::{DeferredCodecProbeOutcome, publish_deferred_codec_probe_outcome};

/// Builds a side-effect-free result; global publishing is done uniformly by
/// `publish_deferred_codec_probe_outcome`.
fn finish_outcome(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
    freshly_tripped_fault: bool,
) -> DeferredCodecProbeOutcome {
    DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault,
    })
}

/// A successful probe carries a "clear the old circuit breaker only on publish" action, so the
/// existing protection record is kept when a stale result is dropped.
fn finish_successful_outcome(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
    state_dir: Option<&Path>,
) -> DeferredCodecProbeOutcome {
    DeferredCodecProbeOutcome::with_clear_on_publish(
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        },
        state_dir.map(Path::to_path_buf),
    )
}

/// Resolves the explicit policy and platform short-circuit results of the isolated probe without
/// starting a child process or reading/writing the circuit breaker file.
/// The order of Env/Cli/User cannot change; only when all those explicit wishes allow does an
/// unsupported platform return PlatformUnsupported.
pub fn try_short_circuit_isolated_probe_for_platform(
    env_disabled: bool,
    cli_disabled: bool,
    user_enabled: bool,
    platform_supported: bool,
) -> Option<IsolatedCodecProbeOutcome> {
    let guard_state = if env_disabled {
        HardwareCodecGuardState::DisabledByEnv
    } else if cli_disabled {
        HardwareCodecGuardState::DisabledByCli
    } else if !user_enabled {
        HardwareCodecGuardState::DisabledByUser
    } else if !platform_supported {
        HardwareCodecGuardState::PlatformUnsupported
    } else {
        return None;
    };
    Some(IsolatedCodecProbeOutcome {
        report: software_only_codec_probe_report(),
        guard_state,
        freshly_tripped_fault: false,
    })
}

/// Pure function deciding whether the command-line arguments hit the `<exe> --probe-codecs`
/// isolated probe child process entry.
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

/// Extracts the last `NNDESK_PROBE_STAGE:<stage>` stage name from the probe child process `stderr`
/// text.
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

/// Early-exit entry called at the top of `main.rs` in `nndesk-desktop` / `nndesk-host`:
/// - on `--probe-codecs` it runs the hardware probe in the current isolated process, writes JSON to
///   stdout and returns `Some(ExitCode::SUCCESS)`;
/// - on a normal startup it returns `None` at zero cost.
pub fn maybe_run_codec_probe_child_from_args() -> Option<ExitCode> {
    if !is_codec_probe_child_args(env::args()) {
        return None;
    }
    suppress_native_crash_dialogs();
    // Direct CLI calls follow the same short-circuit order; an unsupported platform must not clean
    // up or scan driver state, nor enter any hardware backend.
    let early = try_short_circuit_isolated_probe_for_platform(
        is_hardware_codec_disabled_by_env(),
        is_hardware_codec_disabled_by_cli(),
        is_hardware_codec_user_enabled(),
        platform_supports_hardware_codecs(),
    );
    let report = if let Some(outcome) = early {
        update_admitted_native_nvenc_codecs_from_report(&outcome.report);
        outcome.report
    } else {
        // The child process only probes real hardware, clearing any possibly leftover in-process
        // circuit breaker bit.
        set_hardware_codec_driver_fault(None);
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

/// Convenience entry for a `fn main()` composition root with no return value to hook in with one
/// line: on `--probe-codecs` it exits directly after the probe.
pub fn run_codec_probe_child_and_exit_if_matched() {
    if let Some(code) = maybe_run_codec_probe_child_from_args() {
        let raw = if code == ExitCode::SUCCESS { 0 } else { 1 };
        std::process::exit(raw);
    }
}

/// Turns off system error and GP fault dialogs inside the Windows probe child process, so an old
/// driver crash does not hang WER or disturb the user with a dialog.
fn suppress_native_crash_dialogs() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
        };
        // SAFETY: only changes the error prompt mode of the current isolated probe child process,
        // without affecting the parent or other processes.
        unsafe {
            let _ = SetErrorMode(
                SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX,
            );
        }
    }
}

/// Runs the isolated probe and publishes it immediately, keeping the existing caller semantics.
pub fn probe_local_codecs_isolated(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(probe_local_codecs_isolated_deferred(
        state_dir,
        force_reprobe,
    ))
}

/// Runs the isolated probe without publishing global state, for the Host composition root that
/// needs generation gating.
pub fn probe_local_codecs_isolated_deferred(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> DeferredCodecProbeOutcome {
    #[cfg(windows)]
    {
        let current_exe = env::current_exe().ok();
        probe_local_codecs_isolated_deferred_with_executable(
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

/// In-process policy-guarded probe by default on non-Windows platforms (still uniformly respecting
/// the ENV / CLI / user preference / circuit breaker clearing logic).
#[cfg(not(windows))]
fn probe_local_codecs_in_process_guarded(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> DeferredCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }
    let report = probe_local_codecs_with_stages(|_| {});
    let guard_state = guard_state_from_report(&report, platform_supports_hardware_codecs());
    finish_successful_outcome(report, guard_state, state_dir)
}

/// Runs the full cross-process isolated probe with an explicitly given probe child process
/// executable and arguments (shared by the Windows production path and cross-platform fault
/// simulation tests).
///
/// Closed-loop semantics:
/// 1. checks `NNDESK_DISABLE_HW_CODEC` / `--disable-hw-codec` / the user switch being off first ->
///    returns software codecs in 0ms;
/// 2. on a non-forced retest it checks `hw_codec_guard.json`: the circuit break is reused only for
///    a real native crash with a matching GPU driver fingerprint;
///    historical non-crash old records (`exit_code: null`/`0`/ordinary errors) or a changed
///    fingerprint delete the old file automatically and continue probing normally;
/// 3. launches the windowless isolated probe child process with a timeout cap: only success clears
///    the old circuit breaker and returns the measured report;
///    a real native crash persists the circuit break and sets the driver fault shield; a temporary
///    failure only sets the in-process temporary gate, never writing to disk and keeping the
///    existing valid crash record.
pub fn probe_local_codecs_isolated_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(probe_local_codecs_isolated_deferred_with_executable(
        executable,
        probe_args,
        state_dir,
        force_reprobe,
        timeout,
    ))
}

/// Lets cross-platform regression tests inject the target platform capability; production callers
/// should use the compile-time platform entry above.
/// This hidden interface lets Windows tests also prove that `platform_supported = false` returns
/// before the child process starts.
#[doc(hidden)]
pub fn probe_local_codecs_isolated_with_executable_for_platform(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
    platform_supported: bool,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(
        probe_local_codecs_isolated_deferred_with_executable_and_platform(
            executable,
            probe_args,
            state_dir,
            force_reprobe,
            timeout,
            platform_supported,
        ),
    )
}

/// Explicit executable probe implementation that can publish later, using the current compile
/// target's platform capability by default.
fn probe_local_codecs_isolated_deferred_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> DeferredCodecProbeOutcome {
    probe_local_codecs_isolated_deferred_with_executable_and_platform(
        executable,
        probe_args,
        state_dir,
        force_reprobe,
        timeout,
        platform_supports_hardware_codecs(),
    )
}

/// Probe implementation with explicit platform capability; the short-circuit decision must come
/// before fingerprint reading, circuit breaker file access and child process creation.
fn probe_local_codecs_isolated_deferred_with_executable_and_platform(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
    platform_supported: bool,
) -> DeferredCodecProbeOutcome {
    if let Some(early) =
        evaluate_policy_short_circuit_for_platform(state_dir, force_reprobe, platform_supported)
    {
        return early;
    }

    let current_fp = current_gpu_driver_fingerprint();
    // Before a forced retest the existing valid crash circuit breaker record is snapshotted first;
    // the file is never deleted before the replacement probe succeeds, and protection is kept as-is
    // on temporary failure.
    // Also keeps a valid circuit breaker record already in effect in process that may not be on
    // disk because persistence failed.
    let prior_valid_crash_guard = if force_reprobe {
        let in_memory_prior = in_memory_driver_fault_record()
            .filter(|saved| should_reuse_driver_fault_record(saved, &current_fp));
        let disk_prior = match state_dir.and_then(load_driver_fault_record) {
            Some(saved) if should_reuse_driver_fault_record(&saved, &current_fp) => Some(saved),
            Some(_) => {
                if let Some(dir) = state_dir {
                    clear_driver_fault_record(dir);
                }
                None
            }
            None => None,
        };
        in_memory_prior.or(disk_prior)
    } else {
        None
    };

    // Prevents mistakenly launching a nested child process inside the probe child process, which
    // would recurse forever.
    if env::var_os(CODEC_PROBE_CHILD_ENV_VAR).is_some() {
        let report = probe_local_codecs_with_stages(|_| {});
        let guard_state = guard_state_from_report(&report, platform_supported);
        return finish_outcome(report, guard_state, false);
    }

    let probe_result = match executable {
        Some(exe) => run_probe_subprocess(exe, probe_args, timeout),
        None => Err(SubprocessProbeFailure {
            exit_code: None,
            stage: "resolve_probe_executable".to_owned(),
            reason: "Cannot locate the current executable path to start the isolated probe"
                .to_owned(),
        }),
    };

    match probe_result {
        Ok(report) => {
            let guard_state = guard_state_from_report(&report, platform_supported);
            info!(
                hw_encoder = report.has_hardware_encoder(),
                hw_decoder = report.has_hardware_decoder(),
                "跨进程硬件编解码隔离探针完成"
            );
            finish_successful_outcome(report, guard_state, state_dir)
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
                if let Some(dir) = state_dir
                    && let Err(err) = save_driver_fault_record(dir, &fault)
                {
                    warn!("持久化显卡驱动异常熔断记录失败：{err}");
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
                let guard_state = HardwareCodecGuardState::ProbeUnavailable {
                    stage: failure.stage,
                    reason: failure.reason,
                };
                finish_outcome(software_only_codec_probe_report(), guard_state, false)
            }
        }
    }
}

/// Runs the short-circuit decisions for external disabling, the user switch being off and a
/// same-fingerprint historical circuit break uniformly; on a hit it returns the software codec
/// result in 0ms without starting a child process.
#[cfg(not(windows))]
fn evaluate_policy_short_circuit(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> Option<DeferredCodecProbeOutcome> {
    evaluate_policy_short_circuit_for_platform(
        state_dir,
        force_reprobe,
        platform_supports_hardware_codecs(),
    )
}

/// Short-circuit decision with explicit platform capability, keeping the production path and
/// cross-platform tests exactly consistent.
fn evaluate_policy_short_circuit_for_platform(
    state_dir: Option<&Path>,
    force_reprobe: bool,
    platform_supported: bool,
) -> Option<DeferredCodecProbeOutcome> {
    if let Some(outcome) = try_short_circuit_isolated_probe_for_platform(
        is_hardware_codec_disabled_by_env(),
        is_hardware_codec_disabled_by_cli(),
        is_hardware_codec_user_enabled(),
        platform_supported,
    ) {
        return Some(DeferredCodecProbeOutcome::new(outcome));
    }

    if !force_reprobe {
        let current_fp = current_gpu_driver_fingerprint();
        let mut disk_record_present = false;
        if let Some(dir) = state_dir
            && let Some(saved) = load_driver_fault_record(dir)
        {
            disk_record_present = true;
            if should_reuse_driver_fault_record(&saved, &current_fp) {
                warn!(
                    exit_code = ?saved.exit_code_hex,
                    stage = %saved.stage,
                    "命中同版本显卡驱动真实崩溃熔断记录，跳过硬件探测并安全使用 OpenH264 软件编解码"
                );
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
        }
        // When the disk has no record (such as after a past persistence failure) the valid
        // in-process native crash circuit break is still reused, so an ordinary retest cannot
        // bypass real crash protection.
        if !disk_record_present
            && let Some(saved) = in_memory_driver_fault_record()
            && should_reuse_driver_fault_record(&saved, &current_fp)
        {
            warn!(
                exit_code = ?saved.exit_code_hex,
                stage = %saved.stage,
                "命中进程内同版本显卡驱动真实崩溃熔断记录，跳过硬件探测并安全使用 OpenH264 软件编解码"
            );
            return Some(finish_outcome(
                software_only_codec_probe_report(),
                HardwareCodecGuardState::TrippedByDriverFault(saved),
                false,
            ));
        }
    }

    None
}

/// Derives the shield runtime state from the report the probe returned and the explicit platform
/// capability, keeping the real path and injected tests consistent.
fn guard_state_from_report(
    report: &CodecProbeReport,
    platform_supported: bool,
) -> HardwareCodecGuardState {
    if !platform_supported {
        return HardwareCodecGuardState::PlatformUnsupported;
    }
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

/// Maximum grace for waiting for the stdout/stderr pipes to drain after the probe child process
/// exits or is killed, so descendant processes
/// that inherited the pipe write handles cannot block the parent forever.
const PROBE_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// Starts background pipe reader threads that send their results back through a channel, so the
/// parent can give up safely after a bounded wait times out.
fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Collects pipe content before a unified deadline; on timeout or disconnect it returns an empty
/// buffer without blocking, keeping the stage information already read.
fn recv_pipe_until(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Vec<u8> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Vec::new();
    }
    rx.recv_timeout(remaining).unwrap_or_default()
}

#[cfg(windows)]
mod probe_child_job {
    use std::{mem::size_of, os::windows::io::AsRawHandle, process::Child};

    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
        },
        core::PCWSTR,
    };

    /// Binds the isolated probe child process to a Job Object that terminates the whole tree
    /// automatically when the handle closes, so descendant processes cannot leak pipe write ends.
    ///
    /// Uses the typed ABI of the `windows` crate and exclusive `Option<HANDLE>` handles, bringing
    /// struct layout,
    /// API errors and handle lifetimes under explicit type constraints, avoiding hand-written ABI
    /// and raw handle ownership drift.
    pub(super) struct ProbeChildJob {
        handle: Option<HANDLE>,
    }

    impl ProbeChildJob {
        /// Tries to create a Job Object and bind the just started child process; if any step fails
        /// it degrades safely to terminating only the direct child.
        pub(super) fn attach(child: &Child) -> Self {
            // SAFETY: creates an anonymous Job Object with null security attributes and a null
            // name; the returned HANDLE is owned exclusively by this guard.
            let Ok(raw) = (unsafe { CreateJobObjectW(None, PCWSTR::null()) }) else {
                return Self { handle: None };
            };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the typed struct and its exact size come from the windows crate, and the
            // pointer is valid during the synchronous call.
            let configured = unsafe {
                SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            let assigned = configured.is_ok()
                && unsafe {
                    // SAFETY: the child process handle is still held by `Child`, only borrowed for
                    // this synchronous bind call.
                    AssignProcessToJobObject(raw, HANDLE(child.as_raw_handle()))
                }
                .is_ok();
            if !assigned {
                // SAFETY: the bind did not succeed, so it closes the Job Object handle this guard
                // has not yet taken over.
                unsafe {
                    let _ = CloseHandle(raw);
                }
                return Self { handle: None };
            }
            Self { handle: Some(raw) }
        }

        /// On the timeout path it immediately terminates the whole process tree inside the Job
        /// Object, after which the caller reaps the direct child.
        pub(super) fn terminate(&self) {
            if let Some(handle) = self.handle {
                // SAFETY: the handle is owned exclusively by this instance and not yet closed, and
                // TerminateJobObject only acts on that job tree.
                unsafe {
                    let _ = TerminateJobObject(handle, 1);
                }
            }
        }
    }

    impl Drop for ProbeChildJob {
        /// Closes the Job Object handle; with KILL_ON_JOB_CLOSE configured this also clears
        /// leftover descendant processes as a fallback.
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: `take` ensures the handle is closed only once, and never closes the
                // `Child`'s own process handle.
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }
    }
}

#[cfg(windows)]
use probe_child_job::ProbeChildJob;

#[cfg(not(windows))]
struct ProbeChildJob;

#[cfg(not(windows))]
impl ProbeChildJob {
    /// Non-Windows platforms have no Job Object tree kill, so it returns an empty guard and relies
    /// on the bounded pipe drain as the fallback.
    fn attach(_child: &std::process::Child) -> Self {
        Self
    }

    /// Non-Windows platforms only terminate the direct child, and descendants are detached by the
    /// bounded pipe wait timing out.
    fn terminate(&self) {}
}

/// Starts the isolated probe child process, drains the stdout/stderr pipes in parallel against
/// deadlock, terminates the process tree on timeout and reaps the pipes within a bounded grace.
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
        reason: format!("Failed to start the hardware codec probe child process: {err}"),
    })?;
    let child_job = ProbeChildJob::attach(&child);

    let stdout_rx = spawn_pipe_reader(child.stdout.take());
    let stderr_rx = spawn_pipe_reader(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    child_job.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                child_job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // On Windows the Job handle is closed first (KILL_ON_JOB_CLOSE cleans up any leftover
    // descendants), then the pipes are collected within one short grace, avoiding waiting forever;
    // non-Windows has no Job handle, so the empty guard needs no early drop.
    #[cfg(windows)]
    drop(child_job);
    let drain_deadline = Instant::now() + PROBE_PIPE_DRAIN_GRACE;
    let stdout_bytes = recv_pipe_until(&stdout_rx, drain_deadline);
    let stderr_bytes = recv_pipe_until(&stderr_rx, drain_deadline);
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    let last_stage = parse_last_probe_stage(&stderr_text);

    let Some(status) = status else {
        return Err(SubprocessProbeFailure {
            exit_code: None,
            stage: last_stage,
            reason: format!(
                "Hardware codec detection did not respond within {}s (suspected driver initialization timeout)",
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
                raw.or_else(|| status.signal().map(|signal| -signal))
            }
            #[cfg(not(unix))]
            {
                raw
            }
        };
        let detail = code.map_or_else(
            || "The process was terminated abnormally by a signal".to_owned(),
            describe_probe_exit_code,
        );
        return Err(SubprocessProbeFailure {
            exit_code: code,
            stage: last_stage,
            reason: format!("Hardware codec detection exited abnormally: {detail}"),
        });
    }

    serde_json::from_slice::<CodecProbeReport>(&stdout_bytes).map_err(|err| {
        SubprocessProbeFailure {
            exit_code: status.code(),
            stage: last_stage,
            reason: format!("Failed to parse the hardware codec detection result: {err}"),
        }
    })
}
