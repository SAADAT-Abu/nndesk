//! OS NIC enumeration (Android 11+ SELinux sandbox isolation), 8ms local proxy port fast check and
//! Cloudflare no-QAD relay probing.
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

/// Queries the outbound local IPv4 chosen by the kernel route table via a zero-packet UDP
/// `connect()` (safe on every platform including Android 11+).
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

/// Queries the local source address chosen by the kernel's default IPv6 route via a zero-packet UDP
/// `connect()` (for the Android sandbox fallback to detect public IPv6 and TUN).
fn probe_route_ipv6() -> Option<Ipv6Addr> {
    let sock = UdpSocket::bind("[::]:0").ok()?;
    sock.connect("[2400:3200::1]:53").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V6(local) => Some(*local.ip()),
        SocketAddr::V4(_) => None,
    }
}

/// Enumerates local NIC address samples: non-Android platforms get the full physical/virtual NIC
/// list via `if-addrs`, while Android returns an empty set to trigger the route fallback.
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

/// Android 11+ SELinux forbids `NETLINK_ROUTE` `getifaddrs`: `if-addrs` is fully isolated at
/// compile time, returning an empty set for the UDP route fallback.
#[cfg(target_os = "android")]
pub fn collect_os_interface_samples() -> Vec<InterfaceAddrSample> {
    Vec::new()
}

/// Returns the private LAN IPv4 addresses this host explicitly allows to carry mDNS; an empty list
/// on Android's empty enumeration.
///
/// Route probing only sorts results that already passed interface/address filtering, never adding
/// WSL, VPN, TUN or public route addresses back.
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

/// Returns every routable non-loopback IPv4 address available locally (including private LAN, CGNAT
/// `100.64/10` and directly attached public/PPPoE IPv4,
/// with physical NICs before virtual ones), so public hosts without an RFC1918 private NIC can
/// still bind WebRTC ICE sockets and probe STUN `srflx`.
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

/// Returns the private LAN IPv4 addresses available locally (desktop guarantees physical NICs
/// before virtual ones; Android safely uses UDP route probing).
pub fn local_private_ipv4s() -> Vec<Ipv4Addr> {
    let route_probed = probe_route_ipv4s();
    let samples = collect_os_interface_samples();
    rank_private_ipv4_from_samples(&route_probed, &samples)
}

/// ICE may bind public IPv6 on host bridges; the default route only affects priority and interface
/// ownership filtering still applies.
pub fn local_global_ipv6s() -> Vec<Ipv6Addr> {
    rank_global_ipv6_from_samples(probe_route_ipv6(), &collect_os_interface_samples())
}

/// Returns whether two private IPv4 addresses are in the same `/24` LAN broadcast domain (to judge
/// whether same-LAN mDNS is blocked by AP isolation or TUN hijacking).
pub fn shares_ipv4_lan_subnet(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    if !a.is_private() || !b.is_private() {
        return false;
    }
    let oa = a.octets();
    let ob = b.octets();
    oa[0] == ob[0] && oa[1] == ob[1] && oa[2] == ob[2]
}

/// Fast-checks a list of proxy ports on the given loopback/local host within the timeout budget,
/// returning a readable description on the first active TCP listener.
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

/// Detects whether this machine has proxy environment variables, a system HTTP proxy or common
/// local proxy listen ports configured (8ms fast check).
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

/// Only enumerates interfaces and queries kernel routes, for zero-packet sampling in UI refreshes
/// and peer snapshots; IPv4 tunnel routes are also checked on empty enumeration.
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

/// Adds proxy state on top of the same interface snapshot as the fast cache, limiting TCP listener
/// probing to the full diagnostics path.
pub fn detect_local_network_env() -> LocalNetEnvProbe {
    let mut probe = detect_local_interface_env();
    if let Some(proxy) = detect_local_proxy_listener() {
        probe.proxy_detected = true;
        probe.proxy_detail = Some(proxy);
    }
    probe
}

/// Returns whether a given `iroh-relay` address and optional HTTP response headers sit behind a
/// Cloudflare Tunnel / Edge or same-origin `/relay` reverse proxy gateway
/// that only forwards HTTPS/WebSocket and not raw UDP 7842 QAD.
///
/// On a match the transport layer explicitly disables QUIC QAD via `RelayConfig::new(url, None)`
/// when building `RelayConfig`,
/// eliminating multi-second connection waits caused by sending useless UDP 7842 probes to
/// Cloudflare Anycast IPs.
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

/// Runs a bounded HTTP `/ping` response header sniff against custom relay URLs (returning in 0ms
/// directly when a static domain already matches),
/// automatically recognizing Cloudflare CDN / Tunnel reverse proxies hidden behind custom domains
/// and disabling UDP 7842 QAD; a probe timeout or failure never drops the relay.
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
