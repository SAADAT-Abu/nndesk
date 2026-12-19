//! 操作系统网卡枚举（Android 11+ SELinux 沙箱隔离）、8ms 本地代理端口快检与 Cloudflare 无 QAD 中继探测。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    time::Duration,
};

use iroh::RelayUrl;

pub use crate::net_env_mdns::mdns_ipv4s_from_samples;

use crate::{
    net_env::{
        COMMON_LOCAL_PROXY_PORTS, InterfaceAddrSample, LOCAL_PROXY_PROBE_TIMEOUT, LocalNetEnvProbe,
        inspect_interface_samples_with_route, is_tun_fake_ipv4, is_unusable_direct_ip,
        is_virtual_adapter_name, rank_global_ipv6_from_samples, rank_private_ipv4_from_samples,
    },
    proxy::resolve_system_http_proxy,
};

/// 通过零发包 UDP `connect()` 查询内核路由表选出的出站本地 IPv4（全平台含 Android 11+ 安全可用）。
fn probe_route_ipv4s() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for target in [
        "223.5.5.5:53",
        "192.168.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
    ] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(SocketAddr::V4(local)) = sock.local_addr()
        {
            let ip = *local.ip();
            if !ip.is_unspecified() && !ip.is_loopback() && !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}

/// 通过零发包 UDP `connect()` 查询内核默认 IPv6 路由选出的本地源地址（供 Android 沙箱回退检测公网 IPv6 与 TUN）。
fn probe_route_ipv6() -> Option<Ipv6Addr> {
    let sock = UdpSocket::bind("[::]:0").ok()?;
    sock.connect("[2400:3200::1]:53").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V6(local) => Some(*local.ip()),
        SocketAddr::V4(_) => None,
    }
}

/// 枚举本机网卡地址采样：非 Android 平台通过 `if-addrs` 获取完整物理/虚拟网卡列表，Android 返回空集合触发路由回退。
#[cfg(not(target_os = "android"))]
pub fn collect_os_interface_samples() -> Vec<InterfaceAddrSample> {
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => ifaces
            .into_iter()
            .map(|iface| {
                let is_loopback = iface.is_loopback();
                let ip = iface.ip();
                InterfaceAddrSample {
                    name: iface.name,
                    ip,
                    is_loopback,
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Android 11+ SELinux 禁止 `NETLINK_ROUTE` `getifaddrs`：编译期彻底隔离 `if-addrs`，返回空集合交由 UDP 路由回退。
#[cfg(target_os = "android")]
pub fn collect_os_interface_samples() -> Vec<InterfaceAddrSample> {
    Vec::new()
}

/// 返回当前主机明确允许承载 mDNS 的私网 LAN IPv4，Android 空枚举时返回空列表。
///
/// 路由探测只对已通过接口/地址过滤的结果排序，绝不把 WSL、VPN、TUN 或公网路由地址重新加入。
pub(crate) fn local_mdns_ipv4s() -> Vec<Ipv4Addr> {
    let mut selected = mdns_ipv4s_from_samples(&collect_os_interface_samples());
    if selected.is_empty() {
        return selected;
    }
    let route_probed = probe_route_ipv4s();
    selected.sort_by_key(|ip| {
        route_probed
            .iter()
            .position(|candidate| candidate == ip)
            .unwrap_or(usize::MAX)
    });
    selected
}

/// 返回本机可用的全部可路由非环回 IPv4 地址列表（含私网 LAN、CGNAT `100.64/10` 及直连公网/PPPoE IPv4，
/// 物理网卡排在虚拟网卡前），确保无 RFC1918 私网网卡的公网宿主机也能绑定 WebRTC ICE 套接字并探测 STUN `srflx`。
pub fn local_routable_ipv4s() -> Vec<Ipv4Addr> {
    let route_probed = probe_route_ipv4s();
    let samples = collect_os_interface_samples();
    let mut ordered = rank_private_ipv4_from_samples(&route_probed, &samples);
    for &probed in &route_probed {
        if !probed.is_loopback()
            && !is_unusable_direct_ip(IpAddr::V4(probed))
            && !ordered.contains(&probed)
        {
            ordered.push(probed);
        }
    }
    let mut virtual_extra = Vec::new();
    for sample in &samples {
        if sample.is_loopback {
            continue;
        }
        let IpAddr::V4(ip) = sample.ip else {
            continue;
        };
        if ip.is_loopback() || is_unusable_direct_ip(IpAddr::V4(ip)) || ordered.contains(&ip) {
            continue;
        }
        if is_virtual_adapter_name(&sample.name) {
            if !virtual_extra.contains(&ip) {
                virtual_extra.push(ip);
            }
        } else {
            ordered.push(ip);
        }
    }
    for ip in virtual_extra {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    ordered
}

/// 返回本机可用的私网局域网 IPv4 地址列表（桌面端保证物理网卡排在虚拟网卡前，Android 安全走 UDP 路由探测）。
pub fn local_private_ipv4s() -> Vec<Ipv4Addr> {
    let route_probed = probe_route_ipv4s();
    let samples = collect_os_interface_samples();
    rank_private_ipv4_from_samples(&route_probed, &samples)
}

/// ICE 可绑定宿主网桥上的公网 IPv6，默认路由只影响优先级，仍须经过接口归属过滤。
pub fn local_global_ipv6s() -> Vec<Ipv6Addr> {
    rank_global_ipv6_from_samples(probe_route_ipv6(), &collect_os_interface_samples())
}

/// 判断两个私网 IPv4 地址是否位于同一 `/24` 局域网广播域（用于判定同局域网 mDNS 被 AP 隔离或 TUN 劫持）。
pub fn shares_ipv4_lan_subnet(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    if !a.is_private() || !b.is_private() {
        return false;
    }
    let oa = a.octets();
    let ob = b.octets();
    oa[0] == ob[0] && oa[1] == ob[1] && oa[2] == ob[2]
}

/// 在给定超时预算内快检指定环回/本地主机上的代理端口列表，命中首个活跃 TCP 监听时返回可读描述。
pub fn probe_proxy_ports_with_timeout(
    host: Ipv4Addr,
    ports: &[(u16, &str)],
    timeout: Duration,
) -> Option<String> {
    for &(port, label) in ports {
        let addr = SocketAddr::from((host, port));
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return Some(format!("{label} ({host}:{port})"));
        }
    }
    None
}

/// 检测本机是否配置了代理环境变量、系统 HTTP 代理或运行着常见本地代理监听端口（8ms 快检）。
pub fn detect_local_proxy_listener() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(format!("{key}={trimmed}"));
            }
        }
    }
    if let Some(sys_proxy) = resolve_system_http_proxy() {
        return Some(format!("SystemProxy ({sys_proxy})"));
    }
    probe_proxy_ports_with_timeout(
        Ipv4Addr::LOCALHOST,
        COMMON_LOCAL_PROXY_PORTS,
        LOCAL_PROXY_PROBE_TIMEOUT,
    )
}

