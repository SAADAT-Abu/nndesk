//! 桌面端被控能力扩展（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 根因设计约束（#86 P0-1 / P0-4 / P0-6）：
//! - **UI 渲染期零网络请求**：`read_local_net_env_fast` 与 `read_local_net_probe_fast` 仅读取/刷新本机网卡与内核路由信息
//!   （IPv6 + TUN 虚拟网卡识别），**绝不在 GPUI `render()` 中隐式触发公网 STUN 探测**，避免冷启动离线/沙箱/DNS 受限时刷出虚假告警；
//! - **实测态显式区分**：`CachedEnvSlot` 独立记录 `stun_probed`、探测耗时、公网反射地址与检测时间戳；仅当用户点击
//!   「无感诊断」或被控端收到对端真实 `DiagProbeRequest` 时才执行异步公网 STUN 探测；
//! - **WebRTC P2P 优先回包**：`reply_diag_probe_request` 优先经活跃 `WebRtcSessionSlot` 回传，使浏览器端测得真实 P2P RTT 与下行吞吐。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Local;
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_media::CaptureBackendKind;
use nndesk_protocol::ControlMessage;
use nndesk_transport::{
    IrohPeerTransport, build_diag_probe_response, detect_local_interface_env,
    detect_local_network_env, probe_stun_topology,
};
use nndesk_ui::LocalNetProbeSnapshot;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 桌面内嵌被控端对外声明支持的扩展特性位全集。
pub const HOST_EXT_FEATURE_BITS: u64 =
    nndesk_protocol::KNOWN_FEATURE_BITS | nndesk_protocol::FEAT_CURSOR_PRESENTATION;

/// 能力与 ALPN 监听保持一致，锁屏只影响实时授权而不改变协议支持。
pub fn interactive_app_desktop() -> bool {
    cfg!(windows) && crate::virtual_clip_bridge::is_interactive_desktop_session()
}

/// 每次握手重新检查交互桌面，防止稳定能力位放开锁屏或安全桌面。
pub fn standalone_app_authorized() -> bool {
    standalone_app_authorized_with(
        interactive_app_desktop(),
        crate::host_pumps::app::interactive,
    )
}

/// 把协议支持与实时检查分开注入，确保锁屏时保留能力而拒绝授权。
pub fn standalone_app_authorized_with(
    supported: bool,
    desktop_ready: impl FnOnce() -> bool,
) -> bool {
    supported && desktop_ready()
}

const STATIC_NIC_REFRESH_TTL: Duration = Duration::from_secs(15);
const STUN_ENV_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEnvSlot {
    snapshot: PeerNetEnvSnapshot,
    nic_checked_at: Instant,
    stun_updated_at: Option<Instant>,
    last_probe_ms: Option<u32>,
    reflexive_addr: Option<String>,
    checked_at_label: Option<String>,
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 初始化使用与刷新相同的零发包采样，确保首次展示也包含内核路由信息。
fn env_cache() -> &'static RwLock<CachedEnvSlot> {
    LOCAL_NET_ENV_CACHE.get_or_init(|| {
        let fast = detect_local_interface_env();
        RwLock::new(CachedEnvSlot {
            snapshot: PeerNetEnvSnapshot {
                nat_kind: NatTopologyKind::Unknown,
                has_global_ipv6: fast.has_global_ipv6,
                tun_interface: fast.tun_interface,
                proxy_detected: false,
                hw_encode: false,
                capture_backend: String::new(),
                missing_permissions: Vec::new(),
            },
            nic_checked_at: Instant::now(),
            stun_updated_at: None,
            last_probe_ms: None,
            reflexive_addr: None,
            checked_at_label: None,
        })
    })
}

/// 将 `nndesk-media` 的屏幕采集后端枚举映射为面向协议与诊断面板的精简短标签。
pub const fn capture_backend_short_label(kind: CaptureBackendKind) -> &'static str {
    kind.short_label()
}

