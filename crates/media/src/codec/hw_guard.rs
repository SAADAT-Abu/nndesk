//! 硬件编解码全局策略门控、显卡驱动异常自动熔断持久化与零驱动加载 GPU 指纹自愈引擎。
//!
//! 设计原因与约束：
//! - Windows 下第三方显卡驱动（如老版 AMD `amdxc64.dll` / `amdh265enc64.dll` 或被虚拟显示适配器干扰的
//!   D3D11/MFT 驱动）可能抛出原生 SEH 硬件异常（如 `0xC0000094` 整数除零、`0xC0000005` 访问违例），
//!   Rust `Result` / `catch_unwind` 无法拦截，一旦在主进程或系统服务内触发就会造成启动即崩或服务崩溃循环；
//! - 本模块作为进程内唯一策略事实源，统一裁决环境变量（`NNDESK_DISABLE_HW_CODEC`）、CLI 参数
//!   （`--disable-hw-codec`）、用户持久化开关与驱动异常熔断态，同时向 `probe_local_codecs`、
//!   `EncoderFactory::create` 与 `DecoderFactory::create` 生效，杜绝「启动没崩、连接再崩」的二次崩溃；
//! - 熔断记录绑定纯只读注册表提取的 GPU 驱动版本指纹（零 D3D11/DXGI/驱动 DLL 加载）：同驱动免重复踩雷，
//!   用户更新显卡驱动导致指纹变化时自动失效并重新安全探测。
//!
//! @author kongweiguang

use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// 显式禁用全部硬件编解码探测与创建的环境变量名（值为 `1`/`true`/`yes`/`on` 时生效）。
pub const DISABLE_HW_CODEC_ENV_VAR: &str = "NNDESK_DISABLE_HW_CODEC";

/// 持久化于数据根目录的显卡驱动异常熔断文件名。
pub const HW_CODEC_GUARD_FILENAME: &str = "hw_codec_guard.json";

/// 记录一次隔离探针捕获到的显卡驱动异常（崩溃或超时），用于免重蹈覆辙与驱动升级自愈。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HardwareCodecFaultRecord {
    /// 探针子进程原始退出码（超时被强杀或无法获取时为 `None`）。
    pub exit_code: Option<i32>,
    /// 标准化十六进制异常码展示（如 `0xC0000094`），便于排查定位。
    pub exit_code_hex: Option<String>,
    /// 崩溃前子进程上报的最后探测阶段（如 `mf_hevc_encoder_format`）。
    pub stage: String,
    /// 面向日志与设置页的简明中文故障原因摘要。
    pub reason: String,
    /// 触发故障时的本机 GPU 驱动版本指纹；驱动更新导致指纹变更时自动解除熔断。
    pub gpu_fingerprint: String,
    /// 记录生成的 Unix 秒级时间戳。
    pub recorded_at_unix: u64,
}

/// 本机硬件编解码加速当前的运行态分类，供桌面端与系统服务向 UI 诚实呈现状态与恢复动作。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HardwareCodecGuardState {
    /// 硬件编解码加速处于活跃可用状态。
    Active { hw_encoder: bool, hw_decoder: bool },
    /// 允许硬件编解码但本机未探测到可用硬件编解码器，自动使用软件编解码。
    SoftwareOnlyNoHardware,
    /// 通过环境变量 `NNDESK_DISABLE_HW_CODEC` 强制禁用硬件编解码。
    DisabledByEnv,
    /// 通过命令行参数 `--disable-hw-codec` 强制禁用硬件编解码。
    DisabledByCli,
    /// 用户在设置中主动关闭硬件编解码加速。
    DisabledByUser,
    /// 隔离探针捕获显卡驱动异常，已自动熔断降级至 OpenH264 软件编解码。
    TrippedByDriverFault(HardwareCodecFaultRecord),
    /// 隔离探针本次因超时、子进程启动失败或输出解析异常等临时因素未完成判定，
    /// 仅在当前进程内临时降级至软件编解码，不落盘、下次启动自动重测。
    ProbeUnavailable { stage: String, reason: String },
}

