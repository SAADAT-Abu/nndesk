//! Plane 0 最高优可靠控制流消息定义与长度前缀 `postcard` 编解码（v3 契约）。
//!
//! 辅助值类型迁至 `control_types`、扩展能力类型位于 `control_ext`，此处统一重导出保持既有路径兼容。
//!
//! **postcard 铁律**：枚举变体顺序即线缆标签，既有变体与结构体字段严禁增删改；
//! 新能力只能在 `ControlMessage` 末尾追加变体，旧版对端遇未知变体由传输层跳过单帧。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, AudioDeviceBrief, DeviceOs, PeerNetEnvSnapshot, PrivacyScreenMode, StreamProfile,
    VirtualDisplayMode,
};
use serde::{Deserialize, Serialize};

pub use crate::control_ext::{
    AppCatalogEntryV2, AppIconPayload, AppLaunchStatus, AppWindowInputEvent, AppWindowPauseReason,
    FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2, FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_CURSOR_PRESENTATION,
    FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE, FEAT_REMOTE_FILE_OFFER,
    FEAT_STANDALONE_APP, FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH,
    FEAT_STANDALONE_LIVE_PREVIEW, FEAT_SYSTEM_CONTROL_TRACKED_ACK, FEAT_TRAVERSAL_V2,
    FEAT_WEBRTC_SIGNAL, KNOWN_FEATURE_BITS, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES,
    MAX_DIAG_PROBE_PAYLOAD_BYTES, MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MobileViewportFitParams, OfferedRemoteFile, P2pUpgradeMessage,
    PeerCapabilitiesExtInfo, PunchMode, RemoteAppWindowCommand, RemoteAppWindowDescriptor,
    RemoteAppWindowKind, RemoteAppWindowState, VirtualClipboardTopItem, VirtualClipboardTreeEntry,
    WebRtcSignalKind, fill_xorshift64_payload, negotiate_virtual_files_offer_for_peer,
    validate_wire_virtual_relative_path, xorshift64_payload,
};
pub use crate::control_types::{
    AuthMethod, AuthProof, ClipboardPayload, CodecCapabilities, CursorShapeUpdate,
    DisplayDescriptor, DisplayModeDescriptor, HandshakeHello, HostPlatformCapabilities, IdrReason,
    InstalledAppDescriptor, RemotePowerAction, StreamNegotiation, SystemControlKind,
};
pub use crate::cursor::{
    CursorBitmap, CursorPresentationUpdate, CursorStateUpdate, CursorStreamScope,
    MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
};
use crate::{error::ProtocolError, input::ReliableInputEvent};

