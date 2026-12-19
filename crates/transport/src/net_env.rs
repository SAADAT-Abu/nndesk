//! 本机网络环境精准嗅探、抗 Clash/Mihomo/Surge TUN Fake-IP 清洗、Android 沙箱安全网卡探测
//! 与 Cloudflare 无 UDP 7842 QAD 中继自动识别模块。
//!
//! 设计原因与平台约束：
//! - **全链路剔除 TUN 虚拟地址**：Clash / Mihomo / Surge / Sing-box TUN 常注入 `198.18.0.0/15`（RFC 2544 Fake-IP）
//!   与 `fdfe:dcba:9876::/48`（TUN IPv6），若不剔除会导致票据通告虚假直连候选、HUD 误判为公网 `DirectWan`；
//! - **macOS 系统 `utun0..3` 零误报**：macOS iCloud / IDS / Continuity 默认创建仅携带 `fe80::/10` 链路本地 IPv6
//!   的 `utun0..3` 接口；只有当虚拟隧道接口分配了有效 IPv4 或 `fdfe:dcba:9876::/48` 时才判定为活跃代理/VPN TUN；
//! - **Android 11+ SELinux 沙箱隔离**：Android 禁止普通应用调用 `NETLINK_ROUTE` `getifaddrs`，因此 `if-addrs`
//!   仅在 `#[cfg(not(target_os = "android"))]` 下编译调用，Android 侧自动回退零特权 UDP 路由表探测；
//! - **桌面端物理网卡优先**：双栈/多网卡枚举时将物理以太网/Wi-Fi 排在 `wintun`/`utun`/`clash`/`mihomo`/
//!   `docker`/`veth`/`wsl` 虚拟网卡之前，防止虚拟网桥抢占直连绑定与候选优先级。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub use crate::net_env_probe::{
    collect_os_interface_samples, detect_local_interface_env, detect_local_network_env,
    detect_local_proxy_listener, is_cloudflare_no_qad_relay, local_global_ipv6s,
    local_private_ipv4s, local_routable_ipv4s, mdns_ipv4s_from_samples,
    probe_proxy_ports_with_timeout, probe_relay_disables_qad, shares_ipv4_lan_subnet,
};

/// 本地常见代理软件监听端口与名称映射（用于 8ms 快速嗅探）。
pub const COMMON_LOCAL_PROXY_PORTS: &[(u16, &str)] = &[
    (7897, "Clash Verge / Mihomo"),
    (7890, "Clash / Mihomo"),
    (10808, "v2rayN / Xray"),
    (6152, "Surge"),
    (2080, "Sing-box / NekoBox"),
    (10809, "v2rayN HTTP"),
    (1087, "V2Ray / Shadowsocks"),
];

/// 本地代理端口 TCP 探测默认微超时（8ms：本机环回在有监听时 <1ms 建连，无监听时立即 RST）。
pub const LOCAL_PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(8);

/// 网卡地址采样点（与操作系统解耦，供跨平台单元测试确定性注入 Windows/macOS/Linux 网卡拓扑）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceAddrSample {
    pub name: String,
    pub ip: IpAddr,
    pub is_loopback: bool,
}

/// 本机网络环境嗅探快照（供无感链路诊断、WebRTC 宿主建桥与设置页排障共享）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalNetEnvProbe {
    /// 宿主是否拥有原生公网 IPv6（含承载宿主地址的网桥，排除 TUN）。
    pub has_global_ipv6: bool,
    /// 是否检测到处于活跃接管状态的 TUN / VPN 虚拟网卡（豁免 macOS 仅含 `fe80::` 的系统 `utun0..3`）。
    pub tun_detected: bool,
    /// 命中的活跃 TUN 网卡描述（格式如 `Mihomo (198.18.0.1)` 或 `utun4 (198.18.0.1)`）。
    pub tun_interface: Option<String>,
    /// 是否检测到环境变量、系统代理或本地常见代理端口处于活跃监听状态。
    pub proxy_detected: bool,
    /// 命中的代理详情（如 `Clash Verge / Mihomo (127.0.0.1:7897)`）。
    pub proxy_detail: Option<String>,
}

/// 判断 IPv4 地址是否属于 Clash / Mihomo / Surge / Sing-box TUN Fake-IP 网段（`198.18.0.0/15`）。
pub const fn is_tun_fake_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

