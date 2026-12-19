//! Plane 0 v3 扩展能力值类型：扩展特性位、远端文件供给、移动端窗口适配参数、增强应用目录、
//! WebRTC 信令类型，以及诊断测速用 `xorshift64` 确定性抗压缩填充纯函数。
//!
//! 这些类型只出现在 `ControlMessage` 末尾追加的扩展变体中；一经发布同样严禁增删改字段。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{control::ControlMessage, error::ProtocolError};

/// 特性位：支持无感链路诊断探针 `DiagProbeRequest` / `DiagProbeResponse`。
pub const FEAT_DIAG_PROBE: u64 = 1 << 0;
/// 特性位：支持被控端复制文件供给 `RemoteFilesOffered`。
pub const FEAT_REMOTE_FILE_OFFER: u64 = 1 << 1;
/// 特性位：支持移动端窗口就地适配 `MobileViewportFitRequest` / `MobileViewportFitAck`。
pub const FEAT_MOBILE_VIEWPORT_FIT: u64 = 1 << 2;
/// 特性位：支持增强应用目录 `ListAppsCatalogV2` / `AppsCatalogV2`。
pub const FEAT_APPS_CATALOG_V2: u64 = 1 << 3;
/// 特性位：支持 WebRTC P2P 升级信令 `WebRtcSignal`。
pub const FEAT_WEBRTC_SIGNAL: u64 = 1 << 4;
/// 特性位：支持双向虚拟文件/文件夹目录树剪贴板供给 `ClipboardVirtualFilesOffer` 与 8 MiB 窗口流请求 `StreamRangeRequest`。
pub const FEAT_BIDIR_VIRTUAL_FILE_TREE: u64 = 1 << 5;
/// 特性位：双方可经既有控制流协商带外 UDP 直连升级。
pub const FEAT_OOB_P2P_UPGRADE: u64 = 1 << 6;
pub const FEAT_STANDALONE_APP: u64 = 1 << 7;
pub const FEAT_APP_ICONS: u64 = 1 << 8;
/// 特性位：支持按宿主单应用启动规则筛选的独立应用目录。
pub const FEAT_STANDALONE_APP_CATALOG: u64 = 1 << 9;
/// 特性位：双方先交换当前套接字 NAT 观测再提交协同打洞计划（Traversal V2）。
pub const FEAT_TRAVERSAL_V2: u64 = 1 << 10;
/// 特性位：独立应用支持软暂停保活与实时画幅预览，暂停软提示不销毁视频流。
pub const FEAT_STANDALONE_LIVE_PREVIEW: u64 = 1 << 11;
/// 特性位：系统控制支持请求序号关联、实际生效模式与恢复责任回传。
pub const FEAT_SYSTEM_CONTROL_TRACKED_ACK: u64 = 1 << 12;
/// 独立应用输入携带连续重绑 epoch，过期释放不会跨终止边界误伤新持键。
pub const FEAT_STANDALONE_INPUT_EPOCH: u64 = 1 << 13;
/// 光标呈现协商与按流状态同步能力；暂不并入 `KNOWN_FEATURE_BITS`，由组合根接线后显式宣告。
pub const FEAT_CURSOR_PRESENTATION: u64 = 1 << 14;
/// 当前版本已定义的全部特性位（未来新增位只许追加更高位）。
pub const KNOWN_FEATURE_BITS: u64 = FEAT_DIAG_PROBE
    | FEAT_REMOTE_FILE_OFFER
    | FEAT_MOBILE_VIEWPORT_FIT
    | FEAT_APPS_CATALOG_V2
    | FEAT_WEBRTC_SIGNAL
    | FEAT_BIDIR_VIRTUAL_FILE_TREE
    | FEAT_OOB_P2P_UPGRADE
    | FEAT_STANDALONE_APP
    | FEAT_APP_ICONS
    | FEAT_STANDALONE_APP_CATALOG
    | FEAT_TRAVERSAL_V2
    | FEAT_STANDALONE_LIVE_PREVIEW
    | FEAT_SYSTEM_CONTROL_TRACKED_ACK
    | FEAT_STANDALONE_INPUT_EPOCH;

