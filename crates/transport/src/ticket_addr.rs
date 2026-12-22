//! Helper module for `PeerAddress` <-> Iroh `EndpointAddr` conversion, mDNS `UserData` encoding,
//! share tickets (`nnd1:`)
//! and default route completion for custom HTTP relays.
//!
//! @author kongweiguang

use std::{net::SocketAddr, str::FromStr};

use iroh::address_lookup::UserData;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, Watcher as _};
use nndesk_application::{
    AppError,
    directory::{ShareTicket, device_service::SHARE_TICKET_PREFIX},
    ports::transport::{PeerAddress, RelayPolicy},
};
use nndesk_domain::{DeviceOs, EndpointIdentity};

use crate::{
    endpoint_builder::parse_relay_policy_urls,
    net_env::{is_unusable_direct_ip, sanitize_direct_socket_addrs},
};

const USER_DATA_PREFIX: &str = "nnd1|";

/// Encodes the device name and OS into a compact TXT string within the `UserData::MAX_LENGTH` (245
/// bytes) limit.
pub fn encode_mdns_user_data(device_name: &str, os: DeviceOs) -> Result<UserData, AppError> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidState(
            "The LAN broadcast device name cannot be empty".to_owned(),
        ));
    }
    let os_tag = match os {
        DeviceOs::Windows => "win",
        DeviceOs::MacOs => "mac",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    };
    let prefix = format!("{USER_DATA_PREFIX}{os_tag}|");
    let max_name_bytes = UserData::MAX_LENGTH.saturating_sub(prefix.len());
    let sanitized: String = trimmed
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    let truncated_name = truncate_utf8_str(&sanitized, max_name_bytes);
    let encoded = format!("{prefix}{truncated_name}");
    UserData::from_str(&encoded)
        .map_err(|err| AppError::InvalidState(format!("Failed to build the mDNS UserData: {err}")))
}

/// Parses the device name and OS type from mDNS `UserData`; returns `None` when the NNDesk prefix
/// does not match.
pub fn decode_mdns_user_data(raw: &str) -> Option<(String, DeviceOs)> {
    let rest = raw.strip_prefix(USER_DATA_PREFIX)?;
    let (os_tag, name) = rest.split_once('|')?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let os = match os_tag {
        "win" => DeviceOs::Windows,
        "mac" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    };
    Some((trimmed.to_owned(), os))
}

/// Extracts the current full direct addresses and Home Relay from a running `iroh::Endpoint`,
/// building a standard `PeerAddress`.
///
/// Root-cause fix (Bug 1A): with a plain HTTP self-hosted `iroh-relay` deployment that does not
/// open UDP 7842 QUIC QAD,
/// `endpoint.addr().relay_urls()` is empty while `endpoint.home_relay_status().get()` is already
/// connected to the relay;
/// so it falls back in turn to the connected entry in `home_relay_status` and then the first
/// candidate, never producing tickets or heartbeats with `relay_url: null`.
pub fn build_peer_address_from_endpoint(endpoint: &Endpoint) -> Result<PeerAddress, AppError> {
    let addr = endpoint.addr();
    let endpoint_id = EndpointIdentity::parse(addr.id.to_string())?;
    let direct_addrs: Vec<String> = crate::net_env::sanitize_direct_socket_addrs_excluding(
        addr.ip_addrs().copied(),
        &crate::net_env::detect_local_tun_ips(),
    )
    .into_iter()
    .map(|sa| sa.to_string())
    .collect();
    let statuses = endpoint.home_relay_status().get();
    let relay_url = addr
        .relay_urls()
        .next()
        .map(ToString::to_string)
        .or_else(|| {
            statuses
                .iter()
                .find(|s| s.is_connected())
                .map(|s| s.url().to_string())
        })
        .or_else(|| statuses.first().map(|s| s.url().to_string()));
    Ok(PeerAddress {
        endpoint_id,
        direct_addrs,
        relay_url,
    })
}