/// 判断 IPv6 地址是否属于 Clash / Mihomo / Sing-box TUN 虚拟 IPv6 网段（`fdfe:dcba:9876::/48`）
/// 或 IPv4-mapped 的 `198.18.0.0/15` Fake-IP。
pub const fn is_tun_virtual_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_tun_fake_ipv4(v4);
    }
    let seg = ip.segments();
    seg[0] == 0xfdfe && seg[1] == 0xdcba && seg[2] == 0x9876
}

/// 判断任意 IP 地址是否为代理软件注入的 TUN Fake-IP / 虚拟隧道地址。
pub const fn is_tun_virtual_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tun_fake_ipv4(v4),
        IpAddr::V6(v6) => is_tun_virtual_ipv6(v6),
    }
}

/// 判断给定 IP 地址是否为不可用于 P2P 直连候选的无效/链路本地/多播/保留/TUN 虚拟地址。
///
/// 注意：
/// - 保留环回地址（`127.0.0.1` / `::1`）不被判为不可用，以兼容纯本机环回集成测试（生产票据在存在非环回地址时自动剥离环回）；
/// - 保留 RFC 5737/3849 文档示例地址（如 `203.0.113.5`），避免误伤各层单测夹具，同时严格拦截真实运行期出现的
///   `198.18.0.0/15`（Fake-IP）、`fdfe:dcba:9876::/48`（TUN IPv6）、`169.254.0.0/16`、`fe80::/10`、未指定与多播地址。
pub fn is_unusable_direct_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || o[0] >= 240
                || is_tun_fake_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_unusable_direct_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
                || is_tun_virtual_ipv6(v6)
        }
    }
}

/// 判断 IPv6 地址是否为运营商分配的原生全球单播公网 IPv6（`2000::/3`，排除 6to4 `2002::/16`、Teredo `2001:0000::/32` 与文档段 `2001:db8::/32`）。
pub fn is_native_global_ipv6(v6: Ipv6Addr) -> bool {
    if v6.to_ipv4_mapped().is_some() || is_unusable_direct_ip(IpAddr::V6(v6)) || v6.is_loopback() {
        return false;
    }
    let seg = v6.segments();
    (seg[0] & 0xe000) == 0x2000
        && seg[0] != 0x2002
        && !(seg[0] == 0x2001 && seg[1] == 0x0000)
        && !(seg[0] == 0x2001 && seg[1] == 0x0db8)
}

/// 对直连候选 IP 按跨网/局域网连通质量排定优先级（数值越小优先级越高）：
/// `0` = 原生公网 IPv6（三大运营商跨 CGNAT 最快直连路径），`1` = 公网 IPv4，
/// `2` = RFC1918 物理内网 IPv4，`3` = CGNAT / ULA / 过渡隧道，`4` = 环回或不可用地址。
pub fn direct_addr_priority(ip: IpAddr) -> u8 {
    if is_unusable_direct_ip(ip) {
        return 4;
    }
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return direct_addr_priority(IpAddr::V4(v4));
            }
            if v6.is_loopback() {
                4
            } else if is_native_global_ipv6(v6) {
                0
            } else {
                3
            }
        }
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                4
            } else if o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000 {
                3
            } else if v4.is_private() {
                2
            } else {
                1
            }
        }
    }
}

/// 清洗并排序直连 `SocketAddr` 列表：剔除 TUN Fake-IP / 链路本地 / 保留段，
/// 在存在非环回地址时自动剥离 `127.0.0.1` / `::1`，并按 `direct_addr_priority` 稳定排序去重。
pub fn sanitize_direct_socket_addrs(
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Vec<SocketAddr> {
    let mut cleaned: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|sa| sa.port() > 0 && !is_unusable_direct_ip(sa.ip()))
        .collect();
    if cleaned.iter().any(|sa| !sa.ip().is_loopback()) {
        cleaned.retain(|sa| !sa.ip().is_loopback());
    }
    cleaned.sort_by_key(|sa| direct_addr_priority(sa.ip()));
    let mut deduped = Vec::with_capacity(cleaned.len());
    for sa in cleaned {
        if !deduped.contains(&sa) {
            deduped.push(sa);
        }
    }
    deduped
}

/// 按接口归属剔除企业隧道，即使地址看似普通公网地址也不能用作物理候选。
pub fn collect_tun_adapter_ips(samples: &[InterfaceAddrSample]) -> HashSet<IpAddr> {
    samples
        .iter()
        .filter(|sample| is_tun_adapter_name(&sample.name))
        .map(|sample| sample.ip)
        .collect()
}

/// 每轮重新枚举以跟随 VPN 上下线。
pub fn detect_local_tun_ips() -> HashSet<IpAddr> {
    collect_tun_adapter_ips(&collect_os_interface_samples())
}