impl HardwareCodecGuardState {
    /// 返回是否因显卡驱动异常触发的自动保护降级态。
    pub fn is_driver_fault_tripped(&self) -> bool {
        matches!(self, Self::TrippedByDriverFault(_))
    }

    /// 返回是否处于进程内临时探测未完成降级态。
    pub fn is_probe_unavailable(&self) -> bool {
        matches!(self, Self::ProbeUnavailable { .. })
    }

    /// 若当前处于驱动异常自动熔断态，返回故障详情记录。
    pub fn fault_record(&self) -> Option<&HardwareCodecFaultRecord> {
        match self {
            Self::TrippedByDriverFault(record) => Some(record),
            _ => None,
        }
    }

    /// 返回是否被启动参数或环境变量外部锁定为禁用（此时设置页开关置灰只读，避免误导）。
    pub fn is_externally_forced_disabled(&self) -> bool {
        matches!(self, Self::DisabledByEnv | Self::DisabledByCli)
    }
}

static HW_CODEC_DISABLED_BY_CLI: AtomicBool = AtomicBool::new(false);
static HW_CODEC_USER_ENABLED: AtomicBool = AtomicBool::new(true);
static HW_CODEC_DRIVER_FAULT_TRIPPED: AtomicBool = AtomicBool::new(false);
static HW_CODEC_PROBE_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
static UNDERLYING_GUARD_STATE: OnceLock<Mutex<HardwareCodecGuardState>> = OnceLock::new();

/// 访问进程级底层探测/故障状态槽（不包含环境、CLI 与用户开关等策略覆盖）。
fn guard_state_slot() -> &'static Mutex<HardwareCodecGuardState> {
    UNDERLYING_GUARD_STATE
        .get_or_init(|| Mutex::new(HardwareCodecGuardState::SoftwareOnlyNoHardware))
}

/// 原子写入底层探测/故障状态并同步对应门控标志，确保策略覆盖切换时底层诊断不丢失。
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

/// 纯函数解析布尔型环境变量值（`1`/`true`/`yes`/`on` 视为开启禁用）。
pub fn parse_truthy_env_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// 判断当前进程是否通过 `NNDESK_DISABLE_HW_CODEC` 环境变量强制禁用硬件编解码。
pub fn is_hardware_codec_disabled_by_env() -> bool {
    env::var(DISABLE_HW_CODEC_ENV_VAR)
        .ok()
        .is_some_and(|raw| parse_truthy_env_flag(&raw))
}

/// 设置命令行 `--disable-hw-codec` 强制禁用标记（启动入口早退前或参数解析后立即写入）。
/// 设计约束：策略覆盖只更新独立标志位，绝不覆盖底层探测/故障槽，恢复后仍可呈现真实诊断。
pub fn set_hardware_codec_disabled_by_cli(disabled: bool) {
    HW_CODEC_DISABLED_BY_CLI.store(disabled, Ordering::SeqCst);
}

/// 返回当前进程是否由命令行 `--disable-hw-codec` 强制禁用硬件编解码。
pub fn is_hardware_codec_disabled_by_cli() -> bool {
    HW_CODEC_DISABLED_BY_CLI.load(Ordering::SeqCst)
}

/// 更新用户持久化的「硬件编解码加速」开关状态，即时对后续编解码探测与工厂创建生效。
/// 设计约束：用户策略覆盖与底层探测/故障态分离，重新开启后可立即恢复原有 ProbeUnavailable 诊断。
pub fn set_hardware_codec_user_enabled(enabled: bool) {
    HW_CODEC_USER_ENABLED.store(enabled, Ordering::SeqCst);
}

