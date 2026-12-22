//! Windows 虚拟显示器（MttVDD）与虚拟音频（Steam WHQL / VB-Cable）只读健康探测与受控运维模块。
//!
//! 设计原则与安全约束：
//! - **只读探测无副作用**：`probe_driver_health()` 严格基于在线 IddCx 管道/PnP 设备接口与成对虚拟声卡枚举，
//!   绝不以磁盘残留配置文件猜测虚拟屏可用性，也不把单边虚拟扬声器误报为虚拟麦克风；
//! - **跨语言安全 ACL**：为 `C:\VirtualDisplayDriver` 授权本地用户读写时统一使用内置 SID `*S-1-5-32-545`
//!   （`BUILTIN\Users`），避免中/英/日文 Windows 组名本地化差异导致授权失败；
//! - **托管标记防误删**：仅在安装时写入 `.nndesk-managed-vdd.json` 标记，卸载时严格核验该标记与合法 `oem<N>.inf`，
//!   绝不误删用户自行安装的第三方虚拟屏驱动；
//! - **受控 UAC 提权白名单**：桌面普通用户态仅允许通过 `DriverSetupAction` 枚举白名单参数
//!   （`--setup-vdd` / `--setup-steam-audio`）拉起同目录 `nndesk-host.exe`，杜绝任意命令注入；
//! - **跨平台安全编译**：非 Windows 平台返回清晰的只读平台不支持摘要，不破坏 macOS/Linux 构建与测试。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    platform::{virtual_display::OnlineIddInterfaces, win_audio_endpoint::PairedVirtualMicRoute},
};

/// VB-Audio Virtual Cable 官方安全 HTTPS 下载页面（仅用于打开浏览器引导，不在应用内下载未签名二进制）。
pub const VB_CABLE_OFFICIAL_URL: &str = "https://vb-audio.com/Cable/";

/// Virtual Display Driver (MttVDD) 官方安全 HTTPS 发布页面（无随包驱动时引导用户前往官方获取）。
pub const MTT_VDD_OFFICIAL_URL: &str =
    "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest";

/// 随管理员安装包附带的虚拟显示器驱动相对目录（`{exe_dir}\drivers\vdd`）。
pub const BUNDLED_VDD_RELATIVE_DIR: &str = "drivers/vdd";

/// MttVDD 默认配置与托管标记根目录。
pub const MTT_VDD_CONFIG_DIR: &str = r"C:\VirtualDisplayDriver";

/// MttVDD 官方 INF 定义的默认 Root 枚举硬件 ID。
pub const MTT_VDD_DEFAULT_HARDWARE_ID: &str = r"Root\MttVDD";

/// NNDesk 托管安装的虚拟显示器驱动标记文件名（用于卸载时安全识别，防止误删用户自有驱动）。
pub const NNDESK_MANAGED_VDD_MARKER_FILENAME: &str = ".nndesk-managed-vdd.json";

/// Windows 本地内置 Users 组通用 SID（跨所有系统语言一致）。
pub const BUILTIN_USERS_SID: &str = "*S-1-5-32-545";

/// 受控提权运维白名单参数：安装或修复随包虚拟显示器驱动并配置目录权限。
pub const HOST_SETUP_VDD_ARG: &str = "--setup-vdd";

/// 受控提权运维白名单参数：启用本机 Steam 官方 WHQL 虚拟音频驱动。
pub const HOST_SETUP_STEAM_AUDIO_ARG: &str = "--setup-steam-audio";

/// 受控提权运维白名单参数：安装/更新并启动 NNDesk Windows 后台系统服务。
pub const HOST_INSTALL_SERVICE_ARG: &str = "--install-service";

/// 受控提权运维白名单参数：停止并卸载 NNDesk Windows 后台系统服务。
pub const HOST_UNINSTALL_SERVICE_ARG: &str = "--uninstall-service";

/// 托管标记文件当前 schema 版本号。
pub const MANAGED_VDD_MARKER_SCHEMA_VERSION: u32 = 1;

/// 虚拟显示器驱动只读健康状态（供桌面设置页与 CLI 复用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VirtualDisplayDriverHealth {
    /// 虚拟显示器驱动已就绪并可直接控制。
    Ready { driver_name: String },
    /// 检测到虚拟显示器驱动在线，但当前进程缺少控制管道或配置目录写权限。
    PermissionRestricted { driver_name: String, detail: String },
    /// 未检测到可用的虚拟显示器驱动。
    NotInstalled,
    /// 当前操作系统不支持 Windows 虚拟显示器驱动运维。
    UnsupportedPlatform { detail: String },
}

/// 虚拟音频 / 虚拟麦克风驱动只读健康状态（供桌面设置页与 CLI 复用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VirtualAudioDriverHealth {
    /// 已检测到严格同家族成对可用的虚拟麦克风渲染端与录音端。
    Ready {
        family_name: String,
        render_device_name: String,
        capture_device_name: String,
    },
    /// 尚未启用虚拟声卡，但检测到本机 Steam 官方 WHQL 虚拟音频驱动 `.inf`，可一键启用。
    SteamDriverAvailable { inf_paths: Vec<String> },
    /// 未配置成对虚拟声卡（仅可使用扬声器语音对讲），提供官方 VB-Cable 获取链接。
    NotConfigured { download_url: String },
    /// 当前操作系统不支持 Windows 虚拟音频驱动运维。
    UnsupportedPlatform { detail: String },
}

/// 探测到的单个本机虚拟显示器驱动候选条目（供设置页「驱动」分页下拉选择与健康诊断共用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DetectedVirtualDisplayDriver {
    /// 跨持久化与底层路由通用的稳定驱动标识（如 `mtt_vdd`、`parsec_vdd`、`amyuni_usbmmidd_v2`、`gameviewer_vdd`）。
    pub id: String,
    /// 面向用户界面展示的清晰驱动名称。
    pub display_name: String,
    /// 当前是否已完全就绪可直接建屏；`false` 表示已安装但权限受限需先修复。
    pub ready: bool,
    /// 可选补充状态说明（如权限受限原因或控制方式摘要）。
    pub detail: Option<String>,
}

/// 本机虚拟外设驱动综合健康只读报告。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriverHealthReport {
    /// 虚拟显示器驱动状态。
    pub virtual_display: VirtualDisplayDriverHealth,
    /// 虚拟音频 / 虚拟麦克风驱动状态。
    pub virtual_audio: VirtualAudioDriverHealth,
    /// 同安装目录下是否携带包含 `.inf` 的随包虚拟屏驱动目录 `{exe_dir}\drivers\vdd`。
    pub bundled_vdd_available: bool,
    /// 随包虚拟屏驱动目录完整路径（若存在）。
    pub bundled_vdd_dir: Option<String>,
    /// `C:\VirtualDisplayDriver` 下是否存在 NNDesk 托管安装标记文件。
    pub managed_vdd_installed: bool,
    /// 本机探测到的全部虚拟显示器驱动候选列表（按默认优先级排序并去重，含权限受限条目）。
    #[serde(default)]
    pub available_display_drivers: Vec<DetectedVirtualDisplayDriver>,
    /// 本机探测到的全部严格同家族成对虚拟麦克风声卡列表（按家族优先级排序并去重）。
    #[serde(default)]
    pub available_audio_drivers: Vec<PairedVirtualMicRoute>,
    /// 本机是否检测到含 `SteamStreamingMicrophone.inf` 的 Steam 官方 WHQL 驱动（即使已安装其他第三方虚拟声卡也如实上报）。
    #[serde(default)]
    pub steam_audio_available: bool,
}