pub const MAX_APP_ICONS: usize = 32;
pub const MAX_APP_ICON_BYTES: usize = 64 * 1024;
pub const MAX_APP_PATH_BYTES: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppIconPayload {
    pub path: String,
    pub png_bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppLaunchStatus {
    Attached,
    StartedAndAttached,
    MultipleCandidates,
    Cancelled,
    Rejected,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowKind {
    Main,
    Secondary,
    ModalDialog,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowState {
    Streaming,
    PausedMinimized,
    PausedBudget,
    PausedBlocked,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppWindowDescriptor {
    pub window_id: u64,
    pub parent_window_id: Option<u64>,
    pub app_id: String,
    pub title: String,
    pub kind: RemoteAppWindowKind,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale_percent: u16,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub stream_slot: Option<u16>,
    pub generation: u64,
    pub state: RemoteAppWindowState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowCommand {
    Focus,
    Restore,
    Resize {
        width: u32,
        height: u32,
        commit: bool,
    },
    RestoreOriginalBounds,
    Detach,
    CloseRemoteHint,
    RequestIdr,
}

/// 坐标只在绑定窗口内归一化，不允许注入相对位移或另选桌面显示器。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowInputEvent {
    Pointer {
        pos: crate::NormalizedCoord,
    },
    Button {
        pos: crate::NormalizedCoord,
        button: crate::MouseButton,
        state: crate::KeyState,
    },
    Wheel {
        pos: crate::NormalizedCoord,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: crate::KeyState,
        modifiers: crate::ModifierFlags,
    },
    Text {
        text: String,
    },
    ReleaseAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowPauseReason {
    Minimized,
    Occluded,
    FocusLost,
    UacOrSecureDesktop,
    Locked,
    BudgetSuspended,
    CaptureError,
}

/// 限制一次协商可以提交的候选地址数，约束对端探测开销。
pub const MAX_P2P_UPGRADE_CANDIDATES: usize = 32;
pub(crate) const MAX_CANDIDATE_BYTES: usize = 96;
/// 按 UTF-8 字节限制终止原因，以免诊断文本挤占控制流。
pub const MAX_P2P_UPGRADE_REASON_BYTES: usize = 256;

/// 双方协商的带外探测方式；枚举顺序属于线缆契约。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PunchMode {
    #[default]
    ConeDirect,
    LinearStride,
    BirthdaySpray,
}

/// 同一轮协商共享随机标识与对端证书指纹；就绪与实际切换分离，避免单侧抢先切流。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum P2pUpgradeMessage {
    Offer {
        session_nonce: u64,
        nat_kind: nndesk_domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Answer {
        session_nonce: u64,
        nat_kind: nndesk_domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Ready {
        session_nonce: u64,
    },
    DirectSwitchReady {
        session_nonce: u64,
        switch_epoch: u32,
    },
    Abort {
        session_nonce: u64,
        #[serde(deserialize_with = "deserialize_bounded_reason")]
        reason: String,
    },
    /// 累计确认已交付的业务帧，以便断路时只重放未确认尾部。
    ControlReceipt {
        session_nonce: u64,
        delivered: u64,
    },
    /// 主路径上紧跟重放尾部，接收方跳过已交付但确认尚在途的前缀。
    ResumePrimary {
        session_nonce: u64,
        acknowledged: u64,
    },
    /// Traversal V2：携带本轮实际打洞套接字的新鲜 NAT 观测与直连候选（仅双端均声明 V2 时发送）。
    TraversalV2Offer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: nndesk_domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 应答：提交应答侧新鲜观测，随后由发起方计算并下发明确计划。
    TraversalV2Answer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: nndesk_domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 计划：在双方观测齐备后确定角色、策略与速率/套接字预算。
    TraversalV2Plan {
        session_nonce: u64,
        plan: nndesk_domain::TraversalPlan,
    },
    /// Traversal V2 就绪：应答方已按计划完成套接字准备，可同时开始打洞。
    TraversalV2Ready {
        session_nonce: u64,
    },
}

struct BoundedText(std::ops::RangeInclusive<usize>);

impl serde::de::Visitor<'_> for BoundedText {
    type Value = String;

    /// 共用字节范围描述，让解码诊断与实际限制保持一致。
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "UTF-8 字节数在 {:?} 范围内的文本", self.0)
    }

    /// postcard 提供借用切片，其他格式可传临时文本，两者均在复制前校验。
    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<String, E> {
        if !self.0.contains(&text.len()) {
            return Err(E::invalid_length(text.len(), &self));
        }
        Ok(text.to_owned())
    }
}

/// 终止原因允许空文本，与发送端使用同一字节预算。
fn deserialize_bounded_reason<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    de.deserialize_str(BoundedText(0..=MAX_P2P_UPGRADE_REASON_BYTES))
}

struct CandidateAt(usize);

impl<'de> serde::de::DeserializeSeed<'de> for CandidateAt {
    type Value = String;

    /// 未知长度序列可在第 32 项后正常结束，但出现第 33 项时连文本都不读取。
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<String, D::Error> {
        if self.0 >= MAX_P2P_UPGRADE_CANDIDATES {
            return Err(serde::de::Error::custom("直连候选过多"));
        }
        de.deserialize_str(BoundedText(1..=MAX_CANDIDATE_BYTES))
    }
}

/// 数量提示和逐项检查并用，未知长度的序列也只能分配协议预算内的候选。
fn deserialize_bounded_candidates<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<String>, D::Error> {
    struct Candidates;
    impl<'de> serde::de::Visitor<'de> for Candidates {
        type Value = Vec<String>;

        /// 让非 postcard 的诊断工具也能说明失败字段。
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("有界直连候选列表")
        }

        /// postcard 字符串可直接借用，只在元素数量和字节长度均合法后申请所有权。
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let hint = seq.size_hint().unwrap_or(0);
            if hint > MAX_P2P_UPGRADE_CANDIDATES {
                return Err(serde::de::Error::custom("直连候选过多"));
            }
            let mut candidates = Vec::with_capacity(hint);
            while let Some(candidate) = seq.next_element_seed(CandidateAt(candidates.len()))? {
                candidates.push(candidate);
            }
            Ok(candidates)
        }
    }
    de.deserialize_seq(Candidates)
}