/// 先去除隧道再排序，避免隧道候选挤掉可用物理地址。
pub fn sanitize_direct_socket_addrs_excluding(
    addrs: impl IntoIterator<Item = SocketAddr>,
    excluded_ips: &HashSet<IpAddr>,
) -> Vec<SocketAddr> {
    sanitize_direct_socket_addrs(
        addrs
            .into_iter()
            .filter(|addr| !excluded_ips.contains(&addr.ip())),
    )
}

/// 按接口名识别 VPN。宿主网桥的自定义标签可包含 VPN 品牌，WARP 也只匹配完整名称。
pub fn is_tun_adapter_name(raw_name: &str) -> bool {
    let name = raw_name.trim().to_ascii_lowercase();
    if (name.starts_with("vethernet (") && name.ends_with(')')) || name.starts_with("br-") {
        return false;
    }
    name.starts_with("utun")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wintun")
        || name.starts_with("wg")
        || matches!(name.as_str(), "warp" | "cloudflarewarp" | "cloudflare warp")
        || name.contains("clash")
        || name.contains("mihomo")
        || name.contains("sing-box")
        || name.contains("singtun")
        || name.contains("surge")
        || name.contains("wireguard")
        || name.contains("tailscale")
        || name.contains("zerotier")
        || name.contains("nekobox")
        || name.contains("nekoray")
        || [
            "atrust",
            "sangfor",
            "easyconnect",
            "openvpn",
            "anyconnect",
            "globalprotect",
            "fortinet",
            "f5vpn",
            "vnic",
        ]
        .iter()
        .any(|marker| name.contains(marker))
}

/// 网桥（含 Linux 的 br0 等数字编号接口）应排在物理网卡之后，但仍可承载宿主地址。
pub fn is_virtual_adapter_name(raw_name: &str) -> bool {
    if is_tun_adapter_name(raw_name) {
        return true;
    }
    let name = raw_name.trim().to_ascii_lowercase();
    name.starts_with("docker")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("br-")
        || name.strip_prefix("br").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
        || name.starts_with("bridge")
        || name.starts_with("vmnet")
        || name.starts_with("vboxnet")
        || name.starts_with("vethernet")
        || name.starts_with("awdl")
        || name.starts_with("llw")
        || name.contains("wsl")
        || name.contains("hyper-v")
        || name.contains("docker")
}

/// 宿主地址可位于物理网卡或外部网桥上，只有隧道与环回地址不能作为公网 IPv6 的证据。
///
/// 关键约束：macOS 系统级 `utun0..3` 仅挂载 `fe80::` 链路本地 IPv6，本函数严格跳过 `fe80::` 绝不误报；
/// 隧道上的非链路本地 IPv6 单播地址也可证明隧道已启用，即使没有配置 IPv4。
pub fn inspect_interface_samples(samples: &[InterfaceAddrSample]) -> LocalNetEnvProbe {
    let mut probe = LocalNetEnvProbe::default();
    let excluded = excluded_ipv6_sources(samples);
    let mut picked_fake_ip = false;

    for sample in samples {
        if sample.is_loopback {
            continue;
        }
        let name_raw = sample.name.trim();
        let is_tun_name = is_tun_adapter_name(name_raw);

        match sample.ip {
            IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_unspecified() || v4.is_link_local() {
                    continue;
                }
                let is_fake = is_tun_fake_ipv4(v4);
                if is_fake || is_tun_name {
                    probe.tun_detected = true;
                    if probe.tun_interface.is_none() || (is_fake && !picked_fake_ip) {
                        probe.tun_interface = Some(format!("{name_raw} ({v4})"));
                        picked_fake_ip = is_fake;
                    }
                }
            }
            IpAddr::V6(v6) => {
                if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                    if is_tun_fake_ipv4(mapped_v4) {
                        probe.tun_detected = true;
                        if probe.tun_interface.is_none() || !picked_fake_ip {
                            probe.tun_interface = Some(format!("{name_raw} ({mapped_v4})"));
                            picked_fake_ip = true;
                        }
                    }
                    continue;
                }
                if v6.is_loopback() || v6.is_unspecified() || v6.is_unicast_link_local() {
                    continue;
                }
                if is_tun_virtual_ipv6(v6) || (is_tun_name && !v6.is_multicast()) {
                    probe.tun_detected = true;
                    if probe.tun_interface.is_none() {
                        probe.tun_interface = Some(format!("{name_raw} ({v6})"));
                    }
                } else if eligible_global_ipv6(v6, &excluded) {
                    probe.has_global_ipv6 = true;
                }
            }
        }
    }
    probe
}