/// 只枚举接口和查询内核路由，供 UI 刷新和对端快照零发包采样；空枚举时也检查 IPv4 隧道路由。
pub fn detect_local_interface_env() -> LocalNetEnvProbe {
    let samples = collect_os_interface_samples();
    let mut probe = inspect_interface_samples_with_route(&samples, probe_route_ipv6);

    if samples.is_empty() {
        for v4 in probe_route_ipv4s() {
            if is_tun_fake_ipv4(v4) {
                probe.tun_detected = true;
                probe.tun_interface = Some(format!("route-tun ({v4})"));
            }
        }
    }
    probe
}

/// 在快缓存同源的接口快照上补充代理状态，将 TCP 监听探测限制在完整诊断路径。
pub fn detect_local_network_env() -> LocalNetEnvProbe {
    let mut probe = detect_local_interface_env();
    if let Some(proxy) = detect_local_proxy_listener() {
        probe.proxy_detected = true;
        probe.proxy_detail = Some(proxy);
    }
    probe
}

/// 判断给定 `iroh-relay` 地址与可选 HTTP 响应头是否位于仅转发 HTTPS/WebSocket、不转发原始 UDP 7842 QAD
/// 的 Cloudflare Tunnel / Edge 或同源 `/relay` 反向代理网关之后。
///
/// 命中时传输层在构造 `RelayConfig` 时通过 `RelayConfig::new(url, None)` 显式关闭 QUIC QAD，
/// 消除向 Cloudflare Anycast IP 发送无效 UDP 7842 探针引发的多秒建链等待。
pub fn is_cloudflare_no_qad_relay(
    url: &RelayUrl,
    server_header: Option<&str>,
    has_cf_ray: bool,
) -> bool {
    if has_cf_ray {
        return true;
    }
    if server_header.is_some_and(|srv| srv.to_ascii_lowercase().contains("cloudflare")) {
        return true;
    }
    if let Some(host) = url.host_str() {
        let h = host.trim_end_matches('.').to_ascii_lowercase();
        if h.ends_with(".workers.dev")
            || h.ends_with(".trycloudflare.com")
            || h.ends_with(".cfargotunnel.com")
            || h.ends_with(".pages.dev")
        {
            return true;
        }
    }
    false
}

/// 对自定义中继 URL 执行有界 HTTP `/ping` 响应头嗅探（静态域名已命中时 0ms 直接返回），
/// 自动识别隐藏在自定义域名后的 Cloudflare CDN / Tunnel 反代并关闭 UDP 7842 QAD；探测超时或失败时绝不丢弃中继。
pub async fn probe_relay_disables_qad(
    url: &RelayUrl,
    extra_root_certs_der: &[Vec<u8>],
    timeout: Duration,
) -> bool {
    if is_cloudflare_no_qad_relay(url, None, false) {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout);
    for der in extra_root_certs_der {
        if let Ok(cert) = reqwest::Certificate::from_der(der) {
            builder = builder.add_root_certificate(cert);
        }
    }
    let Ok(client) = builder.build() else {
        return false;
    };
    let ping_url = format!("{}/ping", url.as_str().trim_end_matches('/'));
    let Ok(resp) = client.get(ping_url).send().await else {
        return false;
    };
    let headers = resp.headers();
    let has_cf_ray = headers.contains_key("cf-ray");
    let server_hdr = headers.get("server").and_then(|v| v.to_str().ok());
    is_cloudflare_no_qad_relay(url, server_hdr, has_cf_ray)
}