/// 单次虚拟文件目录树供给允许携带的最大条目数，防止异常目录树撑爆 4 MiB 控制帧。
pub const MAX_VIRTUAL_FILE_TREE_ENTRIES: usize = 32_768;

/// 诊断探针单向测速填充上限（512 KiB），远低于 4 MiB 控制帧上限，避免挤占 Plane 0。
pub const MAX_DIAG_PROBE_PAYLOAD_BYTES: usize = 512 * 1024;

/// 被控端剪贴板中可供主控端按需拉取的单个远端文件描述。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct OfferedRemoteFile {
    /// 仅文件名（不含目录），主控端落盘前仍须净化防路径穿越。
    pub file_name: String,
    /// 被控端绝对路径，主控端经 Plane 3 `FileTransferFrame::DownloadRequest` 拉取时原样回传。
    pub remote_path: String,
    pub size_bytes: u64,
}

/// 双向虚拟文件剪贴板供给中的顶层条目摘要（供状态胶囊文案与 macOS `NSPasteboardItem` 槽位构建使用）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTopItem {
    /// 经过单级文件名净化的顶层文件或文件夹名（不含任何路径分隔符）。
    pub name: String,
    /// `true` 表示顶层文件夹，`false` 表示顶层普通文件。
    pub is_dir: bool,
}

/// 双向虚拟文件剪贴板目录树节点（目录先序排列，统一使用 `/` 分隔净化后的安全相对路径）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTreeEntry {
    /// 相对于复制根目录的安全相对路径（`/` 分隔，严禁前导 `/`、`\`、`..`、盘符或 NUL）。
    pub relative_path: String,
    /// 发送端本地源路径（普通文件在接收端发起 `StreamRangeRequest` / `DownloadRequest` 时原样回传）。
    pub remote_path: String,
    /// `true` 表示文件夹（含空目录），`false` 表示普通文件。
    pub is_dir: bool,
    /// 普通文件声明字节数；目录恒为 `0`。
    pub size_bytes: u64,
    /// 最近修改时间（Unix 纪元秒，未知时为 `None`）。
    pub modified_unix_secs: Option<u64>,
}

