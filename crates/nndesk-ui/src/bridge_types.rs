//! UI 桥接共享值对象定义（拆离自 `bridge.rs` 以保持单文件 `<500` 行高内聚）。
//!
//! 涵盖远程桌面启动请求、本机节点状态胶囊、入站被控会话快照、文件目录与传输进度、端口映射规则视图、
//! 自建服务器账号与探针状态、远程协助鉴权模式、系统控制回执与扩展界面偏好。
//!
//! @author kongweiguang

use nndesk_application::{LinkDiagReport, PeerNetEnvSnapshot, RemoteFsEntry, SystemControlKind};
use nndesk_domain::{
    AccessMode, DeviceId, DeviceOs, EndpointIdentity, PortMappingRule, SessionId, StreamProfile,
    TransferTask, TransportPathKind,
};

/// 发起远程桌面连接时的目标描述（支持已保存设备、mDNS 局域网节点或协助票据/EndpointId）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLaunchRequest {
    pub device_id: Option<DeviceId>,
    pub target_input: String,
    pub credential: Option<String>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub preferred_display_id: Option<u16>,
}

/// 顶栏本机 P2P 节点可达态摘要，严格如实反映底层节点状态，禁止伪造就绪态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalNodeStatus {
    pub ready: bool,
    pub path_summary: String,
    pub detail_tooltip: String,
    pub endpoint_id: EndpointIdentity,
}

impl LocalNodeStatus {
    /// 构造默认 P2P 就绪摘要，便于组合根按实际 Iroh 节点状态填充或覆盖。
    pub fn ready_direct(endpoint_id: EndpointIdentity) -> Self {
        Self {
            ready: true,
            path_summary: "P2P ready · direct first".to_owned(),
            detail_tooltip: format!(
                "Click to copy this computer's EndpointId: {} (UDP direct first, falling back to an encrypted relay)",
                endpoint_id.as_str()
            ),
            endpoint_id,
        }
    }
}

/// 当前正在远程控制或观看本机的入站会话只读快照（用于「本机被控中」展开详情页、侧栏折叠卡与桌面置顶胶囊）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingControllerSession {
    pub session_id: SessionId,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub access_mode: AccessMode,
    /// `true` 表示同账号信任设备接入（归入「本账号设备」），`false` 表示经 PIN/固定密码接入（归入「远程协助设备」）。
    pub same_account: bool,
    /// 当前会话已持续秒数（供界面格式化为 `HH:MM:SS`）。
    pub connected_secs: u64,
}

/// 文件浏览器目录快照（同时服务于本机窗格与远端窗格，保持双栏行为一致）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsDirectoryListing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<RemoteFsEntry>,
}

/// 文件传输展示快照，附带实时吞吐率与传输路径标签，避免 UI 伪造速率。
#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressItem {
    pub task: TransferTask,
    pub throughput_bytes_per_sec: u64,
    pub path_kind: TransportPathKind,
}

/// 端口映射规则及当前本地监听状态快照，用于居中端口映射弹框如实展示活跃隧道地址。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortForwardRuleView {
    pub rule: PortMappingRule,
    pub active_local_addr: Option<String>,
}

/// 自建服务器账号登录态与设备同步快照（供组合根接入 `nndesk-server` HTTP 客户端）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountSessionSnapshot {
    pub signed_in: bool,
    pub username: Option<String>,
    pub server_url: String,
    pub sync_summary: String,
    pub last_synced_at: Option<String>,
    pub advertised_relay_url: Option<String>,
    pub relay_quic_port: Option<u16>,
}

impl Default for AccountSessionSnapshot {
    /// 构造默认未登录快照，保证纯局域网/P2P 离线使用无需依赖外部账号服务。
    fn default() -> Self {
        Self {
            signed_in: false,
            username: None,
            server_url: String::new(),
            sync_summary: "Not signed in (running in LAN / P2P only mode)".to_owned(),
            last_synced_at: None,
            advertised_relay_url: None,
            relay_quic_port: None,
        }
    }
}