/// Plane 0 单条控制帧长度上限（4 MiB），足以覆盖大图剪贴板与光标图像同时防止 OOM。
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// 当前 `ControlMessage` 最后一个已知变体的 0-based `postcard` 判别子序号。
/// 以后每次在末尾追加新变体时同步递增，供 `try_decode_control_frame_tolerant` 精确区分「新版未知变体」与「已知变体内部载荷损坏」。
pub const MAX_CONTROL_MESSAGE_DISCRIMINANT: u32 = 75;
const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 0 可靠控制消息枚举，使用 4 字节大端长度前缀 + `postcard` 编码。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello(HandshakeHello),
    AuthChallenge {
        nonce: [u8; 32],
        methods: Vec<AuthMethod>,
    },
    AuthResponse(AuthProof),
    AuthResult {
        accepted: bool,
        reason: Option<String>,
        granted_mode: AccessMode,
    },
    NegotiateStream(StreamNegotiation),
    UpdateProfile(StreamProfile),
    RequestIdr {
        display_id: u16,
        reason: IdrReason,
    },
    DisplayTopology(Vec<DisplayDescriptor>),
    SwitchDisplay {
        display_id: u16,
    },
    RequestVirtualDisplay {
        width: u32,
        height: u32,
        refresh_hz: u16,
        make_primary: bool,
    },
    /// 按槽位挂载或更新虚拟显示器（扩展虚拟屏上限 3 块、物理+虚拟总屏上限 5 块，或独占超级屏模式）。
    AttachVirtualDisplay {
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
        mode: VirtualDisplayMode,
    },
    /// 单独拔除并销毁指定 `display_id` 的虚拟显示器，不影响其他已挂载虚拟屏或主屏。
    DetachVirtualDisplay {
        display_id: u16,
    },
    RestoreDisplays,
    /// 单连接多屏独立分窗：在同一会话内订阅额外显示器的独立视频流。
    SubscribeDisplay {
        display_id: u16,
        profile: StreamProfile,
    },
    /// 关闭拆出的独立副屏窗口时退订该显示器视频流，不断开主会话也不触发自动锁屏。
    UnsubscribeDisplay {
        display_id: u16,
    },
    CursorShape(CursorShapeUpdate),
    InputReliable(ReliableInputEvent),
    ClipboardUpdate(ClipboardPayload),
    PrivacyScreen {
        enabled: bool,
    },
    LockRemoteInput {
        locked: bool,
    },
    PowerAction(RemotePowerAction),
    SessionClosing {
        reason: String,
    },
    Ping {
        seq: u64,
        client_ts_us: u64,
    },
    Pong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
    },
    MuteHostAudio {
        muted: bool,
    },
    HostInfo {
        host_os: DeviceOs,
        host_name: String,
        capabilities: HostPlatformCapabilities,
    },
    SystemControlAck {
        action: SystemControlKind,
        accepted: bool,
        detail: Option<String>,
    },
    SetPrivacyMode {
        mode: PrivacyScreenMode,
    },
    SetRestoreHostAudio {
        restore_on_disconnect: bool,
    },
    /// 切换主控端本地麦克风向被控端成对虚拟声卡的直通注入（无虚拟声卡时拒绝，不降级公放）。
    SetMicPassthrough {
        enabled: bool,
    },
    SetHardwareCodec {
        enabled: bool,
    },
    ListDisplayModes {
        display_id: u16,
    },
    DisplayModesList {
        display_id: u16,
        modes: Vec<DisplayModeDescriptor>,
    },
    SetDisplayMode {
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    SetDisplayScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// 调节指定远端显示器的系统 DPI 缩放比例（100% / 125% / 150% / 175% / 200%）。
    SetDisplayDpiScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// 仅针对本次远控会话强制切换加密安全中转连接（Relay）以改善弱网跨网丢包卡顿。
    SetForceRelay {
        enabled: bool,
    },
    /// 热切换被控端系统音频环回采集的目标输出设备（`None` 表示跟随系统默认播放设备）。
    SelectAudioOutputDevice {
        device_id: Option<String>,
    },
    /// 热切换被控端接收主控麦克风注入的目标输入/虚拟声卡设备（`None` 表示自动优选默认虚拟麦）。
    SelectAudioInputDevice {
        device_id: Option<String>,
    },
    /// 被控端音频输出/输入设备热插拔列表更新通知。
    AudioDevicesUpdated {
        output_devices: Vec<AudioDeviceBrief>,
        input_devices: Vec<AudioDeviceBrief>,
    },
    ListInstalledApps,
    InstalledAppsList {
        apps: Vec<InstalledAppDescriptor>,
    },
    LaunchRemoteApp {
        name: String,
        executable_path: String,
        args: Vec<String>,
    },
    /// 切换主控端通过被控端扬声器实时发声的显式语音对讲通道（与 `SetMicPassthrough` 互斥）。
    SetVoiceIntercom {
        enabled: bool,
    },
    /// 请求被控端安装或启用高权限系统服务以解除 UIPI / 安全桌面键鼠输入拦截
    /// （回执使用结构化 `SystemControlKind::EnableHostService` 或 `SystemControlKind::HostServiceTakeover`）。
    RequestInputElevation,
    // ===== v3 扩展变体（只许在此之后继续末尾追加；发送方须先确认对端 `feature_bits` 声明支持） =====
    /// 扩展能力握手：双端在 `NegotiateStream` 之后各发送一次，声明特性位、真实硬编状态与采集后端。
    PeerCapabilitiesExt {
        feature_bits: u64,
        hw_encode: bool,
        capture_backend: String,
    },
    /// 无感链路诊断探针请求：主控端携带发送时间戳、期望回显字节数与上行测速填充。
    DiagProbeRequest {
        probe_id: u64,
        client_send_us: u64,
        echo_bytes: u32,
        uplink_payload: Vec<u8>,
    },
    /// 无感链路诊断探针响应：回显时间戳、被控端网络/采集环境快照与下行测速填充。
    DiagProbeResponse {
        probe_id: u64,
        client_send_us: u64,
        host_env: PeerNetEnvSnapshot,
        downlink_payload: Vec<u8>,
    },
    /// 被控端复制了文件：主控端可据此挂载虚拟文件实现本地直粘/拖出（内容经 Plane 3 按需拉取）。
    RemoteFilesOffered {
        offer_id: u64,
        files: Vec<OfferedRemoteFile>,
    },
    /// 移动端请求被控端前台窗口就地适配手机画布（或 `force_restore_all` 一键还原全部窗口）。
    MobileViewportFitRequest {
        enabled: bool,
        canvas_width_pt: u32,
        canvas_height_pt: u32,
        device_pixel_ratio_x100: u16,
        is_tablet: bool,
        font_zoom_delta: i8,
        force_restore_all: bool,
    },
    /// 被控端窗口适配回执（`user_overridden` 表示宿主机前有人手动拖拽，已让出几何控制权）。
    MobileViewportFitAck {
        active: bool,
        user_overridden: bool,
        detail: Option<String>,
    },
    /// 请求被控端增强应用目录（含英文名、运行态与窗口标题，供拼音/首字母搜索）。
    ListAppsCatalogV2,
    /// 被控端增强应用目录响应。
    AppsCatalogV2 {
        apps: Vec<AppCatalogEntryV2>,
    },
    /// WebRTC P2P 升级信令（SDP / ICE 候选 / 升级就绪 / 回退中继），浏览器恒为 offerer。
    WebRtcSignal {
        kind: WebRtcSignalKind,
        payload: String,
        mid: Option<String>,
        mline_index: Option<u16>,
    },
    /// 双向虚拟文件与文件夹目录树剪贴板供给（C↔H 对称，`withdrawn = true` 或空列表表示撤回远端虚拟文件挂载）。
    ClipboardVirtualFilesOffer {
        offer_id: u64,
        withdrawn: bool,
        top_items: Vec<VirtualClipboardTopItem>,
        entries: Vec<VirtualClipboardTreeEntry>,
        total_file_count: Option<u32>,
        total_bytes: Option<u64>,
    },
    /// 带外 P2P 升级信令仅可发往声明了对应能力位的对端。
    P2pUpgradeSignal(P2pUpgradeMessage),
    SessionReconnectClaim {
        logical_session_id: uuid::Uuid,
        session_generation: u64,
    },
    GetAppIcons {
        paths: Vec<String>,
    },
    AppIconsResponse {
        icons: Vec<AppIconPayload>,
    },
    AppLaunchOrAttach {
        request_id: u64,
        app_id: String,
        executable_path: String,
        args: Vec<String>,
        target_window_id: Option<u64>,
    },
    AppLaunchResult {
        request_id: u64,
        status: AppLaunchStatus,
        windows: Vec<RemoteAppWindowDescriptor>,
        message: Option<String>,
    },
    AppWindowCatalogUpdate {
        windows: Vec<RemoteAppWindowDescriptor>,
    },
    AppWindowStreamBound {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        width: u32,
        height: u32,
        dpi_scale_percent: u16,
    },
    AppWindowCommand {
        window_id: u64,
        generation: u64,
        command: RemoteAppWindowCommand,
    },
    AppWindowInput {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        event: AppWindowInputEvent,
    },
    AppWindowPauseNotice {
        window_id: u64,
        generation: u64,
        reason: AppWindowPauseReason,
    },
    AppCancelLaunch {
        request_id: u64,
    },
    AppReattach {
        request_id: u64,
        app_id: String,
        executable_path: String,
    },
    ListStandaloneApps {
        request_id: u64,
    },
    StandaloneApps {
        request_id: u64,
        apps: Vec<AppCatalogEntryV2>,
        error: Option<String>,
    },
    /// 带操作序号的隐私屏模式请求（仅向声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK` 的新端发送）。
    TrackedSetPrivacyMode {
        mode: PrivacyScreenMode,
        request_seq: u64,
    },
    /// 带操作序号的物理键鼠锁定请求（仅向声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK` 的新端发送）。
    TrackedLockRemoteInput {
        locked: bool,
        request_seq: u64,
    },
    /// 系统控制带序号回执：回传实际生效模式、物理输入锁真实状态与恢复责任，供主控端对账。
    SystemControlAckTracked {
        action: SystemControlKind,
        request_seq: u64,
        accepted: bool,
        effective_privacy_mode: PrivacyScreenMode,
        input_locked: bool,
        recovery_pending: bool,
        detail: Option<String>,
    },
    /// 带输入连续 epoch 的单应用输入；仅在两端协商 `FEAT_STANDALONE_INPUT_EPOCH` 后使用。
    AppWindowInputEpoch {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        input_epoch: u64,
        event: AppWindowInputEvent,
    },
    /// 光标采集/呈现迁移通知（判别子 74），仅向声明新能力的对端发送。
    CursorPresentationChanged(CursorPresentationUpdate),
    /// 按流隔离的光标位置、可见性与形状状态（判别子 75）。
    CursorState(CursorStateUpdate),
}