/// 校验线缆层虚拟剪贴板相对路径是否满足零穿越安全契约（编解码双侧共用）。
///
/// 设计原因：在协议编解码入口直接拦截 `..`、反斜杠、前导/尾随 `/`、盘符 `:` 与控制字符，
/// 从源头保证任何通过解码的 `VirtualClipboardTreeEntry` 都不具备越出粘贴目标目录的路径成分。
pub fn validate_wire_virtual_relative_path(relative_path: &str) -> Result<(), ProtocolError> {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\\')
        || relative_path.contains('\0')
    {
        return Err(ProtocolError::InvalidPayload {
            reason: format!("虚拟文件目录树相对路径格式非法：{relative_path}"),
        });
    }
    for segment in relative_path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains(':')
            || segment.chars().any(|ch| (ch as u32) < 0x20 || ch == '\x7f')
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!("虚拟文件目录树相对路径包含禁止段：{relative_path}"),
            });
        }
    }
    Ok(())
}

/// 按对端协商能力将虚拟文件目录树供给自动协商或降级为对端可安全解码的 `ControlMessage`。
///
/// 取舍与兼容契约：
/// - 对端声明 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 时：直接生成支持文件夹、空目录与空列表撤回的 `ClipboardVirtualFilesOffer`；
/// - 对端未声明该位但支持旧版 `FEAT_REMOTE_FILE_OFFER`（旧版主控端/移动端）且方向为 `host_to_viewer = true` 时：
///   仅筛选**顶层普通文件**（`!is_dir` 且 `relative_path` 绝不含 `/` 或 `\`）降级为 `RemoteFilesOffered`，
///   彻底杜绝向旧端发送未知枚举变体或注入带路径分隔符的 `file_name`；若仅含文件夹或无法安全降级则返回 `None`。
pub fn negotiate_virtual_files_offer_for_peer(
    peer_caps: &PeerCapabilitiesExtInfo,
    host_to_viewer: bool,
    offer_id: u64,
    withdrawn: bool,
    top_items: Vec<VirtualClipboardTopItem>,
    entries: Vec<VirtualClipboardTreeEntry>,
    stats: (Option<u32>, Option<u64>),
) -> Option<ControlMessage> {
    if peer_caps.supports(FEAT_BIDIR_VIRTUAL_FILE_TREE) {
        let is_withdrawn = withdrawn || (top_items.is_empty() && entries.is_empty());
        return Some(ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn: is_withdrawn,
            top_items: if is_withdrawn { Vec::new() } else { top_items },
            entries: if is_withdrawn { Vec::new() } else { entries },
            total_file_count: if is_withdrawn { None } else { stats.0 },
            total_bytes: if is_withdrawn { None } else { stats.1 },
        });
    }

    if host_to_viewer && peer_caps.supports(FEAT_REMOTE_FILE_OFFER) {
        if withdrawn || entries.is_empty() {
            return Some(ControlMessage::RemoteFilesOffered {
                offer_id,
                files: Vec::new(),
            });
        }
        let legacy_files: Vec<OfferedRemoteFile> = entries
            .into_iter()
            .filter(|entry| {
                !entry.is_dir
                    && !entry.relative_path.is_empty()
                    && !entry.relative_path.contains('/')
                    && !entry.relative_path.contains('\\')
                    && entry.relative_path != "."
                    && entry.relative_path != ".."
                    && !entry.relative_path.contains(':')
            })
            .map(|entry| OfferedRemoteFile {
                file_name: entry.relative_path,
                remote_path: entry.remote_path,
                size_bytes: entry.size_bytes,
            })
            .collect();
        if legacy_files.is_empty() {
            return None;
        }
        return Some(ControlMessage::RemoteFilesOffered {
            offer_id,
            files: legacy_files,
        });
    }

    None
}

/// 增强应用目录条目（V2）：在 `InstalledAppDescriptor` 基础上补充英文名、运行态与可见窗口标题。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AppCatalogEntryV2 {
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

/// WebRTC P2P 升级信令类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum WebRtcSignalKind {
    /// SDP Offer（浏览器/主控端 → 被控端），`payload` 为完整 SDP。
    Offer,
    /// SDP Answer（被控端 → 主控端），`payload` 为完整 SDP。
    Answer,
    /// Trickle ICE 候选，`payload` 为 `candidate:...` 行，`mid` / `mline_index` 标识所属媒体段。
    IceCandidate,
    /// ICE 候选收集结束。
    EndOfCandidates,
    /// 三条 DataChannel 均已打开，可把媒体切到 P2P 通道（`payload` 可附路径描述）。
    UpgradeReady,
    /// ICE 失败或断开，回退 iroh-relay QUIC 四平面（`payload` 为原因）。
    FallbackRelay,
}