/// 自建 `nndesk-server` 健康接口通告的注册策略模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RegistrationMode {
    /// 开放注册，无需邀请码。
    Open,
    /// 邀请制注册，必须提供有效邀请码。
    Invite,
    /// 已关闭新账号注册，仅允许已有账号登录。
    Closed,
    /// 尚未探测、探测失败或旧版服务器未通告注册模式。
    #[default]
    Unknown,
}

impl RegistrationMode {
    /// 从 `/api/v1/health` 的 `registration_mode` 字符串解析注册策略，未知值回退 `Unknown`。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Self::Open,
            "invite" => Self::Invite,
            "closed" => Self::Closed,
            _ => Self::Unknown,
        }
    }

    /// 返回用于诊断日志与协议对齐的规范线缆字符串。
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Invite => "invite",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }
}

/// 自建服务器连通性测试结果，包含实测 HTTP 往返延迟、中继状态、注册策略模式与通告的自建中继地址/端口。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerProbeResult {
    pub latency_ms: u32,
    pub relay_status: String,
    pub relay_url: Option<String>,
    pub relay_quic_port: Option<u16>,
    pub registration_mode: RegistrationMode,
    pub embedded_relay_enabled: bool,
}

/// 远程协助验证方式策略：仅临时验证码、仅固定无人值守密码或两者均可。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AssistAuthMode {
    #[default]
    PinOnly,
    UnattendedOnly,
    Both,
}

/// 远程系统控制操作（隐私黑屏、锁输入、宿主机静音、虚拟屏、电源动作）的被控端真实执行回执。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAck {
    pub action: SystemControlKind,
    pub accepted: bool,
    pub detail: Option<String>,
}

/// 扩展界面偏好配置（常规/安全/键盘/网络/驱动中暂未纳入 `AppSettings` 的项，经桥接安全持久同步）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiExtraPreferences {
    pub prevent_sleep: bool,
    pub clipboard_assist_auto_detect: bool,
    pub allow_same_account_control: bool,
    pub assist_auth_mode: AssistAuthMode,
    pub allow_assist_file_transfer: bool,
    pub mac_key_mapping: nndesk_application::MacKeyMapping,
    pub server_url: String,
    /// 用户在「设置 → 驱动」选定的首选虚拟显示器驱动稳定标识（`None` 表示自动选择推荐驱动）。
    pub preferred_virtual_display_driver: Option<String>,
    /// 用户在「设置 → 驱动」选定的首选虚拟麦克风声卡标识（`None` 表示自动选择最佳成对虚拟声卡）。
    pub preferred_virtual_audio_driver: Option<String>,
    /// 是否启用 GPU 硬件编解码加速（默认 `true`；关闭后全局统一使用 OpenH264 软件编解码）。
    pub hardware_codec_enabled: bool,
    /// 断开远控后是否保留已创建的虚拟显示器（默认 `false`；开启后重连自动重新纳管，适合服务器常驻高分桌面）。
    pub keep_virtual_displays_on_disconnect: bool,
}

impl Default for UiExtraPreferences {
    /// 返回开箱即用且遵循最小权限原则的默认扩展界面偏好。
    fn default() -> Self {
        Self {
            prevent_sleep: false,
            clipboard_assist_auto_detect: true,
            allow_same_account_control: true,
            assist_auth_mode: AssistAuthMode::PinOnly,
            allow_assist_file_transfer: true,
            mac_key_mapping: nndesk_application::MacKeyMapping::default(),
            server_url: String::new(),
            preferred_virtual_display_driver: None,
            preferred_virtual_audio_driver: None,
            hardware_codec_enabled: true,
            keep_virtual_displays_on_disconnect: false,
        }
    }
}