/// 同一地址可能在多处出现；按地址排除隧道和环回接口可防止默认路由或别名绕过检查。
fn excluded_ipv6_sources(samples: &[InterfaceAddrSample]) -> HashSet<IpAddr> {
    let mut excluded = collect_tun_adapter_ips(samples);
    excluded.extend(
        samples
            .iter()
            .filter(|sample| sample.is_loopback)
            .map(|sample| sample.ip),
    );
    excluded
}

/// 地址前缀不能证明网卡归属，枚举和路由探测必须同时检查这两个条件。
fn eligible_global_ipv6(ip: Ipv6Addr, excluded: &HashSet<IpAddr>) -> bool {
    is_native_global_ipv6(ip) && !excluded.contains(&IpAddr::V6(ip))
}

/// 物理网卡优先，同层优先使用内核选中的源地址；未枚举到的路由地址只作兜底。
pub fn rank_global_ipv6_from_samples(
    route_probed: Option<Ipv6Addr>,
    samples: &[InterfaceAddrSample],
) -> Vec<Ipv6Addr> {
    let excluded = excluded_ipv6_sources(samples);
    let mut candidates = Vec::new();
    for sample in samples {
        if let IpAddr::V6(ip) = sample.ip
            && eligible_global_ipv6(ip, &excluded)
        {
            candidates.push((is_virtual_adapter_name(&sample.name), ip));
        }
    }
    candidates.sort_by_key(|&(is_virtual, ip)| (is_virtual, Some(ip) != route_probed));
    let mut ordered = Vec::new();
    for (_, ip) in candidates {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    if let Some(ip) = route_probed
        && eligible_global_ipv6(ip, &excluded)
        && !ordered.contains(&ip)
    {
        ordered.push(ip);
    }
    ordered
}

/// 快缓存和完整诊断共享此判定；仅在枚举缺少公网 IPv6 时向内核查询一次源地址。
pub fn inspect_interface_samples_with_route(
    samples: &[InterfaceAddrSample],
    probe_route: impl FnOnce() -> Option<Ipv6Addr>,
) -> LocalNetEnvProbe {
    let mut probe = inspect_interface_samples(samples);
    if probe.has_global_ipv6 {
        return probe;
    }
    let Some(route) = probe_route() else {
        return probe;
    };
    if is_tun_virtual_ipv6(route) {
        probe.tun_detected = true;
        probe
            .tun_interface
            .get_or_insert_with(|| format!("route-tun ({route})"));
    } else if eligible_global_ipv6(route, &excluded_ipv6_sources(samples)) {
        probe.has_global_ipv6 = true;
    }
    probe
}

/// 综合默认路由探测与网卡枚举结果，输出按「活跃物理网卡 -> 其余物理网卡 -> 虚拟网卡」排序的本机私网 IPv4 列表。
pub fn rank_private_ipv4_from_samples(
    route_probed: &[Ipv4Addr],
    samples: &[InterfaceAddrSample],
) -> Vec<Ipv4Addr> {
    let mut physical = Vec::new();
    let mut virtual_secondary = Vec::new();

    for sample in samples {
        if sample.is_loopback {
            continue;
        }
        let IpAddr::V4(ip) = sample.ip else {
            continue;
        };
        if !ip.is_private() || is_unusable_direct_ip(IpAddr::V4(ip)) {
            continue;
        }
        if is_virtual_adapter_name(&sample.name) {
            if !virtual_secondary.contains(&ip) && !physical.contains(&ip) {
                virtual_secondary.push(ip);
            }
        } else {
            virtual_secondary.retain(|existing| *existing != ip);
            if !physical.contains(&ip) {
                physical.push(ip);
            }
        }
    }

    let mut ordered = Vec::with_capacity(physical.len() + virtual_secondary.len() + 2);
    for &probed in route_probed {
        if !probed.is_private() || is_unusable_direct_ip(IpAddr::V4(probed)) {
            continue;
        }
        let known_virtual_only = virtual_secondary.contains(&probed) && !physical.contains(&probed);
        if !known_virtual_only && !ordered.contains(&probed) {
            ordered.push(probed);
        }
    }
    for ip in physical {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    for &probed in route_probed {
        if probed.is_private()
            && !is_unusable_direct_ip(IpAddr::V4(probed))
            && !ordered.contains(&probed)
        {
            ordered.push(probed);
        }
    }
    for ip in virtual_secondary {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    ordered
}