/// 返回当前用户偏好的「硬件编解码加速」开关值（默认为 `true`）。
pub fn is_hardware_codec_user_enabled() -> bool {
    HW_CODEC_USER_ENABLED.load(Ordering::SeqCst)
}

/// 更新进程内显卡驱动异常自动熔断状态；传入 `None` 表示解除熔断并同步清除临时探测失败门控。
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

/// 标记当前进程因临时探测失败而暂时禁用硬件编解码（不写 `hw_codec_guard.json`，成功重测即解除）。
pub fn set_hardware_codec_probe_unavailable(stage: String, reason: String) {
    set_underlying_guard_state(HardwareCodecGuardState::ProbeUnavailable { stage, reason });
}

/// 清除当前进程的临时探测不可用门控；后续硬件编解码是否可用仍由持久熔断与环境/用户开关决定。
pub fn clear_hardware_codec_probe_unavailable() {
    HW_CODEC_PROBE_UNAVAILABLE.store(false, Ordering::SeqCst);
    let mut slot = guard_state_slot().lock().unwrap_or_else(|p| p.into_inner());
    if matches!(*slot, HardwareCodecGuardState::ProbeUnavailable { .. }) {
        *slot = HardwareCodecGuardState::SoftwareOnlyNoHardware;
    }
}

/// 返回当前进程内仍处于熔断态的底层驱动异常记录（供强制重测在磁盘持久化失败时仍保留保护）。
pub(crate) fn in_memory_driver_fault_record() -> Option<HardwareCodecFaultRecord> {
    match &*guard_state_slot().lock().unwrap_or_else(|p| p.into_inner()) {
        HardwareCodecGuardState::TrippedByDriverFault(record) => Some(record.clone()),
        _ => None,
    }
}

/// 返回当前进程是否处于临时探测不可用门控态。
pub fn is_hardware_codec_probe_unavailable() -> bool {
    HW_CODEC_PROBE_UNAVAILABLE.load(Ordering::SeqCst)
}

/// 返回当前进程是否处于显卡驱动异常自动熔断保护态。
pub fn is_hardware_codec_driver_fault_tripped() -> bool {
    HW_CODEC_DRIVER_FAULT_TRIPPED.load(Ordering::SeqCst)
}

/// 进程级统一门控：仅当环境变量、CLI、用户偏好、驱动熔断与临时探测失败门控均放行时才允许接触硬件编解码驱动。
pub fn is_hardware_codec_allowed() -> bool {
    !is_hardware_codec_disabled_by_env()
        && !is_hardware_codec_disabled_by_cli()
        && is_hardware_codec_user_enabled()
        && !is_hardware_codec_driver_fault_tripped()
        && !is_hardware_codec_probe_unavailable()
}

/// 当进程级硬件编解码护盾禁止启用硬件加速时，返回面向用户的清晰中文拒绝原因；放行时返回 `None`。
/// 供被控端处理远端 `SetHardwareCodec(true)` 时诚实回执，避免底层强落软编却假回报成功。
pub fn hardware_codec_block_reason() -> Option<String> {
    if is_hardware_codec_allowed() {
        return None;
    }
    match current_guard_state_snapshot() {
        HardwareCodecGuardState::DisabledByEnv => {
            Some("被控端已通过环境变量（NNDESK_DISABLE_HW_CODEC）禁用硬件编解码".to_owned())
        }
        HardwareCodecGuardState::DisabledByCli => {
            Some("被控端已通过启动参数（--disable-hw-codec）禁用硬件编解码".to_owned())
        }
        HardwareCodecGuardState::DisabledByUser => {
            Some("被控端已在「设置 → 常规」关闭硬件编解码加速".to_owned())
        }
        HardwareCodecGuardState::TrippedByDriverFault(fault) => {
            let code = fault
                .exit_code_hex
                .as_deref()
                .map(|c| format!("（{c}）"))
                .unwrap_or_default();
            Some(format!(
                "被控端显卡驱动异常{code}，已启用软件编解码防崩溃保护，请更新驱动后重新检测"
            ))
        }
        HardwareCodecGuardState::ProbeUnavailable { stage, reason } => Some(format!(
            "被控端硬件编解码探测暂时未完成（{stage}）：{reason}，已临时使用软件编解码，请点击「重新检测」重试"
        )),
        HardwareCodecGuardState::Active { .. }
        | HardwareCodecGuardState::SoftwareOnlyNoHardware => {
            Some("被控端当前硬件编解码不可用，已保持软件编解码".to_owned())
        }
    }
}