/// 硬件编解码设置失败；服务同步错误保留原操作 revision，本机落盘错误则明确为 None。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecSettingError {
    pub message: String,
    pub config_revision: Option<u64>,
}

impl HardwareCodecSettingError {
    /// 构造不属于配置修订链的本机偏好落盘失败。
    pub fn local(message: String) -> Self {
        Self {
            message,
            config_revision: None,
        }
    }

    /// 构造绑定原失败操作的服务配置同步失败，供 UI 按 revision 精确恢复。
    pub fn service(config_revision: u64, message: String) -> Self {
        Self {
            message,
            config_revision: Some(config_revision),
        }
    }
}

/// 硬件编解码加速当前运行态模式（供「设置 → 常规」诚实呈现就绪、主动关闭或驱动异常自动保护降级态）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HardwareCodecMode {
    /// 硬件编解码正常启用（至少具备硬编或硬解能力）。
    #[default]
    Active,
    /// 已允许硬件加速，但本机未检测到可用硬件编解码器，自动使用软件编解码。
    NoHardwareDetected,
    /// 当前平台尚未实现 GPU 硬件编解码后端，明确区别于未检测到硬件或驱动故障。
    PlatformUnsupported,
    /// 用户在设置中手动关闭硬件编解码加速。
    DisabledByUser,
    /// 外部启动参数或环境变量强制禁用硬件编解码（设置开关置灰只读）。
    DisabledByEnvOrCli,
    /// 后台服务受启动配置或外部管理策略禁用，本机另一角色能力仍应独立展示。
    DisabledByPolicy,
    /// 隔离探针捕获显卡驱动异常，已自动熔断降级至 OpenH264 软件编解码。
    DriverFaultFallback,
    /// 隔离探针本次因超时、启动失败或输出异常等临时因素未完成判定，当前临时使用软件编解码。
    ProbeUnavailable,
}

/// 硬件编解码故障/降级状态的来源侧标识，用于区分本机解码器异常与后台服务编码器异常。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HardwareCodecSource {
    /// 内嵌单进程模式或本机主控端解码器侧。
    #[default]
    Local,
    /// 后台系统服务被控端侧。
    HostService,
    /// 本机与后台系统服务两侧同时存在故障/降级。
    Both,
}

/// 面向「设置 → 常规」与主控制台轻提示的硬件编解码状态快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecStatusSnapshot {
    pub mode: HardwareCodecMode,
    pub hw_encoder: bool,
    pub hw_decoder: bool,
    /// 因显卡驱动异常自动熔断时附带的标准化十六进制退出码（如 `0xC0000094`）。
    pub fault_code_hex: Option<String>,
    /// 因显卡驱动异常自动熔断时附带的简明中文原因摘要。
    pub fault_reason: Option<String>,
    /// 是否本次启动刚刚首次捕获到驱动异常，供主控制台展示单次非阻塞提示。
    pub freshly_tripped_fault: bool,
    /// 当前故障/降级状态来源侧（健康或内嵌模式默认为本机）。
    pub source: HardwareCodecSource,
    /// 当前桌面实例是否已进入后台系统服务委派模式。
    pub service_delegated: bool,
    /// 委派模式下是否已与服务控制面连通（旧版服务已连通但缺失 `hardware_codec` DTO 时也为 `true`）。
    pub service_connected: bool,
    /// 委派服务已在线但快照缺失 `hardware_codec` DTO（旧版服务），区别于「服务未连接」。
    pub service_legacy_no_codec_dto: bool,
    /// 驱动故障首次落盘记录时间戳（Unix 秒），供主控制台按故障事件去重提示。
    pub fault_recorded_at_unix: Option<u64>,
}

impl Default for HardwareCodecStatusSnapshot {
    /// 返回默认就绪快照（便于纯内存测试桩与无驱动故障场景零样板构造）。
    fn default() -> Self {
        Self {
            mode: HardwareCodecMode::Active,
            hw_encoder: true,
            hw_decoder: true,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source: HardwareCodecSource::Local,
            service_delegated: false,
            service_connected: false,
            service_legacy_no_codec_dto: false,
            fault_recorded_at_unix: None,
        }
    }
}

