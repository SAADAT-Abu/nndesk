//! 无头被控端扩展能力（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 根因设计约束（#86 P0-1 / P0-4 / P0-6）：
//! - `read_local_net_env_fast` 仅读取本机网卡与内核路由（IPv6/TUN），绝不隐式触发公网 STUN；
//! - `reply_diag_probe_request` 收到真实探测请求时后台单飞预热 STUN 拓扑，并优先沿活跃 `WebRtcSessionSlot` 回传；
//! - `collect_offered_clipboard_files` 自动经 `HostFileAccessGuard` 过滤敏感黑名单目录并登记会话显式分享白名单。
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

use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_protocol::ControlMessage;
use nndesk_transport::{
    IrohPeerTransport, build_diag_probe_response, detect_local_interface_env,
    detect_local_network_env, probe_stun_topology,
};

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 无头端点不监听独立应用协议，不能让客户端把已知协议误认为可用能力。
pub const HOST_EXT_FEATURE_BITS: u64 =
    nndesk_protocol::KNOWN_FEATURE_BITS | nndesk_protocol::FEAT_CURSOR_PRESENTATION;

/// 能力与 ALPN 监听保持一致，锁屏只影响实时授权而不改变协议支持。
pub fn interactive_app_desktop() -> bool {
    cfg!(windows) && crate::session_vclip_bridge::is_windows_interactive_desktop_session()
}

/// 每次握手重新检查交互桌面，防止稳定能力位放开锁屏或安全桌面。
pub fn standalone_app_authorized() -> bool {
    standalone_app_authorized_with(
        interactive_app_desktop(),
        crate::session_pumps::app::interactive,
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
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 初始化使用与刷新相同的零发包采样，确保首次对端回包也包含内核路由信息。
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
        })
    })
}

/// 返回当前无头宿主操作系统采用的屏幕采集后端短标签。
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
pub fn peer_supports_live_preview(caps: Option<&nndesk_protocol::PeerCapabilitiesExtInfo>) -> bool {
    caps.is_some_and(|info| info.supports(nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW))
}

/// 构造无头被控端向主控端发送的权威 `ControlMessage::PeerCapabilitiesExt`。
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

/// 缓存到期按完整诊断的接口与路由规则重采，避免对端收到缺少路由回退的 IPv6 结论。
pub fn read_local_net_env_fast() -> PeerNetEnvSnapshot {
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
    env_cache()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .snapshot
        .clone()
}

/// 后台单飞刷新代理与 STUN，网卡任务异常时采用快缓存同源的接口快照。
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
        let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
        let stun_fut = probe_stun_topology();
        let (local_res, stun) = tokio::join!(local_fut, stun_fut);
        let local = local_res.unwrap_or_else(|_| detect_local_interface_env());
        let fresh = PeerNetEnvSnapshot {
            nat_kind: stun.topology.into_domain(),
            has_global_ipv6: local.has_global_ipv6,
            tun_interface: local.tun_interface,
            proxy_detected: local.proxy_detected,
            hw_encode: false,
            capture_backend: String::new(),
            missing_permissions: Vec::new(),
        };
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh;
        guard.nic_checked_at = Instant::now();
        guard.stun_updated_at = Some(Instant::now());
        drop(guard);
        LOCAL_NET_ENV_REFRESHING.store(false, Ordering::Release);
    });
}

/// `DiagProbeRequest` 无头被控端回包参数包。
pub(crate) struct DiagProbeReplyArgs<'a> {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub echo_bytes: u32,
    pub hw_encode: bool,
    pub capture_backend: &'a str,
    pub missing_permissions: Vec<String>,
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时零阻塞填充 `host_env` 并优先经活跃 WebRTC P2P 通道回传。
pub(crate) fn reply_diag_probe_request(
    peer: &Arc<IrohPeerTransport>,
    webrtc_slot: Option<&WebRtcSessionSlot>,
    args: DiagProbeReplyArgs<'_>,
) {
    if let Ok(current) = tokio::runtime::Handle::try_current() {
        warm_local_net_env_async(&current);
    }
    let mut host_env = read_local_net_env_fast();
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

/// 从无头被控端系统剪贴板增量提取可供主控端按需拉取的普通文件列表（上限 64 个，经 `HostFileAccessGuard` 登记白名单并剔除敏感路径）。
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