/// 更新进程级底层探测/故障状态快照，供桌面端设置页与诊断面板直接读取。
/// 设计约束：策略覆盖态（环境/CLI/用户禁用）不写入底层槽，避免覆盖后丢失真实探测诊断。
pub fn set_guard_state_snapshot(state: HardwareCodecGuardState) {
    match state {
        HardwareCodecGuardState::DisabledByEnv
        | HardwareCodecGuardState::DisabledByCli
        | HardwareCodecGuardState::DisabledByUser => {}
        underlying => set_underlying_guard_state(underlying),
    }
}

/// 读取当前进程级硬件编解码护盾运行态快照（按环境变量/CLI/用户策略覆盖优先于底层探测/故障态实时派生）。
pub fn current_guard_state_snapshot() -> HardwareCodecGuardState {
    if is_hardware_codec_disabled_by_env() {
        return HardwareCodecGuardState::DisabledByEnv;
    }
    if is_hardware_codec_disabled_by_cli() {
        return HardwareCodecGuardState::DisabledByCli;
    }
    if !is_hardware_codec_user_enabled() {
        return HardwareCodecGuardState::DisabledByUser;
    }
    guard_state_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// 将进程原始退出码格式化为标准无符号 32 位十六进制字符串（如 `-1073741676 -> "0xC0000094"`）。
pub fn format_exit_code_hex(code: i32) -> String {
    format!("0x{:08X}", code as u32)
}

/// 根据常见 Windows NTSTATUS / POSIX 异常退出码给出简明可读故障标签。
pub fn describe_probe_exit_code(code: i32) -> String {
    let hex = format_exit_code_hex(code);
    match code as u32 {
        0xC000_0094 => format!("{hex}（显卡驱动整数除零异常）"),
        0xC000_0005 => format!("{hex}（显卡驱动非法内存访问）"),
        0xC000_001D => format!("{hex}（非法指令异常）"),
        0xC000_00FD => format!("{hex}（栈溢出异常）"),
        0xC000_0409 => format!("{hex}（栈缓冲区安全中止）"),
        _ => format!("退出码 {hex}"),
    }
}

/// 计算指定数据目录下的显卡驱动异常熔断文件路径。
pub fn driver_fault_guard_path(state_dir: &Path) -> PathBuf {
    state_dir.join(HW_CODEC_GUARD_FILENAME)
}

/// 仅当子进程以原生硬件异常/信号等真实崩溃方式退出时返回 `true`；
/// 超时无退出码、普通错误退出码（0/1）与命令未找到（127）一律归为可自愈的临时探测失败。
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
        // 仅匹配明确的 Windows 原生硬件/运行时异常码，避免将 exit(-1)、缺 DLL、DLL 初始化失败、
        // Ctrl-C 或普通错误退出误判为永久驱动崩溃；历史误判记录因此可在同指纹下自动清理自愈。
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
        // `run_probe_subprocess` 将 Unix 信号终止编码为 `-(sig as i32)`；仅负值代表真实原生崩溃，
        // 普通数字退出码（含 shell 风格 128+sig）不作为永久熔断依据。
        code < 0
    }
}

/// 判断持久化熔断记录是否来自真实原生崩溃（用于拒绝历史超时/普通错误落盘的旧记录）。
pub fn is_genuine_native_crash_record(record: &HardwareCodecFaultRecord) -> bool {
    is_genuine_native_crash_exit_code(record.exit_code)
}