impl ControlMessage {
    /// 返回该消息依赖的扩展特性位（基础消息返回 `0`），供发送方按对端 `feature_bits` 门控，
    /// 避免向未声明支持的旧版对端发送其无法解码的扩展变体。
    pub fn required_feature_bit(&self) -> u64 {
        match self {
            Self::DiagProbeRequest { .. } | Self::DiagProbeResponse { .. } => FEAT_DIAG_PROBE,
            Self::RemoteFilesOffered { .. } => FEAT_REMOTE_FILE_OFFER,
            Self::MobileViewportFitRequest { .. } | Self::MobileViewportFitAck { .. } => {
                FEAT_MOBILE_VIEWPORT_FIT
            }
            Self::ListAppsCatalogV2 | Self::AppsCatalogV2 { .. } => FEAT_APPS_CATALOG_V2,
            Self::WebRtcSignal { .. } => FEAT_WEBRTC_SIGNAL,
            Self::ClipboardVirtualFilesOffer { .. } => FEAT_BIDIR_VIRTUAL_FILE_TREE,
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer { .. }
                | P2pUpgradeMessage::TraversalV2Answer { .. }
                | P2pUpgradeMessage::TraversalV2Plan { .. }
                | P2pUpgradeMessage::TraversalV2Ready { .. },
            ) => FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2,
            Self::P2pUpgradeSignal(_) => FEAT_OOB_P2P_UPGRADE,
            Self::GetAppIcons { .. } | Self::AppIconsResponse { .. } => FEAT_APP_ICONS,
            Self::ListStandaloneApps { .. } | Self::StandaloneApps { .. } => {
                FEAT_STANDALONE_APP_CATALOG
            }
            Self::SessionReconnectClaim { .. }
            | Self::AppLaunchOrAttach { .. }
            | Self::AppLaunchResult { .. }
            | Self::AppWindowCatalogUpdate { .. }
            | Self::AppWindowStreamBound { .. }
            | Self::AppWindowCommand { .. }
            | Self::AppWindowInput { .. }
            | Self::AppWindowPauseNotice { .. }
            | Self::AppCancelLaunch { .. }
            | Self::AppReattach { .. } => FEAT_STANDALONE_APP,
            Self::TrackedSetPrivacyMode { .. }
            | Self::TrackedLockRemoteInput { .. }
            | Self::SystemControlAckTracked { .. } => FEAT_SYSTEM_CONTROL_TRACKED_ACK,
            Self::AppWindowInputEpoch { .. } => FEAT_STANDALONE_INPUT_EPOCH,
            Self::CursorPresentationChanged(_) | Self::CursorState(_) => FEAT_CURSOR_PRESENTATION,
            _ => 0,
        }
    }

    /// 编解码共用载荷预算，限制单图和批量大小，避免目录请求放大。
    fn validate_extension_limits(&self) -> Result<(), ProtocolError> {
        let check = |actual: usize, max: usize| {
            if actual > max {
                Err(ProtocolError::PayloadTooLarge { max, actual })
            } else {
                Ok(())
            }
        };
        match self {
            Self::GetAppIcons { paths } => {
                check(paths.len(), MAX_APP_ICONS)?;
                paths
                    .iter()
                    .try_for_each(|path| check(path.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppIconsResponse { icons } => {
                check(icons.len(), MAX_APP_ICONS)?;
                for icon in icons {
                    check(icon.path.len(), MAX_APP_PATH_BYTES)?;
                    check(icon.png_bytes.len(), MAX_APP_ICON_BYTES)?;
                }
                Ok(())
            }
            Self::AppReattach {
                app_id,
                executable_path,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)
            }
            Self::AppLaunchOrAttach {
                app_id,
                executable_path,
                args,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)?;
                check(args.len(), 128)?;
                args.iter()
                    .try_for_each(|arg| check(arg.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppLaunchResult { windows, .. } | Self::AppWindowCatalogUpdate { windows } => {
                check(windows.len(), 256)
            }
            Self::AppWindowInput {
                event: AppWindowInputEvent::Text { text },
                ..
            }
            | Self::AppWindowInputEpoch {
                event: AppWindowInputEvent::Text { text },
                ..
            } => check(text.len(), 64 * 1024),
            Self::DiagProbeRequest {
                echo_bytes,
                uplink_payload,
                ..
            } => {
                check(uplink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES)?;
                check(*echo_bytes as usize, MAX_DIAG_PROBE_PAYLOAD_BYTES)
            }
            Self::DiagProbeResponse {
                downlink_payload, ..
            } => check(downlink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES),
            Self::ClipboardVirtualFilesOffer {
                top_items, entries, ..
            } => {
                check(top_items.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                check(entries.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                for top in top_items {
                    validate_wire_virtual_relative_path(&top.name)?;
                    if top.name.contains('/') {
                        return Err(ProtocolError::InvalidPayload {
                            reason: format!("顶层虚拟剪贴板条目名称不得含斜杠：{}", top.name),
                        });
                    }
                }
                for entry in entries {
                    validate_wire_virtual_relative_path(&entry.relative_path)?;
                }
                Ok(())
            }
            Self::CursorShape(cursor) => cursor.validate(),
            Self::CursorState(cursor) => cursor
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload { reason }),
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::Offer {
                    direct_candidates, ..
                }
                | P2pUpgradeMessage::Answer {
                    direct_candidates, ..
                },
            ) => {
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "直连候选地址为空".to_owned(),
                        });
                    }
                    check(candidate.len(), crate::control_ext::MAX_CANDIDATE_BYTES)?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::Abort { reason, .. }) => {
                check(reason.len(), MAX_P2P_UPGRADE_REASON_BYTES)
            }
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer {
                    profile,
                    direct_candidates,
                    ..
                }
                | P2pUpgradeMessage::TraversalV2Answer {
                    profile,
                    direct_candidates,
                    ..
                },
            ) => {
                if profile.observed_public_addrs.len() > nndesk_domain::MAX_OBSERVED_PUBLIC_ADDRS {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "NAT 观测地址数量超出上限".to_owned(),
                    });
                }
                for addr in &profile.observed_public_addrs {
                    if addr.port() == 0
                        || addr.ip().is_unspecified()
                        || addr.ip().is_multicast()
                        || addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
                    {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "NAT 观测地址无效".to_owned(),
                        });
                    }
                }
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "直连候选地址为空".to_owned(),
                        });
                    }
                    check(candidate.len(), crate::control_ext::MAX_CANDIDATE_BYTES)?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV2Plan { plan, .. }) => plan
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload {
                    reason: reason.to_owned(),
                }),
            _ => Ok(()),
        }
    }
}