/// 虚拟外设驱动的本机就绪度分层，用于在设置页如实表达就绪、可一键安装/启用或不支持态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DriverReadiness {
    /// 驱动或成对虚拟外设已安装并可立即投入远控会话使用。
    Ready,
    /// 驱动尚未安装或未配置，需引导安装或获取外部驱动。
    #[default]
    NeedsInstall,
    /// 检测到本机已具备可一键启用或修复的官方驱动条件（如 Steam 官方 WHQL 虚拟声卡）。
    ActionAvailable,
    /// 当前操作系统或运行形态暂不支持该外设驱动管理。
    Unsupported,
}

/// 单个可供用户在「设置 → 驱动」下拉框中查看或选定的本机驱动候选项。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverChoiceOption {
    /// 稳定驱动/端点标识（用于持久化与底层路由精确绑定）。
    pub id: String,
    /// 下拉框主展示名称（如 `Virtual Display Driver (MttVDD)` 或 `Steam 虚拟声卡`）。
    pub label: String,
    /// 面向用户的补充说明（如通道配对详情、控制能力或权限受限原因）。
    pub detail: String,
    /// 是否处于完全就绪可选态（`false` 时在下拉中呈现为受限/禁用态，清晰解释原因）。
    pub ready: bool,
}

/// 虚拟显示器驱动状态摘要（如 MttVDD / SudoVDA / Parsec / Amyuni）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayDriverSummary {
    pub readiness: DriverReadiness,
    pub driver_label: String,
    pub detail: String,
    pub can_install_bundled: bool,
    pub download_url: Option<String>,
    /// 本机探测到的全部虚拟显示器驱动候选列表（按默认优先级排序）。
    pub available_drivers: Vec<DriverChoiceOption>,
    /// 是否存在 NNDesk 托管安装的 MttVDD 标记。
    pub managed_vdd_installed: bool,
}

impl Default for VirtualDisplayDriverSummary {
    /// 返回默认的未安装虚拟显示器驱动摘要，提示安装后可解锁独占虚拟屏与无头远控，并附带官方下载页出口。
    fn default() -> Self {
        Self {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: "Not installed".to_owned(),
            detail: "Enables dedicated virtual displays and headless remote control".to_owned(),
            can_install_bundled: false,
            download_url: Some(
                "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest"
                    .to_owned(),
            ),
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        }
    }
}

/// 虚拟麦克风（成对渲染+录音虚拟声卡）驱动状态摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAudioDriverSummary {
    pub readiness: DriverReadiness,
    pub driver_label: String,
    pub detail: String,
    pub can_enable_steam_audio: bool,
    pub vb_cable_url: Option<String>,
    /// 本机探测到的全部成对虚拟麦克风声卡候选列表（按家族优先级排序）。
    pub available_drivers: Vec<DriverChoiceOption>,
}

impl Default for VirtualAudioDriverSummary {
    /// 返回默认的未配置虚拟麦克风摘要，明确告知仍可使用扬声器语音对讲。
    fn default() -> Self {
        Self {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: "Not configured".to_owned(),
            detail: "Speaker-only voice chat available".to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
            available_drivers: Vec::new(),
        }
    }
}

/// 本机虚拟外设与驱动状态聚合快照（含虚拟显示器、虚拟麦克风及最近一次操作反馈）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PeripheralDriverSnapshot {
    pub virtual_display: VirtualDisplayDriverSummary,
    pub virtual_audio: VirtualAudioDriverSummary,
    pub busy_action: Option<String>,
    pub last_error: Option<String>,
}