/// 允许通过 UAC 提权委派给 `nndesk-host.exe` 执行的受控白名单运维动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DriverSetupAction {
    /// 安装或修复随包 MttVDD 驱动并配置 `C:\VirtualDisplayDriver` 目录权限。
    SetupVdd,
    /// 通过 `newdev.dll!DiInstallDriverW` 启用本机 Steam 官方 WHQL 虚拟音频驱动。
    SetupSteamAudio,
    /// 安装或校准并启动 `NNDeskHostService` 后台系统服务（用于熄屏唤醒、锁屏与 UAC 穿透）。
    InstallHostService,
    /// 停止并卸载 `NNDeskHostService` 后台系统服务。
    UninstallHostService,
}

impl DriverSetupAction {
    /// 返回严格白名单化的 `nndesk-host.exe` 命令行参数，杜绝外部拼接任意命令。
    pub const fn cli_arg(self) -> &'static str {
        match self {
            Self::SetupVdd => HOST_SETUP_VDD_ARG,
            Self::SetupSteamAudio => HOST_SETUP_STEAM_AUDIO_ARG,
            Self::InstallHostService => HOST_INSTALL_SERVICE_ARG,
            Self::UninstallHostService => HOST_UNINSTALL_SERVICE_ARG,
        }
    }
}

/// 写入 `C:\VirtualDisplayDriver\.nndesk-managed-vdd.json` 的托管安装元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedVddMarker {
    pub schema_version: u32,
    pub source_inf_name: String,
    pub published_oem_inf: Option<String>,
    #[serde(default)]
    pub hardware_id: Option<String>,
    pub installed_at_unix_ms: i64,
}

/// 纯函数健康汇总输入快照，用于将真实系统探测与状态汇总规则解耦，便于零硬件确定性单测。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DriverHealthProbeInputs {
    /// 当前真实在线的 IddCx 驱动接口快照。
    pub online_interfaces: OnlineIddInterfaces,
    /// 通过显示适配器枚举识别到的可用虚拟屏驱动名称（若存在，向后兼容单值输入）。
    pub usable_display_driver_name: Option<String>,
    /// 通过显示适配器枚举识别到的全部可用虚拟屏驱动列表 `(stable_id, display_name)`。
    pub usable_display_drivers: Vec<(String, String)>,
    /// 当 MttVDD 管道在线时，`C:\VirtualDisplayDriver` 是否对当前普通用户可写。
    pub mtt_config_dir_writable: bool,
    /// 当前检测到的成对可用虚拟麦克风路由（若存在，向后兼容单值输入）。
    pub paired_virtual_mic: Option<PairedVirtualMicRoute>,
    /// 当前检测到的全部成对可用虚拟麦克风路由列表。
    pub available_paired_virtual_mics: Vec<PairedVirtualMicRoute>,
    /// 本机探测到的 Steam 官方 WHQL 虚拟音频 `.inf` 路径列表。
    pub steam_audio_infs: Vec<PathBuf>,
    /// 随包虚拟屏驱动目录路径（仅当目录存在且包含 `.inf` 时为 `Some`）。
    pub bundled_vdd_dir: Option<PathBuf>,
    /// 是否存在 NNDesk 托管安装的虚拟屏驱动标记。
    pub managed_vdd_installed: bool,
}

/// 纯函数：根据探测快照汇总 `DriverHealthReport`。
///
/// 规则说明：
/// - 虚拟屏：仅当存在真实可握手驱动（MttVDD 管道在线无拒访且目录可写，或 Parsec/Amyuni 在线）或已挂载可用虚拟显示适配器时报告 `Ready`；
///   无其他可用驱动且 MttVDD 管道拒访或配置目录不可写时准确报告 `PermissionRestricted`，与 `evaluate_virtual_display_capability` 保持严格一致；
///   其余情况（含仅有未接 IOCTL 的 `sudo_vda_online` 且无可用显示适配器时）报告 `NotInstalled`；
/// - 虚拟音频：存在严格成对虚拟声卡即报告 `Ready`；否则仅当本机存在含 `SteamStreamingMicrophone.inf` 的 Steam WHQL 驱动时报告 `SteamDriverAvailable`；
///   其余情况报告 `NotConfigured` 并附带安全 HTTPS `VB_CABLE_OFFICIAL_URL`。
pub fn summarize_driver_health(inputs: DriverHealthProbeInputs) -> DriverHealthReport {
    let mtt_pipe_ready = inputs.online_interfaces.mtt_vdd_pipe_online
        && !inputs.online_interfaces.mtt_vdd_pipe_access_denied;
    let mtt_pnp_ready = inputs.online_interfaces.mtt_vdd_pnp_ready
        && !inputs.online_interfaces.mtt_vdd_pipe_access_denied;
    let mtt_online = mtt_pipe_ready || mtt_pnp_ready;
    let mtt_ready = mtt_online && inputs.mtt_config_dir_writable;
    let other_connectable_label = if inputs.online_interfaces.parsec_vdd_online {
        Some("Parsec Virtual Display Adapter")
    } else if inputs.online_interfaces.amyuni_vdd_online {
        Some("Amyuni Virtual Display (usbmmidd_v2)")
    } else {
        None
    };
    let usable_adapter_name = inputs
        .usable_display_driver_name
        .filter(|s| !s.trim().is_empty());

    let virtual_display = if mtt_ready {
        VirtualDisplayDriverHealth::Ready {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
        }
    } else if let Some(label) = other_connectable_label {
        VirtualDisplayDriverHealth::Ready {
            driver_name: label.to_owned(),
        }
    } else if let Some(ref name) = usable_adapter_name {
        VirtualDisplayDriverHealth::Ready {
            driver_name: name.clone(),
        }
    } else if inputs.online_interfaces.mtt_vdd_pipe_access_denied {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: "The virtual display driver denied access. Run as administrator and fix the driver permissions".to_owned(),
        }
    } else if mtt_online && !inputs.mtt_config_dir_writable {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: format!(
                "The {MTT_VDD_CONFIG_DIR} directory is not writable. Fix the directory permissions and try again"
            ),
        }
    } else if inputs.online_interfaces.mtt_vdd_pnp_query_failed {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: "Querying the virtual display driver state failed. Check the system permissions or Device Manager".to_owned(),
        }
    } else {
        VirtualDisplayDriverHealth::NotInstalled
    };

    let mut available_display_drivers: Vec<DetectedVirtualDisplayDriver> = Vec::new();
    let mut push_display = |entry: DetectedVirtualDisplayDriver| {
        if !available_display_drivers
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&entry.id))
        {
            available_display_drivers.push(entry);
        }
    };
    if mtt_ready {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: true,
            detail: Some("Supports hot-plugging and high-refresh virtual displays".to_owned()),
        });
    } else if inputs.online_interfaces.mtt_vdd_pipe_access_denied {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some(
                "The driver denied access. Fix the permissions as administrator".to_owned(),
            ),
        });
    } else if mtt_online && !inputs.mtt_config_dir_writable {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some(format!(
                "The {MTT_VDD_CONFIG_DIR} directory is not writable. Fix the directory permissions"
            )),
        });
    } else if inputs.online_interfaces.mtt_vdd_pnp_query_failed {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some(
                "Querying the driver state failed. Check the system permissions or Device Manager"
                    .to_owned(),
            ),
        });
    }
    if inputs.online_interfaces.parsec_vdd_online {
        push_display(DetectedVirtualDisplayDriver {
            id: "parsec_vdd".to_owned(),
            display_name: "Parsec Virtual Display Adapter".to_owned(),
            ready: true,
            detail: Some("Supports hot-plugging and a keep-alive heartbeat".to_owned()),
        });
    }
    if inputs.online_interfaces.amyuni_vdd_online {
        push_display(DetectedVirtualDisplayDriver {
            id: "amyuni_usbmmidd_v2".to_owned(),
            display_name: "Amyuni Virtual Display (usbmmidd_v2)".to_owned(),
            ready: true,
            detail: Some("Supports slot-based virtual display hot-plugging".to_owned()),
        });
    }
    for (id, name) in &inputs.usable_display_drivers {
        let trimmed_name = name.trim();
        let trimmed_id = id.trim();
        if !trimmed_name.is_empty() && !trimmed_id.is_empty() {
            push_display(DetectedVirtualDisplayDriver {
                id: trimmed_id.to_owned(),
                display_name: trimmed_name.to_owned(),
                ready: true,
                detail: Some("A usable virtual display adapter is mounted".to_owned()),
            });
        }
    }
    if let Some(ref name) = usable_adapter_name {
        let inferred_id = infer_display_driver_id_from_name(name);
        push_display(DetectedVirtualDisplayDriver {
            id: inferred_id.to_owned(),
            display_name: name.clone(),
            ready: true,
            detail: Some("A usable virtual display adapter is mounted".to_owned()),
        });
    }

    let mut available_audio_drivers = inputs.available_paired_virtual_mics;
    if let Some(paired) = inputs.paired_virtual_mic {
        let exists = available_audio_drivers.iter().any(|item| {
            item.family == paired.family
                && item
                    .capture_device_id
                    .eq_ignore_ascii_case(&paired.capture_device_id)
        });
        if !exists {
            available_audio_drivers.insert(0, paired);
        }
    }
    let steam_audio_available = has_steam_microphone_inf(&inputs.steam_audio_infs);

    let virtual_audio = if let Some(paired) = available_audio_drivers.first() {
        VirtualAudioDriverHealth::Ready {
            family_name: paired.family.display_name().to_owned(),
            render_device_name: paired.render_device_name.clone(),
            capture_device_name: paired.capture_device_name.clone(),
        }
    } else if steam_audio_available {
        VirtualAudioDriverHealth::SteamDriverAvailable {
            inf_paths: inputs
                .steam_audio_infs
                .into_iter()
                .map(|p| p.display().to_string())
                .collect(),
        }
    } else {
        VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        }
    };

    let bundled_vdd_available = inputs.bundled_vdd_dir.is_some();
    let bundled_vdd_dir = inputs
        .bundled_vdd_dir
        .map(|path| path.display().to_string());

    DriverHealthReport {
        virtual_display,
        virtual_audio,
        bundled_vdd_available,
        bundled_vdd_dir,
        managed_vdd_installed: inputs.managed_vdd_installed,
        available_display_drivers,
        available_audio_drivers,
        steam_audio_available,
    }
}