/// 将 `ControlMessage` 编码为带 4 字节大端长度前缀的线缆帧，并强制检查上限。
pub fn encode_control_frame(message: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    message.validate_extension_limits()?;
    let payload =
        postcard::to_allocvec(message).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从完整单帧字节切片解码 `ControlMessage`，拒绝截断与尾随多余字节。
pub fn decode_control_frame(bytes: &[u8]) -> Result<ControlMessage, ProtocolError> {
    match try_decode_control_frame(bytes)? {
        Some((message, consumed)) if consumed == bytes.len() => Ok(message),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "控制帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: expected_frame_len(bytes),
            actual: bytes.len(),
        }),
    }
}

/// 面向流式缓冲区的非破坏性尝试解码：半包返回 `Ok(None)`，完整包返回 `Ok(Some((msg, consumed)))`。
pub fn try_decode_control_frame(
    bytes: &[u8],
) -> Result<Option<(ControlMessage, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let message: ControlMessage = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    message.validate_extension_limits()?;
    Ok(Some((message, total)))
}

/// 面向新旧版本混跑的容错流式解码：与 `try_decode_control_frame` 相同，但当完整帧内出现
/// 本端不认识的枚举标签（对端新版末尾追加的变体，`postcard` 报 `DeserializeBadEnum`）时，
/// 返回 `Ok(Some((None, consumed)))`，调用方据 `consumed` 精确跳过该帧并记录告警，绝不断开整条会话。
///
/// 约束：长度前缀超限、截断以外的其他编解码错误仍按原样返回 `Err`，防止把真正的损坏数据当作未知变体吞掉。
pub fn try_decode_control_frame_tolerant(
    bytes: &[u8],
) -> Result<Option<(Option<ControlMessage>, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let payload = &bytes[LENGTH_PREFIX_BYTES..total];
    match postcard::from_bytes::<ControlMessage>(payload) {
        Ok(message) => {
            message.validate_extension_limits()?;
            Ok(Some((Some(message), total)))
        }
        // 注意：`serde_derive` 为 enum 生成的 `Visitor::visit_u64` 遇到超界判别子时调用
        // `de::Error::invalid_value`，在 `postcard` 1.x 中映射为 `SerdeDeCustom` 而非 `DeserializeBadEnum`；
        // 因此必须联合首部 LEB128 判别子 `> MAX_CONTROL_MESSAGE_DISCRIMINANT` 精确放行未知新变体，同时拒绝已知变体的损坏载荷。
        Err(postcard::Error::DeserializeBadEnum | postcard::Error::SerdeDeCustom)
            if peek_postcard_varint_u32(payload)
                .is_some_and(|tag| tag > MAX_CONTROL_MESSAGE_DISCRIMINANT) =>
        {
            Ok(Some((None, total)))
        }
        Err(err) => Err(ProtocolError::Codec(err.to_string())),
    }
}

/// 无分配读取 `postcard` 载荷首部的 LEB128 `u32` 枚举判别子（最多 5 字节）。
fn peek_postcard_varint_u32(payload: &[u8]) -> Option<u32> {
    let mut out = 0_u32;
    for (i, &byte) in payload.iter().take(5).enumerate() {
        let low = u32::from(byte & 0x7F);
        if i == 4 && (byte & 0xF0) != 0 {
            return None;
        }
        out |= low << (7 * i);
        if (byte & 0x80) == 0 {
            return Some(out);
        }
    }
    None
}

/// 计算长度前缀指示的完整帧长度，供报错信息给出准确期望值。
fn expected_frame_len(bytes: &[u8]) -> usize {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        LENGTH_PREFIX_BYTES
    } else {
        let len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
        LENGTH_PREFIX_BYTES.saturating_add(len)
    }
}