/// 返回当前宿主操作系统默认采用的屏幕采集后端短标签。
pub fn default_platform_capture_backend_label() -> &'static str {
    #[cfg(windows)]
    {
        "DXGI"
    }
    #[cfg(target_os = "macos")]
    {
        "SCK"
    }
    #[cfg(target_os = "linux")]
    {
        match nndesk_media::capture::linux_session::detect_current_linux_display_backend() {
            Ok(nndesk_media::capture::linux_session::LinuxDisplayBackend::Wayland) => "PipeWire",
            _ => "X11",
        }
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        "Stub"
    }
}

/// 主控端握手期能力决定软暂停是否走原地预览恢复，避免支持新版的主控端被误判为旧版而重建流。
#[cfg(windows)]
pub(crate) fn peer_supports_live_preview(
    caps: Option<&nndesk_protocol::PeerCapabilitiesExtInfo>,
) -> bool {
    caps.is_some_and(|info| info.supports(nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW))
}

/// 构造被控端握手完成后或软硬编热切后向主控端发送的权威 `ControlMessage::PeerCapabilitiesExt`。
pub fn build_host_peer_capabilities_ext(hw_encode: bool, capture_backend: &str) -> ControlMessage {
    ControlMessage::PeerCapabilitiesExt {
        feature_bits: if interactive_app_desktop() {
            HOST_EXT_FEATURE_BITS
        } else {
            HOST_EXT_FEATURE_BITS
                & !(nndesk_protocol::FEAT_STANDALONE_APP
                    | nndesk_protocol::FEAT_STANDALONE_APP_CATALOG
                    | nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW
                    | nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH)
        },
        hw_encode,
        capture_backend: capture_backend.to_owned(),
    }
}

/// 缓存到期按完整诊断的接口与路由规则重采，避免刷新把有效 IPv6 覆盖为无。
pub fn read_local_net_probe_fast() -> LocalNetProbeSnapshot {
    let nic_stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard.nic_checked_at.elapsed() >= STATIC_NIC_REFRESH_TTL
    };
    if nic_stale {
        let fast = detect_local_interface_env();
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot.has_global_ipv6 = fast.has_global_ipv6;
        guard.snapshot.tun_interface = fast.tun_interface;
        guard.nic_checked_at = Instant::now();
    }
    let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
    LocalNetProbeSnapshot {
        env: guard.snapshot.clone(),
        probed: guard.stun_updated_at.is_some(),
        probe_elapsed_ms: guard.last_probe_ms,
        reflexive_addr: guard.reflexive_addr.clone(),
        checked_at_label: guard.checked_at_label.clone(),
    }
}

/// 0ms 零网络开销读取本机 `PeerNetEnvSnapshot`（保持既有签名兼容，不再隐式拉起后台公网 STUN）。
pub fn read_local_net_env_fast(_runtime: Option<&tokio::runtime::Handle>) -> PeerNetEnvSnapshot {
    read_local_net_probe_fast().env
}

/// 在后台异步单飞预热本机完整网络环境（仅在收到远端 `DiagProbeRequest` 等显式诊断事件且缓存过期时调用）。
pub fn warm_local_net_env_async(runtime: &tokio::runtime::Handle) {
    let stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard
            .stun_updated_at
            .is_none_or(|ts| ts.elapsed() >= STUN_ENV_CACHE_TTL)
    };
    if !stale || LOCAL_NET_ENV_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    runtime.spawn(async move {
        let _ = refresh_local_net_probe_full().await;
        LOCAL_NET_ENV_REFRESHING.store(false, Ordering::Release);
    });
}