/// 根据已识别的虚拟显示器驱动展示名推导稳定标识，用于兼容仅传入单值名称的探测输入。
fn infer_display_driver_id_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nndesk") {
        "nndesk_idd"
    } else if lower.contains("sudo") {
        "sudo_vda"
    } else if lower.contains("mttvdd") || lower.contains("iddsample") {
        "mtt_vdd"
    } else if lower.contains("parsec") {
        "parsec_vdd"
    } else if lower.contains("amyuni") || lower.contains("usbmmidd") {
        "amyuni_usbmmidd_v2"
    } else if lower.contains("gameviewer") || lower.contains("uu") {
        "gameviewer_vdd"
    } else if lower.contains("oray") || lower.contains("todesk") {
        "oray_vdd"
    } else {
        "third_party_vdd"
    }
}

/// 判断给定 Steam 驱动 `.inf` 列表中是否包含必需的 `SteamStreamingMicrophone.inf`。
///
/// 设计原因：该函数属于跨平台可测试的纯逻辑汇总，调用方或单元测试在非 Windows 宿主上可能传入反斜杠分隔的
/// Windows 路径；若仅依赖 `Path::file_name()` 在 Unix 上无法识别 `\` 分隔符。此处统一按 `\` 与 `/` 取末段
/// 文件名做 ASCII 大小写无关比对，保证 Windows/Linux/macOS 判定完全一致。
fn has_steam_microphone_inf(infs: &[PathBuf]) -> bool {
    infs.iter().any(|path| {
        let raw = path.to_string_lossy();
        raw.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("SteamStreamingMicrophone.inf"))
    })
}

/// 纯函数：在指定 `CommonProgramFiles` 根目录下探测可一键启用的 Steam 官方 WHQL 虚拟音频驱动 `.inf` 文件。
///
/// 路径约定（对齐 `ref/Sunshine/src/platform/windows/audio.cpp`）：
/// - `<base>\Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf`（**必需**）
/// - `<base>\Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf`（同目录存在时一并附带）
///
/// 铁律约束：必须存在 `SteamStreamingMicrophone.inf` 才视为可一键启用成对虚拟麦克风；
/// 若目录中仅有单边 `SteamStreamingSpeakers.inf` 则返回空列表，根治点启用后永远无法配对虚拟麦的按钮死循环。
pub fn find_steam_audio_driver_infs_in(common_program_files_root: &Path) -> Vec<PathBuf> {
    let driver_dir = common_program_files_root
        .join("Steam")
        .join("drivers")
        .join("Windows10")
        .join("x64");
    let mic_inf = driver_dir.join("SteamStreamingMicrophone.inf");
    if !mic_inf.is_file() {
        return Vec::new();
    }
    let mut infs = Vec::with_capacity(2);
    let speakers_inf = driver_dir.join("SteamStreamingSpeakers.inf");
    if speakers_inf.is_file() {
        infs.push(speakers_inf);
    }
    infs.push(mic_inf);
    infs
}

/// 纯函数：按顺序去重检查多个 `CommonProgramFiles` 候选根目录，返回首个包含完整 `SteamStreamingMicrophone.inf` 的驱动 `.inf` 列表。
///
/// 设计原因：兼容 64 位 Windows（`CommonProgramFiles(x86)` 与 `CommonProgramFiles`）及自定义安装环境，
/// 同时按规范化路径去重并保证不会把目录 A 的单边 Speakers 与目录 B 的 Microphone 混拼。
pub fn find_steam_audio_driver_infs_in_roots<P: AsRef<Path>>(roots: &[P]) -> Vec<PathBuf> {
    let mut seen_keys = Vec::with_capacity(roots.len());
    for root in roots {
        let root_path = root.as_ref();
        let norm_key = root_path
            .to_string_lossy()
            .trim()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        if norm_key.is_empty() || seen_keys.contains(&norm_key) {
            continue;
        }
        seen_keys.push(norm_key);
        let found = find_steam_audio_driver_infs_in(root_path);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// 只读探测本机 `CommonProgramFiles(x86)` 与 `CommonProgramFiles` 下可用的 Steam WHQL 虚拟音频 `.inf` 列表。
///
/// 铁律约束：依次去重检查 `CommonProgramFiles(x86)` 与 `CommonProgramFiles` 下的 `Steam\drivers\Windows10\x64`，
/// 且要求必须存在 `SteamStreamingMicrophone.inf`。非 Windows 平台直接返回空列表。
pub fn find_steam_audio_driver_infs() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let x86_base = std::env::var_os("CommonProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)\Common Files"));
        let native_base = std::env::var_os("CommonProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
        find_steam_audio_driver_infs_in_roots(&[x86_base, native_base])
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 纯函数：列出指定目录中所有常规 `.inf` 驱动安装文件（大小写不敏感、排序稳定，拒绝符号链接）。
pub fn find_inf_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut infs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return false;
            };
            !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
        })
        .collect();
    infs.sort();
    infs
}

