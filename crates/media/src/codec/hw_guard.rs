//! Global hardware codec policy gate, automatic persisted circuit breaking on GPU driver faults,
//! and a self-healing engine based on GPU fingerprints that load no drivers.
//!
//! Design and constraints:
//! - on Windows third-party GPU drivers (such as old AMD `amdxc64.dll` / `amdh265enc64.dll`, or
//!   D3D11/MFT drivers disturbed by
//!   virtual display adapters) may raise native SEH hardware exceptions (such as `0xC0000094`
//!   integer divide by zero, `0xC0000005` access violation),
//!   which Rust `Result` / `catch_unwind` cannot intercept; once triggered in the main process or
//!   system service they cause a crash at startup or a service crash loop;
//! - this module is the single in-process policy source of truth, deciding uniformly between the
//!   environment variable (`NNDESK_DISABLE_HW_CODEC`), the CLI argument
//!   (`--disable-hw-codec`), the user's persisted switch and the driver fault circuit breaker
//!   state, applied at once to `probe_local_codecs`,
//!   `EncoderFactory::create` and `DecoderFactory::create`, preventing the secondary crash of "no
//!   crash at startup, crash on connect";
//! - the circuit breaker record is bound to a GPU driver version fingerprint extracted from the
//!   registry read-only (zero D3D11/DXGI/driver DLL loading): the same driver does not step on the
//!   same mine again,
//!   and when the user updates the GPU driver and the fingerprint changes it expires automatically
//!   and is probed again safely.
//!
//! @author kongweiguang

#[path = "hw_guard_store.rs"]
mod store;

pub use store::{
    clear_driver_fault_record, driver_fault_guard_path, load_driver_fault_record,
    save_driver_fault_record,
};