/// 判断已落盘的驱动异常熔断记录对当前 GPU 指纹是否仍然有效：
/// 仅真实原生崩溃退出且指纹非空一致时才复用熔断；历史超时/零退出码等旧记录即使指纹一致也自动失效并清理。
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

/// 从数据目录读取显卡驱动异常熔断记录；文件不存在或解析损坏时安全返回 `None`。
pub fn load_driver_fault_record(state_dir: &Path) -> Option<HardwareCodecFaultRecord> {
    let path = driver_fault_guard_path(state_dir);
    let raw = fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<HardwareCodecFaultRecord>(&raw) {
        Ok(record) => Some(record),
        Err(err) => {
            warn!(path = %path.display(), "解析显卡驱动熔断文件失败，忽略旧记录：{err}");
            None
        }
    }
}

/// 以同目录临时文件原子替换方式持久化显卡驱动异常熔断记录，防止异常断电留下半截 JSON。
pub fn save_driver_fault_record(
    state_dir: &Path,
    record: &HardwareCodecFaultRecord,
) -> Result<(), String> {
    let path = driver_fault_guard_path(state_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建驱动熔断目录失败：{err}"))?;
    }
    let json = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("序列化驱动熔断记录失败：{err}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &json).map_err(|err| format!("写入驱动熔断临时文件失败：{err}"))?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path)
            .map_err(|err2| format!("原子替换驱动熔断文件失败：{err} / {err2}"))?;
    }
    Ok(())
}

/// 清除数据目录中持久化的显卡驱动异常熔断记录（文件不存在时静默视为成功）。
pub fn clear_driver_fault_record(state_dir: &Path) {
    let path = driver_fault_guard_path(state_dir);
    let _ = fs::remove_file(path);
}

/// 返回当前 Unix 秒级时间戳（系统时钟回退时安全兜底为 0）。
pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 为 DXGI 硬件适配器候选打分：严格剔除软件光栅化器、Microsoft Basic Render、虚拟显示器驱动及零 VendorId 占位适配器；
/// 在有效真实硬件 GPU 中按「命中目标厂商 > 已知三大硬件 GPU 厂商（NVIDIA/AMD/Intel）> 专用显存容量」排序。
///
/// 设计原因：解决宿主机挂载 GameViewer / Virtual Display Driver 等间接虚拟显示适配器时，
/// `D3D11CreateDevice(None, HARDWARE)` 或 `idx = 0` 误选虚拟适配器进而干扰视频编解码初始化的底层缺陷。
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
    // 将专用显存（MiB 粒度）折入低位，确保多真 GPU 环境下优先选独显/大显存硬件适配器。
    let vram_mib = (dedicated_vram_bytes as u64) / (1024 * 1024);
    score = score.saturating_add(vram_mib.min((1u64 << 40) - 1));
    Some(score)
}

/// 零显卡驱动 DLL 加载地获取本机 GPU 驱动版本指纹：
/// - Windows 直接只读扫描显示适配器注册表类键 `{4d36e968-e325-11ce-bfc1-08002be10318}` 下的
///   `DriverDesc` / `DriverVersion` / `DriverDate`，绝不加载 `d3d11.dll`/`dxgi.dll`/`amdxc64.dll`；
/// - 其他平台返回稳定平台标识。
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

/// 只读扫描 Windows 注册表显示适配器类键构造稳定 GPU 驱动版本指纹（100% 不触碰任何显卡用户态驱动 DLL）。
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
    // SAFETY: 仅以 `KEY_READ` 只读打开 HKLM 标准显示驱动类键并在末尾 `RegCloseKey`。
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
        // SAFETY: 枚举子键名并仅处理 4 位数字实例键（如 `0000`、`0001`）。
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
        // SAFETY: 以只读权限打开显示驱动实例子键读取描述/版本/日期并立即关闭。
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