/// 纯函数：判断安装完成后是否应把刚注册的 `Root\MttVDD` 停用为空闲态。
///
/// 仅在宿主机存在其它活跃物理或非 MttVDD 显示输出时返回 `true`；无头机器保留 MttVDD 启用态
/// 以防黑屏。绝不根据友好名称判定，只依赖严格硬件 ID 与虚拟驱动分类。
pub fn should_disable_idle_mtt_for_setup(
    adapters: &[crate::platform::virtual_display::DisplayAdapterInfo],
) -> bool {
    adapters.iter().any(|adapter| {
        adapter.active
            && !adapter.mirroring_driver
            && adapter.detected_virtual_driver.is_none()
            && !crate::platform::virtual_display::is_mtt_vdd_adapter_device_id(&adapter.device_id)
    })
}

/// 纯函数：在给定可执行文件目录 `exe_dir` 下查找随包虚拟屏驱动目录 `{exe_dir}/drivers/vdd`（仅当内含 `.inf` 时返回 `Some`）。
pub fn find_bundled_vdd_dir_near(exe_dir: &Path) -> Option<PathBuf> {
    let candidate = exe_dir.join("drivers").join("vdd");
    if candidate.is_dir() && !find_inf_files_in_dir(&candidate).is_empty() {
        Some(candidate)
    } else {
        None
    }
}

/// 探测当前进程可执行文件同目录下的随包虚拟屏驱动目录 `{exe_dir}\drivers\vdd`。
pub fn find_bundled_vdd_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    find_bundled_vdd_dir_near(dir)
}

/// 纯函数：从当前可执行文件路径推导同目录 `nndesk-host.exe` 完整路径（仅当目标为真实常规文件时返回 `Some`）。
pub fn resolve_host_exe_path_from(current_exe: &Path) -> Option<PathBuf> {
    let parent = current_exe.parent()?;
    let candidate = parent.join("nndesk-host.exe");
    candidate.is_file().then_some(candidate)
}

/// 纯函数：校验驱动源 `.inf` 文件名是否合法（非空、以 `.inf` 结尾、无路径分隔符或空白字符），
/// 防止空串或短串在卸载查询时误命中系统无关 `oem0.inf`。
pub fn is_valid_inf_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name || trimmed.contains("..") {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".inf") else {
        return false;
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// 纯函数：从 `pnputil /enum-drivers` 输出（兼容中英文 Windows）按**精确文件名 token** 匹配对应的 `oem<N>.inf`。
///
/// 安全约束：先校验 `source_inf_name` 为合法 `.inf` 文件名，再按词元边界精确比对，严禁宽泛子串 `contains`，
/// 防止被篡改或残缺标记误命中其他系统驱动并被强制卸载。
pub fn find_oem_inf_in_pnputil_enum(enum_output: &str, source_inf_name: &str) -> Option<String> {
    if !is_valid_inf_filename(source_inf_name) {
        return None;
    }
    let target = source_inf_name.trim();
    let mut current_oem: Option<String> = None;
    for line in enum_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_oem = None;
            continue;
        }
        if let Some(oem) = parse_published_oem_inf(trimmed) {
            current_oem = Some(oem);
            continue;
        }
        if let Some(ref oem) = current_oem {
            let exact_matched = trimmed
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ':' | '：' | ';' | ',' | '"' | '\'' | '(' | ')' | '[' | ']'
                        )
                })
                .any(|token| token.eq_ignore_ascii_case(target));
            if exact_matched {
                return Some(oem.clone());
            }
        }
    }
    None
}

/// 纯函数：校验 `oem<N>.inf` 发布驱动名称格式，防止被篡改的标记文件向 `pnputil` 注入非法参数。
pub fn is_valid_oem_inf_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("oem") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".inf") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// 纯函数：从驱动 `.inf` 文本 `[Version]` 节中解析安全单文件名 `CatalogFile=<name>.cat`。
///
/// 安全约束：剥离 `;` 行注释，拒绝路径分隔符、`..` 与非 `.cat` 后缀，防止畸形 INF 导致目录穿越。
pub fn parse_inf_catalog_filename(inf_text: &str) -> Option<String> {
    for raw_line in inf_text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("CatalogFile") {
            continue;
        }
        let candidate = value.trim().trim_matches('"');
        if candidate.is_empty()
            || candidate.contains("..")
            || candidate
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
        {
            return None;
        }
        if candidate
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && ext.eq_ignore_ascii_case("cat"))
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// 纯函数：从驱动 `.inf` 文本中解析 Root 枚举硬件 ID（如 `Root\MttVDD`）。
///
/// 设计原因：`MttVDD 26.12.3` 的 `[Standard.NTamd64]` 定义 `%DeviceName%=MyDevice_Install, Root\MttVDD`，
/// 必须先创建对应 `Root\...` PnP 设备节点再绑定 INF，仅 `pnputil /add-driver /install` 无法在全新主机创建该设备。
pub fn parse_inf_root_hardware_id(inf_text: &str) -> Option<String> {
    for raw_line in inf_text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        let Some((_, rhs)) = line.split_once('=') else {
            continue;
        };
        for field in rhs.split(',').skip(1) {
            let token = field.trim().trim_matches('"');
            if token.len() > 5
                && token[..5].eq_ignore_ascii_case("root\\")
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'_' | b'-'))
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// 纯函数：从 `pnputil /add-driver` 输出（兼容中英文 Windows 本地化文本）中提取发布的 `oem<N>.inf` 名称。
pub fn parse_published_oem_inf(pnputil_output: &str) -> Option<String> {
    for token in pnputil_output.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ':' | '：' | ';' | ',' | '"' | '\'' | '(' | ')' | '[' | ']'
            )
    }) {
        let cleaned = token.trim();
        if is_valid_oem_inf_name(cleaned) {
            return Some(cleaned.to_ascii_lowercase());
        }
    }
    None
}

