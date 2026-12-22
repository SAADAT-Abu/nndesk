//! 标准 IEEE 802.3 Wake-on-LAN（102 字节魔术包）构造与异步 UDP 广播发送实现。
//!
//! 报文结构严格遵循 `6 × 0xFF` 同步头 + `16 × 6 字节目标 MAC`（总计 102 字节），
//! 通过 `tokio::net::UdpSocket` 开启广播后发往配置的子网广播地址与端口（默认 9）。
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use nndesk_application::{AppError, ports::system::WakeOnLanPort};
use nndesk_domain::{MacAddress, WakeOnLanConfig};
use tokio::net::UdpSocket;

use crate::error::InfraError;

/// IEEE 802.3 标准 Wake-on-LAN Magic Packet 固定字节长度（6 + 16 × 6 = 102）。
pub const MAGIC_PACKET_LEN: usize = 102;

/// 按标准 IEEE 802.3 构造 102 字节 Wake-on-LAN 魔术包（`6 × 0xFF` + `16 × MAC`）。
pub fn build_magic_packet(mac: MacAddress) -> [u8; MAGIC_PACKET_LEN] {
    mac.magic_packet()
}

/// 基于 Tokio 异步 UDP 套接字的 `WakeOnLanPort` 生产实现。
#[derive(Clone, Debug, Default)]
pub struct UdpWakeOnLanPort;

impl UdpWakeOnLanPort {
    /// 构造默认 UDP Wake-on-LAN 发送器。
    pub fn new() -> Self {
        Self
    }

    /// 解析 `WakeOnLanConfig` 中的广播/目标主机地址与端口为合法的 `SocketAddr`。
    pub fn resolve_target_addr(config: &WakeOnLanConfig) -> Result<SocketAddr, InfraError> {
        config
            .validate()
            .map_err(|err| InfraError::invalid_input("wol_config", err.to_string()))?;
        let host = config.broadcast_addr.trim();
        let ip: IpAddr = host.parse().map_err(|_| {
            InfraError::invalid_input(
                "broadcast_addr",
                format!("The broadcast address must be a valid IPv4 or IPv6 address: {host}"),
            )
        })?;
        if ip.is_unspecified() {
            return Err(InfraError::invalid_input(
                "broadcast_addr",
                "The broadcast address cannot be the unspecified address (0.0.0.0 / ::)",
            ));
        }
        Ok(SocketAddr::new(ip, config.port))
    }
}

#[async_trait::async_trait]
impl WakeOnLanPort for UdpWakeOnLanPort {
    /// 校验配置、构造 102 字节魔术包，并通过开启广播的 UDP 套接字发送至指定子网广播地址。
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError> {
        let target = Self::resolve_target_addr(config)?;
        let packet = build_magic_packet(config.mac_address);

        let bind_addr = match target.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let socket = UdpSocket::bind(bind_addr).await.map_err(|err| {
            AppError::from(InfraError::WakeOnLan {
                reason: format!("Failed to bind the local UDP socket: {err}"),
            })
        })?;

        if target.is_ipv4() {
            socket.set_broadcast(true).map_err(|err| {
                AppError::from(InfraError::WakeOnLan {
                    reason: format!("Failed to enable the UDP broadcast option: {err}"),
                })
            })?;
        }

        let sent = socket.send_to(&packet, target).await.map_err(|err| {
            AppError::from(InfraError::WakeOnLan {
                reason: format!("Failed to send the WoL magic packet to {target}: {err}"),
            })
        })?;
        if sent != MAGIC_PACKET_LEN {
            return Err(AppError::from(InfraError::WakeOnLan {
                reason: format!(
                    "The WoL magic packet was truncated: expected {MAGIC_PACKET_LEN} bytes, actually sent {sent} bytes"
                ),
            }));
        }

        tracing::debug!(
            target = %target,
            mac = %config.mac_address,
            bytes = sent,
            "已发送 Wake-on-LAN 魔术包"
        );
        Ok(())
    }
}