use std::{
    env,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// Environment variable name that explicitly disables all hardware codec probing and creation
/// (effective when the value is `1`/`true`/`yes`/`on`).
pub const DISABLE_HW_CODEC_ENV_VAR: &str = "NNDESK_DISABLE_HW_CODEC";

/// File name of the GPU driver fault circuit breaker persisted in the data root.
pub const HW_CODEC_GUARD_FILENAME: &str = "hw_codec_guard.json";

/// Compares OS names at compile time, so the `const fn` does not depend on the not yet stable `str`
/// const equality comparison.
/// Only used for platform capability decisions, with no runtime I/O.
const fn os_name_eq(actual: &str, expected: &str) -> bool {
    let actual = actual.as_bytes();
    let expected = expected.as_bytes();
    if actual.len() != expected.len() {
        return false;
    }
    let mut index = 0;
    while index < actual.len() {
        if actual[index] != expected[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// Returns whether the given OS already has a callable GPU hardware codec backend.
/// Linux currently only provides OpenH264 software codecs, and VA-API/NVENC/NVDEC are not
/// implemented yet, so it must explicitly return `false`.
pub const fn platform_supports_hardware_codecs_for_os(target_os: &str) -> bool {
    os_name_eq(target_os, "windows") || os_name_eq(target_os, "macos")
}

/// Returns whether the current compile target supports GPU hardware codec probing and creation.
pub const fn platform_supports_hardware_codecs() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// Records a GPU driver fault (crash or timeout) caught by an isolated probe, used to avoid
/// repeating it and to self-heal on driver upgrades.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HardwareCodecFaultRecord {
    /// Raw exit code of the probe child process (`None` when killed on timeout or unavailable).
    pub exit_code: Option<i32>,
    /// Normalized hex exception code display (such as `0xC0000094`), for troubleshooting.
    pub exit_code_hex: Option<String>,
    /// The last probe stage the child process reported before crashing (such as
    /// `mf_hevc_encoder_format`).
    pub stage: String,
    /// Concise failure reason summary for logs and the settings page.
    pub reason: String,
    /// The local GPU driver version fingerprint when the fault was triggered; when a driver update
    /// changes the fingerprint the circuit breaker is lifted automatically.
    pub gpu_fingerprint: String,
    /// Unix timestamp in seconds when the record was produced.
    pub recorded_at_unix: u64,
}

/// Classification of the current runtime state of local hardware codec acceleration, so the desktop
/// app and system service can honestly show the state and recovery actions in the UI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HardwareCodecGuardState {
    /// Hardware codec acceleration is active and usable.
    Active { hw_encoder: bool, hw_decoder: bool },
    /// Hardware codecs are allowed but no usable hardware codec was detected on this machine, so
    /// software codecs are used automatically.
    SoftwareOnlyNoHardware,
    /// The current OS has no GPU hardware codec backend implemented yet; this is not "no GPU
    /// detected" or a driver fault.
    PlatformUnsupported,
    /// Hardware codecs are forcibly disabled through the `NNDESK_DISABLE_HW_CODEC` environment
    /// variable.
    DisabledByEnv,
    /// Hardware codecs are forcibly disabled through the `--disable-hw-codec` command-line
    /// argument.
    DisabledByCli,
    /// Disabled through the startup config or an external management policy, which must be shown
    /// separately from Env/Cli.
    DisabledByPolicy,
    /// The user turned off hardware codec acceleration in settings.
    DisabledByUser,
    /// An isolated probe caught a GPU driver fault, so the circuit breaker tripped automatically
    /// and degraded to OpenH264 software codecs.
    TrippedByDriverFault(HardwareCodecFaultRecord),
    /// This isolated probe did not reach a verdict because of temporary factors such as a timeout,
    /// a failed child process start or an output parsing error,
    /// so it degrades to software codecs only temporarily within the current process, without
    /// writing to disk, and retests automatically on next startup.
    ProbeUnavailable { stage: String, reason: String },
}

impl HardwareCodecGuardState {
    /// Returns whether this is the automatic protective degradation state triggered by a GPU driver
    /// fault.
    pub fn is_driver_fault_tripped(&self) -> bool {
        matches!(self, Self::TrippedByDriverFault(_))
    }

    /// Returns whether this is the in-process temporary probe-incomplete degradation state.
    pub fn is_probe_unavailable(&self) -> bool {
        matches!(self, Self::ProbeUnavailable { .. })
    }

    /// If currently in the automatic driver fault circuit breaker state, returns the fault detail
    /// record.
    pub fn fault_record(&self) -> Option<&HardwareCodecFaultRecord> {
        match self {
            Self::TrippedByDriverFault(record) => Some(record),
            _ => None,
        }
    }

    /// Returns whether disabling is locked externally by startup arguments or the environment
    /// variable (the settings page switch is then greyed out read-only, avoiding confusion).
    pub fn is_externally_forced_disabled(&self) -> bool {
        matches!(
            self,
            Self::DisabledByEnv | Self::DisabledByCli | Self::DisabledByPolicy
        )
    }
}

/// Pure function resolving the effective shield state by the unified priority, so the other
/// platform branches can be tested exhaustively on any development host.
/// Explicit policies such as `DisabledByPolicy` can also be carried by the underlying snapshot;
/// platform lack of support must never override Env/Cli/Policy/User disabling.
pub fn resolve_effective_guard_state(
    env_disabled: bool,
    cli_disabled: bool,
    user_enabled: bool,
    platform_supported: bool,
    underlying: impl std::borrow::Borrow<HardwareCodecGuardState>,
) -> HardwareCodecGuardState {
    let underlying = underlying.borrow();
    if env_disabled || matches!(underlying, HardwareCodecGuardState::DisabledByEnv) {
        return HardwareCodecGuardState::DisabledByEnv;
    }
    if cli_disabled || matches!(underlying, HardwareCodecGuardState::DisabledByCli) {
        return HardwareCodecGuardState::DisabledByCli;
    }
    if matches!(underlying, HardwareCodecGuardState::DisabledByPolicy) {
        return HardwareCodecGuardState::DisabledByPolicy;
    }
    if !user_enabled || matches!(underlying, HardwareCodecGuardState::DisabledByUser) {
        return HardwareCodecGuardState::DisabledByUser;
    }
    if !platform_supported || matches!(underlying, HardwareCodecGuardState::PlatformUnsupported) {
        return HardwareCodecGuardState::PlatformUnsupported;
    }
    underlying.clone()
}

static HW_CODEC_DISABLED_BY_CLI: AtomicBool = AtomicBool::new(false);
static HW_CODEC_USER_ENABLED: AtomicBool = AtomicBool::new(true);
static HW_CODEC_DRIVER_FAULT_TRIPPED: AtomicBool = AtomicBool::new(false);
static HW_CODEC_PROBE_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
static UNDERLYING_GUARD_STATE: OnceLock<Mutex<HardwareCodecGuardState>> = OnceLock::new();

/// Accesses the process-wide underlying probe/fault state slot (excluding policy overrides such as
/// the environment, CLI and user switch).
fn guard_state_slot() -> &'static Mutex<HardwareCodecGuardState> {
    UNDERLYING_GUARD_STATE
        .get_or_init(|| Mutex::new(HardwareCodecGuardState::SoftwareOnlyNoHardware))
}

/// Writes the underlying probe/fault state atomically and syncs the matching gate flags, so
/// underlying diagnostics are not lost when policy overrides switch.
fn set_underlying_guard_state(state: HardwareCodecGuardState) {
    let (fault_tripped, probe_unavailable) = match &state {
        HardwareCodecGuardState::TrippedByDriverFault(_) => (true, false),
        HardwareCodecGuardState::ProbeUnavailable { .. } => (false, true),
        _ => (false, false),
    };
    HW_CODEC_DRIVER_FAULT_TRIPPED.store(fault_tripped, Ordering::SeqCst);
    HW_CODEC_PROBE_UNAVAILABLE.store(probe_unavailable, Ordering::SeqCst);
    *guard_state_slot().lock().unwrap_or_else(|p| p.into_inner()) = state;
}

/// Pure function parsing a boolean environment variable value (`1`/`true`/`yes`/`on` mean disabling
/// is on).
pub fn parse_truthy_env_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Returns whether the current process forcibly disables hardware codecs through the
/// `NNDESK_DISABLE_HW_CODEC` environment variable.
pub fn is_hardware_codec_disabled_by_env() -> bool {
    env::var(DISABLE_HW_CODEC_ENV_VAR)
        .ok()
        .is_some_and(|raw| parse_truthy_env_flag(&raw))
}

/// Sets the command-line `--disable-hw-codec` forced disable flag (written right before the startup
/// entry returns early or right after argument parsing).
/// Design constraint: policy overrides only update a separate flag and never overwrite the
/// underlying probe/fault slot, so the real diagnosis can still be shown after recovery.
pub fn set_hardware_codec_disabled_by_cli(disabled: bool) {
    HW_CODEC_DISABLED_BY_CLI.store(disabled, Ordering::SeqCst);
}

/// Returns whether the current process forcibly disables hardware codecs through the command-line
/// `--disable-hw-codec`.
pub fn is_hardware_codec_disabled_by_cli() -> bool {
    HW_CODEC_DISABLED_BY_CLI.load(Ordering::SeqCst)
}

/// Updates the user's persisted "hardware codec acceleration" switch state, taking effect
/// immediately for later codec probing and factory creation.
/// Design constraint: the user policy override is separate from the underlying probe/fault state,
/// so turning it back on immediately restores the original ProbeUnavailable diagnosis.
pub fn set_hardware_codec_user_enabled(enabled: bool) {
    HW_CODEC_USER_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Returns the user's current "hardware codec acceleration" switch preference (default `true`).
pub fn is_hardware_codec_user_enabled() -> bool {
    HW_CODEC_USER_ENABLED.load(Ordering::SeqCst)
}

/// Updates the in-process automatic GPU driver fault circuit breaker state; passing `None` lifts
/// the circuit breaker and also clears the temporary probe failure gate.
pub fn set_hardware_codec_driver_fault(record: Option<HardwareCodecFaultRecord>) {
    match record {
        Some(fault) => {
            set_underlying_guard_state(HardwareCodecGuardState::TrippedByDriverFault(fault));
        }
        None => {
            HW_CODEC_DRIVER_FAULT_TRIPPED.store(false, Ordering::SeqCst);
            HW_CODEC_PROBE_UNAVAILABLE.store(false, Ordering::SeqCst);
            let mut slot = guard_state_slot().lock().unwrap_or_else(|p| p.into_inner());
            if matches!(
                *slot,
                HardwareCodecGuardState::TrippedByDriverFault(_)
                    | HardwareCodecGuardState::ProbeUnavailable { .. }
            ) {
                *slot = HardwareCodecGuardState::SoftwareOnlyNoHardware;
            }
        }
    }
}

/// Marks the current process as temporarily disabling hardware codecs after a temporary probe
/// failure (without writing `hw_codec_guard.json`, lifted by a successful retest).
pub fn set_hardware_codec_probe_unavailable(stage: String, reason: String) {
    set_underlying_guard_state(HardwareCodecGuardState::ProbeUnavailable { stage, reason });
}

/// Clears the current process's temporary probe unavailable gate; whether hardware codecs are then
/// usable is still decided by the persisted circuit breaker and the environment/user switches.
pub fn clear_hardware_codec_probe_unavailable() {
    HW_CODEC_PROBE_UNAVAILABLE.store(false, Ordering::SeqCst);
    let mut slot = guard_state_slot().lock().unwrap_or_else(|p| p.into_inner());
    if matches!(*slot, HardwareCodecGuardState::ProbeUnavailable { .. }) {
        *slot = HardwareCodecGuardState::SoftwareOnlyNoHardware;
    }
}

/// Returns the underlying driver fault record still in the circuit breaker state in the current
/// process (so a forced retest keeps protection even when disk persistence fails).
pub(crate) fn in_memory_driver_fault_record() -> Option<HardwareCodecFaultRecord> {
    match &*guard_state_slot().lock().unwrap_or_else(|p| p.into_inner()) {
        HardwareCodecGuardState::TrippedByDriverFault(record) => Some(record.clone()),
        _ => None,
    }
}

/// Returns whether the current process is in the temporary probe unavailable gate state.
pub fn is_hardware_codec_probe_unavailable() -> bool {
    HW_CODEC_PROBE_UNAVAILABLE.load(Ordering::SeqCst)
}

/// Returns whether the current process is in the automatic GPU driver fault circuit breaker
/// protection state.
pub fn is_hardware_codec_driver_fault_tripped() -> bool {
    HW_CODEC_DRIVER_FAULT_TRIPPED.load(Ordering::SeqCst)
}

/// Process-wide policy and fault gate: only checks the environment variable, CLI, user preference,
/// driver circuit breaker and temporary probe failure.
/// Platform capability is decided separately at the probe entry and codec factory boundaries,
/// keeping it out of the pure policy and composite report logic.
pub fn is_hardware_codec_allowed() -> bool {
    !is_hardware_codec_disabled_by_env()
        && !is_hardware_codec_disabled_by_cli()
        && is_hardware_codec_user_enabled()
        && !is_hardware_codec_driver_fault_tripped()
        && !is_hardware_codec_probe_unavailable()
}

/// When the process-wide hardware codec shield forbids enabling hardware acceleration, returns a
/// clear user-facing refusal reason; returns `None` when allowed.
/// Lets the host acknowledge a remote `SetHardwareCodec(true)` honestly, instead of silently
/// falling back to software encoding while reporting success.
pub fn hardware_codec_block_reason() -> Option<String> {
    let state = current_guard_state_snapshot();
    // The policy gate and platform capability belong to different boundaries; when the platform is
    // unsupported, hardware creation must be refused honestly even if policy allows it.
    if is_hardware_codec_allowed()
        && !matches!(&state, HardwareCodecGuardState::PlatformUnsupported)
    {
        return None;
    }
    match state {
        HardwareCodecGuardState::DisabledByEnv => {
            Some("The host disabled hardware encoding through an environment variable (NNDESK_DISABLE_HW_CODEC)".to_owned())
        }
        HardwareCodecGuardState::DisabledByCli => {
            Some("The host disabled hardware encoding through a launch argument (--disable-hw-codec)".to_owned())
        }
        HardwareCodecGuardState::DisabledByPolicy => {
            Some("The host disabled hardware encoding through its launch config or an external management policy".to_owned())
        }
        HardwareCodecGuardState::DisabledByUser => {
            Some("The host turned off hardware encoding acceleration in “Settings → General”".to_owned())
        }
        HardwareCodecGuardState::PlatformUnsupported => {
            Some("The host platform does not support GPU hardware encoding yet; using OpenH264 software encoding".to_owned())
        }
        HardwareCodecGuardState::TrippedByDriverFault(fault) => {
            let code = fault
                .exit_code_hex
                .as_deref()
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            Some(format!(
                "The host graphics driver has a fault{code}; software encoding crash protection is on. Update the driver and detect again"
            ))
        }
        HardwareCodecGuardState::ProbeUnavailable { stage, reason } => Some(format!(
            "Host hardware codec detection has not finished yet ({stage}): {reason}; using software encoding for now. Click “Detect again” to retry"
        )),
        HardwareCodecGuardState::Active { .. }
        | HardwareCodecGuardState::SoftwareOnlyNoHardware => {
            Some("Hardware encoding is currently unavailable on the host; staying on software encoding".to_owned())
        }
    }
}

/// Updates the process-wide underlying probe/fault state snapshot, read directly by the desktop
/// settings page and diagnostics panel.
/// Design constraint: policy override states (environment/CLI/user disabling) are not written into
/// the underlying slot, so the real probe diagnosis is not lost after an override.
pub fn set_guard_state_snapshot(state: HardwareCodecGuardState) {
    match state {
        HardwareCodecGuardState::DisabledByEnv
        | HardwareCodecGuardState::DisabledByCli
        | HardwareCodecGuardState::DisabledByPolicy
        | HardwareCodecGuardState::DisabledByUser => {}
        underlying => set_underlying_guard_state(underlying),
    }
}

/// Reads the current process-wide hardware codec shield runtime snapshot; explicit disabling takes
/// priority over platform capability and the underlying probe/fault state.
pub fn current_guard_state_snapshot() -> HardwareCodecGuardState {
    let underlying = guard_state_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    resolve_effective_guard_state(
        is_hardware_codec_disabled_by_env(),
        is_hardware_codec_disabled_by_cli(),
        is_hardware_codec_user_enabled(),
        platform_supports_hardware_codecs(),
        underlying,
    )
}

/// Formats the raw process exit code as a standard unsigned 32-bit hex string (such as
/// `-1073741676 -> "0xC0000094"`).
pub fn format_exit_code_hex(code: i32) -> String {
    format!("0x{:08X}", code as u32)
}

/// Gives a concise readable fault label for common Windows NTSTATUS / POSIX abnormal exit codes.
pub fn describe_probe_exit_code(code: i32) -> String {
    let hex = format_exit_code_hex(code);
    match code as u32 {
        0xC000_0094 => format!("{hex} (graphics driver integer divide-by-zero exception)"),
        0xC000_0005 => format!("{hex} (graphics driver illegal memory access)"),
        0xC000_001D => format!("{hex} (illegal instruction exception)"),
        0xC000_00FD => format!("{hex} (stack overflow exception)"),
        0xC000_0409 => format!("{hex} (stack buffer security abort)"),
        _ => format!("exit code {hex}"),
    }
}

/// Returns `true` only when the child process exited through a real crash such as a native hardware
/// exception/signal;
/// timeouts without an exit code, ordinary error exit codes (0/1) and command not found (127) all
/// count as self-healing temporary probe failures.
pub fn is_genuine_native_crash_exit_code(exit_code: Option<i32>) -> bool {
    let Some(code) = exit_code else {
        return false;
    };
    if code == 0 || code == 1 {
        return false;
    }
    #[cfg(windows)]
    {
        let unsigned = code as u32;
        // Only explicit Windows native hardware/runtime exception codes are matched, so exit(-1), a
        // missing DLL, DLL initialization failure,
        // Ctrl-C or ordinary error exits are not misjudged as permanent driver crashes;
        // historically misjudged records can thus be cleaned up and self-heal under the same
        // fingerprint.
        matches!(
            unsigned,
            0xC000_0005 // STATUS_ACCESS_VIOLATION
                | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
                | 0xC000_008C
                ..=0xC000_0096 // 算术/浮点/整数除零等硬件异常区间
                | 0xC000_00FD // STATUS_STACK_OVERFLOW
                | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN / FAST_FAIL
                | 0xC000_0374 // STATUS_HEAP_CORRUPTION
                | 0x8000_0003 // STATUS_BREAKPOINT
                | 0x8000_0004 // STATUS_SINGLE_STEP
                | 0xE06D_7363 // MSVC C++ 未处理异常
        )
    }
    #[cfg(not(windows))]
    {
        // `run_probe_subprocess` encodes Unix signal termination as `-(sig as i32)`; only negative
        // values represent real native crashes,
        // and ordinary numeric exit codes (including shell-style 128+sig) are not grounds for a
        // permanent circuit break.
        code < 0
    }
}

/// Returns whether a persisted circuit breaker record comes from a real native crash (used to
/// reject old records persisted from historical timeouts/ordinary errors).
pub fn is_genuine_native_crash_record(record: &HardwareCodecFaultRecord) -> bool {
    is_genuine_native_crash_exit_code(record.exit_code)
}

/// Returns whether a persisted driver fault circuit breaker record is still valid for the current
/// GPU fingerprint:
/// the circuit break is reused only for a real native crash exit with a matching non-empty
/// fingerprint; old records from historical timeouts/zero exit codes expire and are cleaned up
/// automatically even when the fingerprint matches.
pub fn should_reuse_driver_fault_record(
    record: &HardwareCodecFaultRecord,
    current_fingerprint: &str,
) -> bool {
    if !is_genuine_native_crash_exit_code(record.exit_code) {
        return false;
    }
    let saved = record.gpu_fingerprint.trim();
    let current = current_fingerprint.trim();
    !saved.is_empty() && saved == current
}

/// Returns the current Unix timestamp in seconds (falling back safely to 0 when the system clock
/// goes backwards).
pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Scores DXGI hardware adapter candidates: strictly excludes software rasterizers, Microsoft Basic
/// Render, virtual display drivers and placeholder adapters with zero VendorId;
/// among valid real hardware GPUs it sorts by "matches the target vendor > known big three hardware
/// GPU vendors (NVIDIA/AMD/Intel) > dedicated video memory size".
///
/// Design: fixes the underlying defect where, with indirect virtual display adapters such as
/// GameViewer / Virtual Display Driver attached to the host,
/// `D3D11CreateDevice(None, HARDWARE)` or `idx = 0` wrongly picked the virtual adapter and
/// disturbed video codec initialization.
pub fn score_dxgi_hardware_adapter_candidate(
    vendor_id: u32,
    device_id: u32,
    adapter_flags: u32,
    dedicated_vram_bytes: usize,
    adapter_desc: &str,
    preferred_vendor: Option<u32>,
) -> Option<u64> {
    const DXGI_ADAPTER_FLAG_SOFTWARE_BIT: u32 = 2;
    if (adapter_flags & DXGI_ADAPTER_FLAG_SOFTWARE_BIT) != 0 {
        return None;
    }
    if vendor_id == 0
        || nndesk_domain::is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
        || nndesk_domain::classify_virtual_driver(adapter_desc, "").is_some()
    {
        return None;
    }

    let mut score = 0u64;
    if preferred_vendor == Some(vendor_id) {
        score += 1u64 << 60;
    }
    if matches!(vendor_id, 0x10DE | 0x1002 | 0x8086) {
        score += 1u64 << 56;
    }
    // Folds dedicated video memory (at MiB granularity) into the low bits, so in multi-GPU
    // environments discrete/large-memory hardware adapters are preferred.
    let vram_mib = (dedicated_vram_bytes as u64) / (1024 * 1024);
    score = score.saturating_add(vram_mib.min((1u64 << 40) - 1));
    Some(score)
}

/// Gets the local GPU driver version fingerprint without loading any GPU driver DLLs:
/// - Windows scans `DriverDesc` / `DriverVersion` / `DriverDate` under the display adapter registry
///   class key `{4d36e968-e325-11ce-bfc1-08002be10318}`
///   read-only, never loading `d3d11.dll`/`dxgi.dll`/`amdxc64.dll`;
/// - other platforms return a stable platform identifier.
pub fn current_gpu_driver_fingerprint() -> String {
    #[cfg(windows)]
    {
        read_windows_display_driver_fingerprint_from_registry()
    }
    #[cfg(not(windows))]
    {
        format!("os:{}", env::consts::OS)
    }
}

/// Builds a stable GPU driver version fingerprint by scanning the Windows registry display adapter
/// class key read-only (never touching any GPU user-mode driver DLL).
#[cfg(windows)]
fn read_windows_display_driver_fingerprint_from_registry() -> String {
    use windows::{
        Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
            RegQueryValueExW,
        },
        core::PCWSTR,
    };

    const CLASS_SUBKEY: &str =
        "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";

    fn to_wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn read_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
        let wide_name = to_wide_null(name);
        let mut reg_type = REG_SZ;
        let mut byte_len = 0u32;
        let first = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut reg_type),
                None,
                Some(&mut byte_len),
            )
        };
        if first.is_err() || !(2..=4096).contains(&byte_len) {
            return None;
        }
        let mut buf = vec![0u8; byte_len as usize];
        let second = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr()),
                Some(&mut byte_len),
            )
        };
        if second.is_err() {
            return None;
        }
        let u16_count = (byte_len as usize) / 2;
        let mut wide = Vec::with_capacity(u16_count);
        let (pairs, _) = buf[..u16_count * 2].as_chunks::<2>();
        for &chunk in pairs {
            wide.push(u16::from_le_bytes(chunk));
        }
        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let val = String::from_utf16_lossy(&wide[..end]).trim().to_owned();
        (!val.is_empty()).then_some(val)
    }

    let wide_class = to_wide_null(CLASS_SUBKEY);
    let mut root_key = HKEY::default();
    // SAFETY: only opens the standard HKLM display driver class key read-only with `KEY_READ`, with
    // `RegCloseKey` at the end.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_class.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root_key,
        )
    };
    if opened.is_err() {
        return "windows:display-registry-unavailable".to_owned();
    }

    let mut entries = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name_buf = [0u16; 64];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: enumerates subkey names and only handles 4-digit numeric instance keys (such as
        // `0000`, `0001`).
        let res = unsafe {
            RegEnumKeyExW(
                root_key,
                index,
                Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if res.is_err() {
            break;
        }
        index += 1;
        let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if sub_name.len() != 4 || !sub_name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let wide_sub = to_wide_null(&sub_name);
        let mut child_key = HKEY::default();
        // SAFETY: opens the display driver instance subkey read-only to read the
        // description/version/date, closing it immediately.
        if unsafe {
            RegOpenKeyExW(
                root_key,
                PCWSTR(wide_sub.as_ptr()),
                Some(0),
                KEY_READ,
                &mut child_key,
            )
        }
        .is_ok()
        {
            let desc = unsafe { read_reg_sz(child_key, "DriverDesc") }.unwrap_or_default();
            let ver = unsafe { read_reg_sz(child_key, "DriverVersion") }.unwrap_or_default();
            let date = unsafe { read_reg_sz(child_key, "DriverDate") }.unwrap_or_default();
            unsafe {
                let _ = RegCloseKey(child_key);
            }
            if !desc.is_empty() || !ver.is_empty() {
                entries.push(format!("{desc}@{ver}({date})"));
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(root_key);
    }

    if entries.is_empty() {
        return "windows:display-registry-empty".to_owned();
    }
    entries.sort();
    entries.dedup();
    format!("windows:{}", entries.join("|"))
}