/// 扩展能力握手内容（`ControlMessage::PeerCapabilitiesExt` 的值对象形态，便于在会话状态中存储）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PeerCapabilitiesExtInfo {
    pub feature_bits: u64,
    pub hw_encode: bool,
    pub capture_backend: String,
}

impl PeerCapabilitiesExtInfo {
    /// 判断对端是否声明支持指定特性位（`0` 表示基础能力，恒为 `true`）。
    pub fn supports(&self, feature_bit: u64) -> bool {
        feature_bit == 0 || self.feature_bits & feature_bit == feature_bit
    }

    /// 从控制消息中提取扩展能力；非 `PeerCapabilitiesExt` 变体返回 `None`。
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => Some(Self {
                feature_bits: *feature_bits,
                hw_encode: *hw_encode,
                capture_backend: capture_backend.clone(),
            }),
            _ => None,
        }
    }

    /// 转换为待发送的 `ControlMessage::PeerCapabilitiesExt`。
    pub fn to_message(&self) -> ControlMessage {
        ControlMessage::PeerCapabilitiesExt {
            feature_bits: self.feature_bits,
            hw_encode: self.hw_encode,
            capture_backend: self.capture_backend.clone(),
        }
    }
}

/// 移动端窗口就地适配请求参数（`ControlMessage::MobileViewportFitRequest` 的值对象形态，供端口 Trait 传参）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MobileViewportFitParams {
    pub enabled: bool,
    pub canvas_width_pt: u32,
    pub canvas_height_pt: u32,
    pub device_pixel_ratio_x100: u16,
    pub is_tablet: bool,
    pub font_zoom_delta: i8,
    pub force_restore_all: bool,
}

impl MobileViewportFitParams {
    /// 从控制消息中提取窗口适配参数；非 `MobileViewportFitRequest` 变体返回 `None`。
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::MobileViewportFitRequest {
                enabled,
                canvas_width_pt,
                canvas_height_pt,
                device_pixel_ratio_x100,
                is_tablet,
                font_zoom_delta,
                force_restore_all,
            } => Some(Self {
                enabled: *enabled,
                canvas_width_pt: *canvas_width_pt,
                canvas_height_pt: *canvas_height_pt,
                device_pixel_ratio_x100: *device_pixel_ratio_x100,
                is_tablet: *is_tablet,
                font_zoom_delta: *font_zoom_delta,
                force_restore_all: *force_restore_all,
            }),
            _ => None,
        }
    }

    /// 转换为待发送的 `ControlMessage::MobileViewportFitRequest`。
    pub fn to_message(self) -> ControlMessage {
        ControlMessage::MobileViewportFitRequest {
            enabled: self.enabled,
            canvas_width_pt: self.canvas_width_pt,
            canvas_height_pt: self.canvas_height_pt,
            device_pixel_ratio_x100: self.device_pixel_ratio_x100,
            is_tablet: self.is_tablet,
            font_zoom_delta: self.font_zoom_delta,
            force_restore_all: self.force_restore_all,
        }
    }

    /// 计算画布像素尺寸（pt × DPR），DPR 为 0 时按 1.0 处理，结果饱和防溢出。
    pub fn canvas_pixels(&self) -> (u32, u32) {
        let ratio = if self.device_pixel_ratio_x100 == 0 {
            100
        } else {
            u64::from(self.device_pixel_ratio_x100)
        };
        let scale = |pt: u32| u32::try_from(u64::from(pt) * ratio / 100).unwrap_or(u32::MAX);
        (scale(self.canvas_width_pt), scale(self.canvas_height_pt))
    }
}

/// 生成长度为 `len`（饱和到 512 KiB）的 `xorshift64` 确定性伪随机填充。
///
/// 设计原因：测速填充必须不可压缩（防止中继/代理链路上的透明压缩让测速虚高），同时要求
/// 双端可按同一 `seed` 复现以便校验；`seed` 为 0 时替换为固定非零常量（xorshift 零点不动）。
pub fn xorshift64_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0_u8; len.min(MAX_DIAG_PROBE_PAYLOAD_BYTES)];
    fill_xorshift64_payload(seed, &mut buf);
    buf
}

/// 用 `xorshift64` 序列原地填充缓冲区（每 8 字节取一次状态的小端字节），返回最终状态供续写。
pub fn fill_xorshift64_payload(seed: u64, buf: &mut [u8]) -> u64 {
    let mut state = if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    };
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    state
}