/// Resolves the target address and relay switch actually used for dialing:
/// when `RelayPolicy::Custom(urls)` is in effect and the target has no `relay_url` (e.g. a trusted
/// device with only an `EndpointId`, or an old ticket without a relay),
/// the first valid custom relay URL is backfilled automatically, fixing cross-network addressing
/// failing because `presets::Minimal` has no Pkarr DNS.
pub fn resolve_effective_dial_target(
    target: &PeerAddress,
    policy: &RelayPolicy,
) -> Result<(PeerAddress, bool), AppError> {
    let allow_relay = !matches!(policy, RelayPolicy::Disabled);
    let mut effective = target.clone();
    let missing_relay = effective
        .relay_url
        .as_deref()
        .is_none_or(|raw| raw.trim().is_empty());
    if allow_relay
        && missing_relay
        && let RelayPolicy::Custom(urls) = policy
    {
        effective.relay_url = parse_relay_policy_urls(urls)?
            .into_iter()
            .next()
            .map(|url| url.to_string());
    }
    Ok((effective, allow_relay))
}

/// Strictly converts a domain/application layer `PeerAddress` to an Iroh 1.x `EndpointAddr`;
/// whether to inject `RelayUrl` depends on the relay policy.
pub fn peer_address_to_endpoint_addr(
    peer: &PeerAddress,
    allow_relay: bool,
) -> Result<EndpointAddr, AppError> {
    let id = EndpointId::from_str(peer.endpoint_id.as_str()).map_err(|err| {
        AppError::InvalidState(format!(
            "Invalid Iroh EndpointId `{}`: {err}",
            peer.endpoint_id.as_str()
        ))
    })?;
    let mut endpoint_addr = EndpointAddr::new(id);
    for raw_addr in &peer.direct_addrs {
        let trimmed = raw_addr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let socket_addr = SocketAddr::from_str(trimmed).map_err(|err| {
            AppError::InvalidState(format!("Invalid direct socket address `{trimmed}`: {err}"))
        })?;
        if is_unusable_direct_ip(socket_addr.ip()) {
            continue;
        }
        endpoint_addr = endpoint_addr.with_ip_addr(socket_addr);
    }
    if allow_relay && let Some(raw_relay) = peer.relay_url.as_deref() {
        let trimmed = raw_relay.trim();
        if !trimmed.is_empty() {
            let relay_url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("Invalid relay address `{trimmed}`: {err}"))
            })?;
            endpoint_addr = endpoint_addr.with_relay_url(relay_url);
        }
    }
    Ok(endpoint_addr)
}

/// Builds an `nnd1:` share ticket 100% interoperable with `application::directory::ShareTicket`,
/// strictly validating and cleaning TUN Fake-IPs before encoding.
pub fn build_share_ticket(
    mut address: PeerAddress,
    device_name: Option<String>,
    os: Option<DeviceOs>,
) -> Result<String, AppError> {
    let ep_addr = peer_address_to_endpoint_addr(&address, true)?;
    address.direct_addrs = sanitize_direct_socket_addrs(ep_addr.ip_addrs().copied())
        .into_iter()
        .map(|sa| sa.to_string())
        .collect();
    ShareTicket {
        address,
        device_name,
        os,
    }
    .encode()
}

/// Parses an `nnd1:` share ticket or a bare `EndpointId`, validating every node and address field
/// with Iroh's native parser (stripping polluting TUN Fake-IPs automatically).
pub fn parse_share_ticket(raw: &str) -> Result<ShareTicket, AppError> {
    let trimmed = raw.trim();
    let mut ticket = if trimmed.starts_with(SHARE_TICKET_PREFIX) {
        ShareTicket::decode(trimmed)?
    } else {
        let endpoint_id = EndpointIdentity::parse(trimmed)?;
        ShareTicket {
            address: PeerAddress::from_endpoint(endpoint_id),
            device_name: None,
            os: None,
        }
    };
    let ep_addr = peer_address_to_endpoint_addr(&ticket.address, true)?;
    ticket.address.direct_addrs = sanitize_direct_socket_addrs(ep_addr.ip_addrs().copied())
        .into_iter()
        .map(|sa| sa.to_string())
        .collect();
    Ok(ticket)
}

/// Safely truncates a string on a UTF-8 character boundary, so multi-byte device names are never
/// cut in the middle of a character.
fn truncate_utf8_str(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