/// Windows 后台系统服务（`NNDeskHostService`）运行态只读快照，供「设置 → 常规」极简单行控件渲染。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostServiceStatusSnapshot {
    /// 当前平台是否支持后台系统服务管理（仅 Windows 为 `true`，macOS/Linux 自动隐藏该行）。
    pub supported: bool,
    /// Windows SCM 中是否已注册 `NNDeskHostService`。
    pub installed: bool,
    /// Windows SCM 中服务当前是否处于运行或启动中态。
    pub running: bool,
    /// 当前桌面实例是否已成功进入后台系统服务委派模式。
    pub delegated_active: bool,
    /// 委派客户端当前是否与服务控制面保持在线 IPC 连接。
    pub ipc_online: bool,
    /// Windows SCM 报告服务处于 `StartPending` 启动过渡态。
    pub starting: bool,
    /// Windows SCM 报告服务处于 `StopPending` 停用过渡态。
    pub stopping: bool,
    /// 委派 IPC 最近一次连接尝试失败，用于区分初始「连接中…」与失败后的「连接异常」。
    pub ipc_connection_failed: bool,
    /// 客户端当前完整期望配置的单调修订号；旧服务或未跟踪时为 0。
    pub desired_config_revision: u64,
    /// 已经由服务确认的完整配置修订号，只有 Ready 状态才会推进到 desired。
    pub synced_config_revision: u64,
}

/// 主控台「设置 → 网络」单机网络预检快照（严格区分静态未测态与已完成公网 STUN 实测态）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalNetProbeSnapshot {
    /// 本机网络环境摘要（NAT 类型、公网 IPv6、TUN 虚拟网卡、系统代理）。
    pub env: PeerNetEnvSnapshot,
    /// 是否已完成至少一次公网 STUN 探测（`false` 时 UI 展示中性灰点「待检测」）。
    pub probed: bool,
    /// 最近一次公网 STUN 探测耗时（毫秒）。
    pub probe_elapsed_ms: Option<u32>,
    /// 最近一次 STUN 观测到的公网映射地址（如 `203.0.113.8:54321`）。
    pub reflexive_addr: Option<String>,
    /// 最近一次完成探测的可读时间标签（如 `17:58:02`）。
    pub checked_at_label: Option<String>,
}

/// 主控台点击「无感诊断」返回的活跃双端联合诊断或本机单端预检结果。
#[derive(Clone, Debug, PartialEq)]
pub enum ConsoleLinkDiagOutcome {
    /// 存在活跃远控会话，已完成 1.5 秒双端联合链路吞吐与 NAT 探测。
    ActiveSession(LinkDiagReport),
    /// 当前无活跃远控会话，已完成本机单端 STUN / IPv6 / TUN 真实探测（零伪造对端数据）。
    LocalOnly(LocalNetProbeSnapshot),
}

/// 远端剪贴板显式供给文件的轻量 UI 胶囊摘要（用于会话顶缘展示非阻塞拖出与保存锚点）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfferedRemoteFilesSummary {
    /// 单调递增供给批次号（点击 `×` 仅收起当前批次，新复制文件自动重现）。
    pub offer_id: u64,
    /// 本批次有效普通文件数量。
    pub file_count: usize,
    /// 首个文件净化后的可读文件名。
    pub primary_file_name: String,
    /// 本批次全部文件总字节数。
    pub total_bytes: u64,
}

/// 从偏好端口出发推荐一个当前未冲突的非特权本地监听端口（供 `UiAppBridge` 与 `SessionCommandBridge` 共用单一实现）。
pub(crate) fn recommend_nonprivileged_port(
    preferred: u16,
    mut is_available: impl FnMut(u16) -> bool,
) -> u16 {
    let base = if preferred < 1024 {
        preferred.saturating_add(10_000)
    } else {
        preferred
    };
    for offset in 0..=200u16 {
        let candidate = base.saturating_add(offset);
        if candidate >= 1024 && is_available(candidate) {
            return candidate;
        }
    }
    18080
}