/// 完整诊断汇总代理与 STUN，后台网卡任务异常时采用快缓存同源的接口快照。
pub async fn refresh_local_net_probe_full() -> LocalNetProbeSnapshot {
    let started = Instant::now();
    let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
    let stun_fut = probe_stun_topology();
    let (local_res, stun) = tokio::join!(local_fut, stun_fut);
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
    let local = local_res.unwrap_or_else(|_| detect_local_interface_env());
    let reflexive_addr = stun
        .external_addr
        .or_else(|| stun.observations.first().map(|obs| obs.mapped_addr))
        .map(|addr| addr.to_string());
    let checked_at_label = Some(Local::now().format("%H:%M:%S").to_string());
    let fresh = PeerNetEnvSnapshot {
        nat_kind: stun.topology.into_domain(),
        has_global_ipv6: local.has_global_ipv6,
        tun_interface: local.tun_interface,
        proxy_detected: local.proxy_detected,
        hw_encode: false,
        capture_backend: String::new(),
        missing_permissions: Vec::new(),
    };
    {
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh.clone();
        guard.nic_checked_at = Instant::now();
        guard.stun_updated_at = Some(Instant::now());
        guard.last_probe_ms = Some(elapsed_ms);
        guard.reflexive_addr = reflexive_addr.clone();
        guard.checked_at_label = checked_at_label.clone();
    }
    LocalNetProbeSnapshot {
        env: fresh,
        probed: true,
        probe_elapsed_ms: Some(elapsed_ms),
        reflexive_addr,
        checked_at_label,
    }
}

/// 执行完整本机网络环境探测并返回 `PeerNetEnvSnapshot`（兼容既有调用点）。
pub async fn refresh_local_net_env_full() -> PeerNetEnvSnapshot {
    refresh_local_net_probe_full().await.env
}

/// `DiagProbeRequest` 被控端回包参数包。
pub(crate) struct DiagProbeReplyArgs<'a> {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub echo_bytes: u32,
    pub hw_encode: bool,
    pub capture_backend: &'a str,
    pub missing_permissions: Vec<String>,
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时零阻塞填充 `host_env` 并优先沿活跃 WebRTC P2P 通道回传。
pub(crate) fn reply_diag_probe_request(
    peer: &Arc<IrohPeerTransport>,
    webrtc_slot: Option<&WebRtcSessionSlot>,
    args: DiagProbeReplyArgs<'_>,
) {
    if let Ok(current) = tokio::runtime::Handle::try_current() {
        warm_local_net_env_async(&current);
    }
    let mut host_env = read_local_net_env_fast(None);
    host_env.hw_encode = args.hw_encode;
    host_env.capture_backend = args.capture_backend.to_owned();
    host_env.missing_permissions = args.missing_permissions;
    let resp = build_diag_probe_response(
        args.probe_id,
        args.client_send_us,
        args.echo_bytes,
        host_env,
    );
    if let Some(slot) = webrtc_slot
        && slot.try_send_control_p2p(&resp)
    {
        return;
    }
    if !peer.try_enqueue_control(resp.clone()) {
        let peer_async = Arc::clone(peer);
        let slot_async = webrtc_slot.cloned();
        tokio::spawn(async move {
            if let Some(slot) = slot_async {
                let _ = slot.send_control_prefer_p2p(&peer_async, &resp).await;
            } else {
                let _ = peer_async.send_control(&resp).await;
            }
        });
    }
}

/// 从被控端系统剪贴板增量提取可供主控端按需拉取的普通文件列表（上限 64 个，经 `HostFileAccessGuard` 登记白名单并剔除敏感路径）。
pub fn collect_offered_clipboard_files(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    file_guard: Option<&HostFileAccessGuard>,
) -> Option<Vec<nndesk_protocol::OfferedRemoteFile>> {
    let raw_paths: Vec<PathBuf> = clipboard
        .poll_changed_files()
        .ok()
        .flatten()?
        .into_iter()
        .take(64)
        .collect();
    let allowed_paths = match file_guard {
        Some(guard) => guard.replace_clipboard_offered_files(&raw_paths),
        None => raw_paths,
    };
    let mut offered = Vec::new();
    for path in allowed_paths {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        offered.push(nndesk_protocol::OfferedRemoteFile {
            file_name: name.to_owned(),
            remote_path: path.to_string_lossy().into_owned(),
            size_bytes: meta.len(),
        });
    }
    (!offered.is_empty()).then_some(offered)
}