/// 只读探测当前宿主机虚拟显示器与虚拟音频驱动健康状态。
///
/// 非 Windows 平台返回清晰的 `UnsupportedPlatform` 只读摘要。
pub fn probe_driver_health() -> DriverHealthReport {
    #[cfg(windows)]
    {
        use crate::platform::{
            virtual_display::rank_usable_virtual_adapters,
            virtual_display_win::{
                enumerate_host_display_adapters, is_windows_virtual_adapter_usable,
                probe_online_idd_interfaces,
            },
            win_audio_endpoint::enumerate_paired_virtual_mics,
        };

        let online_interfaces = probe_online_idd_interfaces();
        let usable_display_drivers: Vec<(String, String)> = enumerate_host_display_adapters()
            .ok()
            .map(|adapters| {
                let mut seen = Vec::new();
                for (_, adapter) in
                    rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable)
                {
                    if let Some(kind) = adapter.detected_virtual_driver {
                        let id = kind.stable_id().to_owned();
                        if !seen.iter().any(|(existing_id, _)| existing_id == &id) {
                            seen.push((id, kind.display_name().to_owned()));
                        }
                    }
                }
                seen
            })
            .unwrap_or_default();
        let usable_display_driver_name =
            usable_display_drivers.first().map(|(_, name)| name.clone());
        let mtt_config_dir_writable = if (online_interfaces.mtt_vdd_pipe_online
            && !online_interfaces.mtt_vdd_pipe_access_denied)
            || (online_interfaces.mtt_vdd_pnp_ready
                && !online_interfaces.mtt_vdd_pipe_access_denied)
        {
            crate::platform::win_mtt_settings::mtt_vdd_config_is_ready(Path::new(
                crate::platform::win_idd_mtt::MTT_VDD_DEFAULT_XML_PATH,
            ))
        } else {
            false
        };
        let available_paired_virtual_mics = enumerate_paired_virtual_mics();
        let paired_virtual_mic = available_paired_virtual_mics.first().cloned();
        let steam_audio_infs = find_steam_audio_driver_infs();
        let bundled_vdd_dir = find_bundled_vdd_dir();
        let managed_vdd_installed = Path::new(MTT_VDD_CONFIG_DIR)
            .join(NNDESK_MANAGED_VDD_MARKER_FILENAME)
            .is_file();

        summarize_driver_health(DriverHealthProbeInputs {
            online_interfaces,
            usable_display_driver_name,
            usable_display_drivers,
            mtt_config_dir_writable,
            paired_virtual_mic,
            available_paired_virtual_mics,
            steam_audio_infs,
            bundled_vdd_dir,
            managed_vdd_installed,
        })
    }
    #[cfg(not(windows))]
    {
        DriverHealthReport {
            virtual_display: VirtualDisplayDriverHealth::UnsupportedPlatform {
                detail: "This operating system does not support Windows virtual display driver management".to_owned(),
            },
            virtual_audio: VirtualAudioDriverHealth::UnsupportedPlatform {
                detail: "This operating system does not support enabling the Windows virtual audio driver automatically".to_owned(),
            },
            bundled_vdd_available: false,
            bundled_vdd_dir: None,
            managed_vdd_installed: false,
            available_display_drivers: Vec::new(),
            available_audio_drivers: Vec::new(),
            steam_audio_available: false,
        }
    }
}

/// 安装或修复随包 MttVDD 虚拟显示器驱动：
/// 1. 校验 `driver_dir` 内 `.inf` 并调用 `pnputil /add-driver <inf> /install`；
/// 2. 创建 `C:\VirtualDisplayDriver` 并使用跨语言通用内置 SID `*S-1-5-32-545` 配置本地 Users 修改权限；
/// 3. 原子写入 `.nndesk-managed-vdd.json` 托管标记，供后续卸载时安全识别。
pub fn setup_bundled_vdd_driver(driver_dir: &Path) -> Result<String, InfraError> {
    if !driver_dir.is_dir() {
        return Err(InfraError::invalid_input(
            "driver_dir",
            format!(
                "The bundled virtual display driver directory does not exist: {}",
                driver_dir.display()
            ),
        ));
    }
    let infs = find_inf_files_in_dir(driver_dir);
    let primary_inf = select_primary_vdd_inf(&infs).ok_or_else(|| {
        InfraError::invalid_input(
            "driver_dir",
            format!(
                "No .inf install file was found in the virtual display driver directory: {}",
                driver_dir.display()
            ),
        )
    })?;

    #[cfg(windows)]
    {
        win_ops::setup_bundled_vdd_driver_win(&primary_inf)
    }
    #[cfg(not(windows))]
    {
        let _ = primary_inf;
        Err(InfraError::Unsupported {
            feature: "windows_vdd_setup",
            reason: "This is not Windows, so installing the Windows virtual display driver is not supported".to_owned(),
        })
    }
}

/// 安全卸载由 NNDesk 托管安装的 MttVDD 虚拟显示器驱动。
///
/// 安全红线：仅当 `C:\VirtualDisplayDriver\.nndesk-managed-vdd.json` 标记存在时才执行卸载，
/// 若不存在标记则视为用户自行安装的第三方驱动并安全跳过，绝不误删用户环境。
pub fn uninstall_managed_vdd_driver() -> Result<String, InfraError> {
    #[cfg(windows)]
    {
        win_ops::uninstall_managed_vdd_driver_win()
    }
    #[cfg(not(windows))]
    {
        Err(InfraError::Unsupported {
            feature: "windows_vdd_uninstall",
            reason: "This is not Windows, so uninstalling the Windows virtual display driver is not supported".to_owned(),
        })
    }
}

/// 通过 `newdev.dll!DiInstallDriverW`（参照 `ref/Sunshine/src/platform/windows/audio.cpp`）启用本机 Steam 官方 WHQL 虚拟音频驱动。
pub fn setup_steam_virtual_audio() -> Result<String, InfraError> {
    #[cfg(windows)]
    {
        win_ops::setup_steam_virtual_audio_win()
    }
    #[cfg(not(windows))]
    {
        Err(InfraError::Unsupported {
            feature: "windows_steam_audio_setup",
            reason: "This is not Windows, so enabling the Steam WHQL virtual audio driver is not supported".to_owned(),
        })
    }
}

/// 定位同目录 `nndesk-host.exe`，仅传入受控白名单参数（`--setup-vdd` / `--setup-steam-audio`），
/// 通过 Win32 `ShellExecuteExW("runas", ...)` 触发一次 UAC 提权执行并等待子进程退出。
pub fn launch_elevated_host_driver_setup(action: DriverSetupAction) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_ops::launch_elevated_host_driver_setup_win(action)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        Err(InfraError::Unsupported {
            feature: "windows_elevated_driver_setup",
            reason: "This is not Windows, so UAC-elevated driver maintenance is not supported"
                .to_owned(),
        })
    }
}

/// 从驱动目录 `.inf` 列表中优先选择 MttVDD 主安装描述文件。
fn select_primary_vdd_inf(infs: &[PathBuf]) -> Option<PathBuf> {
    infs.iter()
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.contains("mttvdd") || lower.contains("vdd") || lower.contains("idd")
            })
        })
        .or_else(|| infs.first())
        .cloned()
}

/// 在仅用于真实 MttVDD 在线探测时，安全核验目标配置目录是否对当前用户进程可写（使用随机 UUID 原子创建并立即清理空探针文件，避免多线程并发冲突）。
#[cfg(windows)]
mod win_ops {
    use std::{
        fs,
        mem::size_of,
        os::windows::process::CommandExt,
        path::{Path, PathBuf},
        process::Command,
        time::{Duration, Instant},
    };

    use chrono::Utc;
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, FreeLibrary, GetLastError,
                HANDLE, WAIT_OBJECT_0,
            },
            System::{
                LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
                Threading::{GetExitCodeProcess, WaitForSingleObject},
            },
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_HIDE,
            },
        },
        core::PCWSTR,
    };

    use super::{
        BUILTIN_USERS_SID, DriverSetupAction, MANAGED_VDD_MARKER_SCHEMA_VERSION,
        MTT_VDD_CONFIG_DIR, MTT_VDD_DEFAULT_HARDWARE_ID, ManagedVddMarker,
        NNDESK_MANAGED_VDD_MARKER_FILENAME, find_oem_inf_in_pnputil_enum,
        find_steam_audio_driver_infs, is_valid_inf_filename, is_valid_oem_inf_name,
        parse_inf_catalog_filename, parse_inf_root_hardware_id, parse_published_oem_inf,
        resolve_host_exe_path_from, should_disable_idle_mtt_for_setup,
    };
    use crate::{
        error::InfraError,
        platform::{
            win_audio_endpoint::probe_paired_virtual_mic,
            win_driver_pnp::{
                ensure_root_vdd_device_installed, remove_root_vdd_devices,
                trust_catalog_signer_certificate,
            },
            win_idd_mtt::probe_primary_hardware_encode_gpu,
            win_mtt_pnp::{MttVddPnpPort, MttVddPnpState, WindowsMttVddPnpPort},
            win_mtt_settings::initialize_mtt_vdd_settings_idle,
            win_policy_config_com::{
                capture_default_audio_endpoints_snapshot, restore_default_audio_endpoints_snapshot,
            },
            win_power_win32::{is_current_process_elevated, to_wide_null},
        },
        storage::atomic::atomic_write_file,
    };

    /// `CREATE_NO_WINDOW` 标志：运行 `pnputil` / `icacls` 时静默隐藏控制台窗口。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// `pnputil` 成功但提示可能需要重启的退出码（`ERROR_SUCCESS_REBOOT_REQUIRED`）。
    const EXIT_REBOOT_REQUIRED: i32 = 3010;
    /// `pnputil` 驱动包已存在且最新时的退出码（`ERROR_NO_MORE_ITEMS`）。
    const EXIT_NO_MORE_ITEMS: i32 = 259;
    /// UAC 提权调用 `nndesk-host.exe` 的最大等待超时（120 秒）。
    const ELEVATED_SETUP_WAIT_MS: u32 = 120_000;
    /// 等待 Windows `AudioEndpointBuilder` 建成 Steam 虚拟声卡 WASAPI 端点的最长时长（6 秒）。
    const STEAM_AUDIO_PNP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);
    /// 轮询 Steam 虚拟声卡 WASAPI 端点就绪状态的间隔（250ms）。
    const STEAM_AUDIO_PNP_POLL_INTERVAL: Duration = Duration::from_millis(250);

    /// `newdev.dll!DiInstallDriverW` 函数原型。
    type DiInstallDriverWFn = unsafe extern "system" fn(
        hwnd_parent: isize,
        full_inf_path: *const u16,
        flags: u32,
        need_reboot: *mut i32,
    ) -> i32;

    struct OwnedHModule(windows::Win32::Foundation::HMODULE);
    impl Drop for OwnedHModule {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 配对释放 `LoadLibraryExW` 加载的系统 DLL 句柄。
                let _ = unsafe { FreeLibrary(self.0) };
            }
        }
    }

    struct OwnedProcessHandle(HANDLE);
    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 配对释放 `ShellExecuteExW` 返回的进程句柄。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// 拼接 `%SystemRoot%\System32\<tool>` 绝对路径（缺省回退 `C:\Windows`），防止提权路径受 `PATH` 劫持。
    fn system32_tool_path(tool_name: &str) -> PathBuf {
        let system_root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        system_root.join("System32").join(tool_name)
    }

    /// 管理员提权安装随包 MttVDD 驱动并配置配置目录跨语言 ACL。
    pub(super) fn setup_bundled_vdd_driver_win(inf_path: &Path) -> Result<String, InfraError> {
        ensure_elevated(
            "setup_bundled_vdd_driver",
            "Installing the virtual display driver and configuring directory permissions requires administrator rights",
        )?;

        let inf_text = fs::read_to_string(inf_path).unwrap_or_default();
        let hardware_id = parse_inf_root_hardware_id(&inf_text)
            .unwrap_or_else(|| MTT_VDD_DEFAULT_HARDWARE_ID.to_owned());

        // 1. 先准备 C:\VirtualDisplayDriver、跨语言 Users 写权限与默认 vdd_settings.xml（若尚不存在），
        // 确保 Root\MttVDD 首次加载时立即读到合法配置并启动控制管道，同时绝不覆盖用户既有配置。
        let config_dir = Path::new(MTT_VDD_CONFIG_DIR);
        fs::create_dir_all(config_dir)
            .map_err(|err| InfraError::storage_io("Creating the MttVDD config directory", err))?;

        let xml_path = config_dir.join("vdd_settings.xml");
        let bundled_template = inf_path
            .parent()
            .map(|dir| dir.join("vdd_settings.xml"))
            .filter(|path| path.is_file());
        let encode_gpu = probe_primary_hardware_encode_gpu();
        initialize_mtt_vdd_settings_idle(
            &xml_path,
            bundled_template.as_deref(),
            encode_gpu.as_ref(),
        )
        .map_err(|err| err.into_infra_error())?;

        let grant_spec = format!("{BUILTIN_USERS_SID}:(OI)(CI)M");
        let icacls_path = system32_tool_path("icacls.exe");
        let acl_output = Command::new(&icacls_path)
            .args([MTT_VDD_CONFIG_DIR, "/grant", &grant_spec, "/T", "/C"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!(
                    "Running {} to configure directory permissions failed: {err}",
                    icacls_path.display()
                ),
            })?;
        if !acl_output.status.success() {
            let acl_diag = format!(
                "{} {}",
                String::from_utf8_lossy(&acl_output.stdout).trim(),
                String::from_utf8_lossy(&acl_output.stderr).trim()
            );
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "Configuring Users modify permission for {MTT_VDD_CONFIG_DIR} failed (exit code {:?}): {}",
                    acl_output.status.code(),
                    acl_diag.trim()
                ),
            });
        }

        // 2. 若随包携带 Authenticode 签名 .cat，先将叶级签名者证书登记至 LocalMachine\TrustedPublisher，
        // 避免静默安装（如 SignPath Foundation 签名）被 Windows 安全确认弹窗阻断。
        if let Some(cat_name) = parse_inf_catalog_filename(&inf_text)
            && let Some(cat_path) = inf_path.parent().map(|dir| dir.join(cat_name))
            && cat_path.is_file()
        {
            trust_catalog_signer_certificate(&cat_path)?;
        }

        // 3. 通过 pnputil 预置驱动包至 DriverStore 并获取发布名 oem<N>.inf。
        let pnputil_path = system32_tool_path("pnputil.exe");
        let output = Command::new(&pnputil_path)
            .arg("/add-driver")
            .arg(inf_path)
            .arg("/install")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!(
                    "Running {} to install the driver failed: {err}",
                    pnputil_path.display()
                ),
            })?;

        let exit_code = output.status.code().unwrap_or(-1);
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if exit_code != 0 && exit_code != EXIT_REBOOT_REQUIRED && exit_code != EXIT_NO_MORE_ITEMS {
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "pnputil failed to install the virtual display driver (exit code {exit_code}): {}",
                    combined.trim()
                ),
            });
        }

        // 4. 创建（若不存在）并绑定 Root\MttVDD PnP 设备节点，确保全新主机真正拉起 MttVDD.dll 与控制管道。
        let (created_devnode, pnp_reboot_required) =
            ensure_root_vdd_device_installed(inf_path, &hardware_id)?;

        let source_inf_name = inf_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("MttVDD.inf")
            .to_owned();
        let published_oem_inf = parse_published_oem_inf(&combined)
            .or_else(|| find_oem_inf_by_original_name(&source_inf_name));

        let marker = ManagedVddMarker {
            schema_version: MANAGED_VDD_MARKER_SCHEMA_VERSION,
            source_inf_name: source_inf_name.clone(),
            published_oem_inf: published_oem_inf.clone(),
            hardware_id: Some(hardware_id.clone()),
            installed_at_unix_ms: Utc::now().timestamp_millis(),
        };
        let marker_bytes =
            serde_json::to_vec_pretty(&marker).map_err(|err| InfraError::VirtualDisplay {
                reason: format!("Failed to serialize the virtual display managed marker: {err}"),
            })?;
        let marker_path = config_dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
        atomic_write_file(&marker_path, &marker_bytes)?;

        // 空闲安装不以一屏幻影显示器干扰用户：存在其它活跃物理/非 MttVDD 输出时，
        // 将安装刚启用的 Root\MttVDD 置于 DICS_DISABLE，首次使用由 PnP 事务按需唤醒。
        let adapters = crate::platform::virtual_display_win::enumerate_host_display_adapters()
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!(
                    "Enumerating host display outputs to reclaim idle MttVDD failed: {err}"
                ),
            })?;
        if should_disable_idle_mtt_for_setup(&adapters) {
            let pnp = WindowsMttVddPnpPort;
            if pnp
                .query_state(&hardware_id)
                .map_err(|err| err.into_infra_error())?
                == MttVddPnpState::Enabled
            {
                pnp.set_enabled(&hardware_id, false)
                    .map_err(|err| err.into_infra_error())?;
            }
        }

        let reboot_hint = if exit_code == EXIT_REBOOT_REQUIRED || pnp_reboot_required {
            " (the system says a restart may be needed to take effect)"
        } else {
            ""
        };
        let oem_hint = published_oem_inf
            .as_deref()
            .map(|oem| format!(" (published name {oem})"))
            .unwrap_or_default();
        let node_hint = if created_devnode {
            format!(", created the {hardware_id} device node")
        } else {
            format!(", updated the {hardware_id} device node")
        };
        Ok(format!(
            "Installed virtual display driver {source_inf_name}{oem_hint}{node_hint} and configured {MTT_VDD_CONFIG_DIR} directory permissions{reboot_hint}"
        ))
    }

    pub(super) fn uninstall_managed_vdd_driver_win() -> Result<String, InfraError> {
        let config_dir = Path::new(MTT_VDD_CONFIG_DIR);
        let dir_meta = match fs::symlink_metadata(config_dir) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(
                    "No marker of an NNDesk-managed virtual display driver install was detected; uninstall was skipped to protect the user's own driver"
                        .to_owned(),
                );
            }
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Checking the MttVDD config directory metadata",
                    err,
                ));
            }
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return Err(InfraError::CorruptConfiguration {
                path: config_dir.display().to_string(),
                reason: "The MttVDD config directory is a symbolic link or irregular directory; uninstall refused".to_owned(),
            });
        }

        let marker_path = config_dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
        let marker_meta = match fs::symlink_metadata(&marker_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(
                    "No marker of an NNDesk-managed virtual display driver install was detected; uninstall was skipped to protect the user's own driver"
                        .to_owned(),
                );
            }
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Reading the virtual display managed marker metadata",
                    err,
                ));
            }
        };
        if marker_meta.file_type().is_symlink() || !marker_meta.file_type().is_file() {
            return Err(InfraError::CorruptConfiguration {
                path: marker_path.display().to_string(),
                reason: "The virtual display managed marker is a symbolic link or irregular file; uninstall refused".to_owned(),
            });
        }

        ensure_elevated(
            "uninstall_managed_vdd_driver",
            "Uninstalling the managed virtual display driver requires administrator rights",
        )?;

        let raw = fs::read_to_string(&marker_path).map_err(|err| {
            InfraError::storage_io("Reading the virtual display managed marker file", err)
        })?;
        let marker: ManagedVddMarker =
            serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
                path: marker_path.display().to_string(),
                reason: format!("Failed to parse the virtual display managed marker: {err}"),
            })?;
        if !is_valid_inf_filename(&marker.source_inf_name) {
            return Err(InfraError::CorruptConfiguration {
                path: marker_path.display().to_string(),
                reason: format!(
                    "The source driver file name in the virtual display managed marker is invalid ({}); uninstall refused to protect system drivers",
                    marker.source_inf_name
                ),
            });
        }

        let hardware_id = marker
            .hardware_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(MTT_VDD_DEFAULT_HARDWARE_ID);
        let removed_devices = remove_root_vdd_devices(hardware_id)?;

        let target_oem = marker
            .published_oem_inf
            .filter(|oem| is_valid_oem_inf_name(oem))
            .or_else(|| find_oem_inf_by_original_name(&marker.source_inf_name));

        let mut detail = if removed_devices > 0 {
            format!(
                "Removed {removed_devices} managed virtual display device nodes and cleaned up the marker"
            )
        } else {
            String::from("Cleaned up the NNDesk virtual display managed marker")
        };
        if let Some(oem_inf) = target_oem {
            let pnputil_path = system32_tool_path("pnputil.exe");
            let output = Command::new(&pnputil_path)
                .args(["/delete-driver", &oem_inf, "/uninstall", "/force"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|err| InfraError::VirtualDisplay {
                    reason: format!(
                        "Running {} to uninstall driver {oem_inf} failed: {err}",
                        pnputil_path.display()
                    ),
                })?;
            let exit_code = output.status.code().unwrap_or(-1);
            if exit_code != 0 && exit_code != EXIT_REBOOT_REQUIRED {
                let diag = format!(
                    "{} {}",
                    String::from_utf8_lossy(&output.stdout).trim(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "Uninstalling managed virtual display driver {oem_inf} failed (exit code {exit_code}): {}",
                        diag.trim()
                    ),
                });
            }
            detail = format!(
                "Uninstalled the NNDesk-managed virtual display driver {oem_inf} (removed {removed_devices} device nodes)"
            );
        }

        match fs::remove_file(&marker_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Cleaning up the virtual display managed marker file",
                    err,
                ));
            }
        }
        Ok(detail)
    }

    /// 安装本机 Steam 官方 WHQL 虚拟音频驱动，并严格保护用户原默认播放/录音设备不被劫持。
    ///
    /// 根因防护流程（参照 `ref/Sunshine/src/platform/windows/audio.cpp`）：
    /// 1. 调用 `DiInstallDriverW` 前采集系统原默认播放（`eRender`）与默认录音（`eCapture`）端点快照；
    /// 2. 依次安装检测到的 Steam `.inf` 驱动；
    /// 3. 安装完成后以 250ms 步进、上限 6 秒轮询 `probe_paired_virtual_mic(None)`，等待 Windows `AudioEndpointBuilder` 建成 WASAPI 端点；
    /// 4. 无论轮询就绪、超时还是中途部分失败，最终均强制通过 `IPolicyConfig` 将用户原默认播放与录音设备恢复回去。
    pub(super) fn setup_steam_virtual_audio_win() -> Result<String, InfraError> {
        let infs = find_steam_audio_driver_infs();
        if infs.is_empty() {
            return Err(InfraError::Unsupported {
                feature: "steam_virtual_audio_missing",
                reason: "The complete official Steam WHQL virtual audio driver was not detected on this computer (SteamStreamingMicrophone.inf is required). Install Steam first or get VB-Cable"
                    .to_owned(),
            });
        }
        ensure_elevated(
            "setup_steam_virtual_audio",
            "Enabling the Steam WHQL virtual audio driver requires administrator rights",
        )?;

        let dll_wide = to_wide_null("newdev.dll");
        // SAFETY: 显式传入 `LOAD_LIBRARY_SEARCH_SYSTEM32` 仅从 System32 加载官方 `newdev.dll`，防止 DLL 劫持。
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(dll_wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|err| InfraError::SystemControl {
            action: "setup_steam_virtual_audio",
            reason: format!("Failed to load the system newdev.dll: {err}"),
        })?;
        let _lib_guard = OwnedHModule(module);

        // SAFETY: 在已加载的 `newdev.dll` 中查找导出符号 `DiInstallDriverW`。
        let proc_addr = unsafe { GetProcAddress(module, windows::core::s!("DiInstallDriverW")) }
            .ok_or_else(|| InfraError::SystemControl {
                action: "setup_steam_virtual_audio",
                reason: "The system newdev.dll is missing the DiInstallDriverW export".to_owned(),
            })?;
        // SAFETY: `DiInstallDriverW` Win32 ABI 签名为 `BOOL WINAPI DiInstallDriverW(HWND, LPCWSTR, DWORD, PBOOL)`。
        let di_install_driver: DiInstallDriverWFn =
            unsafe { std::mem::transmute::<_, DiInstallDriverWFn>(proc_addr) };

        // 1. 安装前保存原默认播放设备（eRender）与默认录音设备（eCapture）快照，防止 Windows 自动将默认声卡切到 Steam 虚拟设备导致全机静音。
        let default_audio_backup = capture_default_audio_endpoints_snapshot();

        // 2. 依次安装检测到的 .inf；遇错不提前 return，确保已安装半程时仍能执行第 4 步恢复默认声卡。
        let mut installed_names = Vec::with_capacity(infs.len());
        let mut any_reboot = false;
        let mut install_error: Option<InfraError> = None;
        for inf in &infs {
            let wide_path = to_wide_null(&inf.to_string_lossy());
            let mut need_reboot: i32 = 0;
            // SAFETY: 传入有效 NUL 结尾 INF 完整路径与可写 `need_reboot` 指针。
            let ok = unsafe { di_install_driver(0, wide_path.as_ptr(), 0, &mut need_reboot) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                install_error = Some(if err == ERROR_ACCESS_DENIED {
                    InfraError::PermissionDenied {
                        action: "setup_steam_virtual_audio",
                        reason: format!(
                            "Installing {} was denied access (ERROR_ACCESS_DENIED). Run as administrator",
                            inf.display()
                        ),
                    }
                } else {
                    InfraError::SystemControl {
                        action: "setup_steam_virtual_audio",
                        reason: format!(
                            "Calling DiInstallDriverW to install {} failed (Win32 error code {})",
                            inf.display(),
                            err.0
                        ),
                    }
                });
                break;
            }
            if need_reboot != 0 {
                any_reboot = true;
            }
            installed_names.push(
                inf.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("SteamAudio.inf")
                    .to_owned(),
            );
        }

        // 3. 安装完成后轮询等待 Windows AudioEndpointBuilder 建成 WASAPI 端点（上限 6 秒，每 250ms 探测一次，就绪即提前结束）。
        let mut paired_ready = false;
        if install_error.is_none() {
            if probe_paired_virtual_mic(None).is_some() {
                paired_ready = true;
            } else {
                let deadline = Instant::now() + STEAM_AUDIO_PNP_WAIT_TIMEOUT;
                while Instant::now() < deadline {
                    std::thread::sleep(STEAM_AUDIO_PNP_POLL_INTERVAL);
                    if probe_paired_virtual_mic(None).is_some() {
                        paired_ready = true;
                        break;
                    }
                }
            }
        }

        // 4. 无论轮询是否超时或安装是否中途失败，强制通过 IPolicyConfig 将用户原默认播放与录音设备恢复回去。
        if let Err(restore_err) = restore_default_audio_endpoints_snapshot(&default_audio_backup) {
            tracing::warn!(
                error = %restore_err,
                "启用 Steam 虚拟声卡后还原系统原默认音频设备出现部分失败"
            );
        }

        if let Some(err) = install_error {
            return Err(err);
        }

        let reboot_note = if any_reboot {
            " (the system says a restart may be needed to take effect)"
        } else {
            ""
        };
        let pnp_note = if paired_ready {
            ""
        } else {
            " (the driver is registered; the system audio endpoints are still initializing, click Refresh later)"
        };
        Ok(format!(
            "Enabled the official Steam WHQL virtual audio driver: {}{reboot_note}{pnp_note}",
            installed_names.join(", ")
        ))
    }

    /// 定位同目录 `nndesk-host.exe`，通过 Win32 `ShellExecuteExW("runas", ...)` 发起受控白名单 UAC 提权执行并等待退出。
    pub(super) fn launch_elevated_host_driver_setup_win(
        action: DriverSetupAction,
    ) -> Result<(), InfraError> {
        let current_exe = std::env::current_exe().map_err(|err| InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!("Cannot locate the current executable path: {err}"),
        })?;
        let host_exe =
            resolve_host_exe_path_from(&current_exe).ok_or_else(|| InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!(
                    "nndesk-host.exe was not found in the same directory as {}, so the controlled elevated driver install cannot start",
                    current_exe.display()
                ),
            })?;

        let verb = to_wide_null("runas");
        let file = to_wide_null(&host_exe.to_string_lossy());
        // 严格仅传递白名单枚举参数，绝不拼接外部自由文本。
        let params = to_wide_null(action.cli_arg());
        let dir = host_exe
            .parent()
            .map(|p| to_wide_null(&p.to_string_lossy()));

        let mut exec_info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            lpDirectory: dir
                .as_ref()
                .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr())),
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        // SAFETY: 所有宽字符串缓冲在 `ShellExecuteExW` 调用期间保持有效，`cbSize` 已正确初始化。
        if let Err(err) = unsafe { ShellExecuteExW(&mut exec_info) } {
            let last_err = unsafe { GetLastError() };
            if err.code() == ERROR_CANCELLED.to_hresult() || last_err == ERROR_CANCELLED {
                return Err(InfraError::PermissionDenied {
                    action: "launch_elevated_host_driver_setup",
                    reason: "The user cancelled the administrator permission prompt (UAC)"
                        .to_owned(),
                });
            }
            return Err(InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!(
                    "Elevated launch of nndesk-host.exe {} failed: {err}",
                    action.cli_arg()
                ),
            });
        }

        if exec_info.hProcess.is_invalid() {
            return Ok(());
        }
        let proc_guard = OwnedProcessHandle(exec_info.hProcess);
        // SAFETY: 等待受控提权运维子进程退出（上限 120s），随后检查真实退出码。
        let wait_rc = unsafe { WaitForSingleObject(proc_guard.0, ELEVATED_SETUP_WAIT_MS) };
        if wait_rc != WAIT_OBJECT_0 {
            return Err(InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!(
                    "Waiting for the elevated driver maintenance child process ({}) timed out or failed (status {:?})",
                    action.cli_arg(),
                    wait_rc
                ),
            });
        }
        let mut exit_code = 0u32;
        if let Err(err) = unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) } {
            return Err(InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!(
                    "Failed to read the driver maintenance child process exit code: {err}"
                ),
            });
        }
        if exit_code != 0 {
            return Err(InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!(
                    "The driver maintenance child process (nndesk-host.exe {}) failed with exit code {exit_code}",
                    action.cli_arg()
                ),
            });
        }
        Ok(())
    }

    fn ensure_elevated(action: &'static str, reason: &str) -> Result<(), InfraError> {
        let elevated = is_current_process_elevated()?;
        if !elevated {
            return Err(InfraError::PermissionDenied {
                action,
                reason: reason.to_owned(),
            });
        }
        Ok(())
    }

    /// 当标记中缺少缓存的 `oem<N>.inf` 时，回退查询 `pnputil /enum-drivers` 按精确源 `.inf` 文件名 token 匹配发布名。
    fn find_oem_inf_by_original_name(source_inf_name: &str) -> Option<String> {
        if !is_valid_inf_filename(source_inf_name) {
            return None;
        }
        let output = Command::new(system32_tool_path("pnputil.exe"))
            .arg("/enum-drivers")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        find_oem_inf_in_pnputil_enum(&stdout, source_inf_name)
    }
}
