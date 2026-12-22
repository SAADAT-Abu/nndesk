//! Underlying forced relay dial options for `SetForceRelay`, addressing locked to pure
//! `TransportAddr::Relay`,
//! single-path QUIC config, and a path watch guard that **disconnects on violation** during the
//! connection.
//!
//! Design and constraints:
//! - **Never create a second `iroh::Endpoint` with the same `secret_key`**: `iroh-relay` dedupes
//!   sessions per public key,
//!   so two `Endpoint`s with the same private key kick each other off at the relay, causing a
//!   disconnect storm;
//! - **Locked at the addressing layer**: the dialed `EndpointAddr` is strictly narrowed to a single
//!   `TransportAddr::Relay`
//!   (falling back to the local active Home Relay when the target has no `relay_url`), stripping
//!   every direct IP candidate first;
//! - **Tightened connection-level parameters**: `iroh 1.5`'s `QuicTransportConfigBuilder` silently
//!   ignores multipath/QNT values below the recommended minimum
//!   (at least 9 paths, 8 remote hole punching addresses), so connection-level parameters
//!   **cannot** really turn off native
//!   hole punching; this layer only weakens it and cannot be relied on as a guarantee;
//! - **The real guarantee is `RelayOnlyGuard`**: `iroh 1.5` lets the peer (or a selected path left
//!   over from an earlier direct connection of the same identity)
//!   open IP paths on the same connection, and the public API offers no per-path close, so the only
//!   trustworthy approach is
//!   **continuously watching the actual path selection and the packets actually carried**: as soon
//!   as any IP path is selected or has really carried datagrams,
//!   the connection is closed immediately (fail-closed), never letting "forced secure relay"
//!   silently run direct;
//! - when only a standby IP path exists (not yet carrying traffic), the connection is kept but its
//!   state is honestly downgraded, so the UI/HUD reports the real path.
//!
//! @author kongweiguang

use std::{
    future::Future,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use iroh::{
    EndpointAddr, EndpointId, RelayUrl, TransportAddr,
    endpoint::{ConnectOptions, Connection, QuicTransportConfig, VarInt},
};
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};

use crate::endpoint_builder::{base_quic_transport_config_builder, parse_relay_policy_urls};

/// Dial behaviour options for a single `connect_peer_with_options`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerConnectOptions {
    /// Whether this connection is forced to stay anchored on the `iroh-relay` relay path
    /// throughout, forbidding direct IP dials and hole punching switches.
    pub force_relay: bool,
}

impl PeerConnectOptions {
    /// Builds connection options from the given `force_relay` flag.
    pub const fn new(force_relay: bool) -> Self {
        Self { force_relay }
    }

    /// Builds connection options with forced relay mode on.
    pub const fn force_relay() -> Self {
        Self { force_relay: true }
    }
}

/// `iroh 1.5` ignores multipath/QNT values below the recommended minimum and warns, so the legal
/// minimums are used here:
/// multipath concurrency accepts at least `MAX_MULTIPATH_PATHS + 1 = 9`, and QNT remote addresses
/// at least `8`.
/// The real forced relay guarantee comes from [`RelayOnlyGuard`] as a fallback during the
/// connection, not from these two parameters.
const FORCE_RELAY_MIN_MULTIPATH_PATHS: u32 = 9;
const FORCE_RELAY_MIN_QNT_ADDRESSES: u8 = 8;

/// Forced relay path watch period: must be far shorter than one business round trip, so it
/// disconnects before an IP path really carries traffic.
const RELAY_ONLY_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Application-level close code used when forced relay is broken underneath, so both sides' logs
/// and statistics can tell it apart.
pub const FORCE_RELAY_VIOLATION_CLOSE_CODE: u32 = 0x4641_494c;

/// Builds a connection-level `QuicTransportConfig` with limited minimum concurrency and observed
/// address reporting disabled.
pub fn build_force_relay_quic_transport_config() -> QuicTransportConfig {
    base_quic_transport_config_builder()
        .max_concurrent_multipath_paths(FORCE_RELAY_MIN_MULTIPATH_PATHS)
        .max_remote_nat_traversal_addresses(FORCE_RELAY_MIN_QNT_ADDRESSES)
        .send_observed_address_reports(false)
        .receive_observed_address_reports(false)
        .build()
}

/// Builds the `iroh::endpoint::ConnectOptions` dedicated to forced relay.
pub fn build_force_relay_connect_options() -> ConnectOptions {
    ConnectOptions::new().with_transport_config(build_force_relay_quic_transport_config())
}

/// Resolves the only effective `RelayUrl` in forced relay mode:
/// 1. prefers the `target.relay_url` the target carries explicitly;
/// 2. when the target carries none, falls back to the local `Endpoint`'s current active Home Relay
///    (`local_home_relay`);
/// 3. on cold start before the handshake completes under `RelayPolicy::Custom`, falls back to the
///    first validated custom relay URL.
pub fn resolve_force_relay_url(
    target: &PeerAddress,
    policy: &RelayPolicy,
    local_home_relay: Option<&str>,
) -> Result<RelayUrl, AppError> {
    if matches!(policy, RelayPolicy::Disabled) {
        return Err(AppError::InvalidState(
            "The public relay is disabled (RelayPolicy::Disabled), so a forced secure relay connection cannot be opened".to_owned(),
        ));
    }

    if let Some(raw) = target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return RelayUrl::from_str(raw).map_err(|err| {
            AppError::InvalidState(format!("Invalid target relay address `{raw}`: {err}"))
        });
    }

    if let Some(home) = local_home_relay.map(str::trim).filter(|s| !s.is_empty()) {
        return RelayUrl::from_str(home).map_err(|err| {
            AppError::InvalidState(format!(
                "Invalid active local Home Relay address `{home}`: {err}"
            ))
        });
    }

    if let RelayPolicy::Custom(urls) = policy
        && let Some(first) = parse_relay_policy_urls(urls)?.into_iter().next()
    {
        return Ok(first);
    }

    Err(AppError::InvalidState(
        "The target has no relay address and this computer is not connected to its Home Relay yet, so a forced secure relay connection cannot be established for now".to_owned(),
    ))
}

/// Builds a forced relay `EndpointAddr` containing only a single `TransportAddr::Relay` (stripping
/// every direct `SocketAddr`).
pub fn build_force_relay_endpoint_addr(
    target: &PeerAddress,
    policy: &RelayPolicy,
    local_home_relay: Option<&str>,
) -> Result<EndpointAddr, AppError> {
    let id = EndpointId::from_str(target.endpoint_id.as_str()).map_err(|err| {
        AppError::InvalidState(format!(
            "Invalid Iroh EndpointId `{}`: {err}",
            target.endpoint_id.as_str()
        ))
    })?;
    let relay_url = resolve_force_relay_url(target, policy, local_home_relay)?;
    Ok(EndpointAddr::from_parts(
        id,
        [TransportAddr::Relay(relay_url)],
    ))
}

/// Watch sample of a single path: keeps only the facts needed to judge the forced relay contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForceRelayPathSample {
    /// Whether the path goes through `iroh-relay`.
    pub is_relay: bool,
    /// Whether `iroh` has currently selected the path as the business path.
    pub selected: bool,
    /// Number of datagrams the path has actually sent (greater than 0 means traffic really went
    /// direct).
    pub datagrams_sent: u64,
}

/// Forced relay path verdict.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ForceRelayPathVerdict {
    /// Only relay paths (or no path yet); the contract holds.
    #[default]
    RelayOnly,
    /// An IP path not yet carrying traffic exists: still relayed, but must be reported as
    /// downgraded honestly.
    BackupIpPath,
    /// An IP path has been selected or has carried packets: must disconnect immediately
    /// (fail-closed).
    DirectInUse,
}

/// Pure verdict function: only "relay paths" can be considered as satisfying the forced relay
/// contract.
///
/// Design constraint: `iroh 1.5` actively opens the historically selected path on a new connection
/// during `select_path`,
/// so "an IP path exists" alone is not enough to judge a leak, but "selected" or "has sent packets"
/// is enough to judge that traffic went direct.
pub fn classify_force_relay_paths(samples: &[ForceRelayPathSample]) -> ForceRelayPathVerdict {
    let mut backup_ip = false;
    for sample in samples {
        if sample.is_relay {
            continue;
        }
        if sample.selected || sample.datagrams_sent > 0 {
            return ForceRelayPathVerdict::DirectInUse;
        }
        backup_ip = true;
    }
    if backup_ip {
        ForceRelayPathVerdict::BackupIpPath
    } else {
        ForceRelayPathVerdict::RelayOnly
    }
}

/// Forced relay connection state, for the HUD/diagnostics to show honestly (never showing a
/// connection that breaks the contract as relayed).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelayOnlyState {
    /// Only relay paths; the contract holds.
    #[default]
    RelayOnly,
    /// A standby IP path exists but traffic still goes through the relay: state downgraded and
    /// watching continues.
    BackupIpPath,
    /// Direct traffic detected: the connection has been forcibly disconnected.
    Violated,
    /// The connection has ended and watching has stopped.
    Finished,
}

impl RelayOnlyState {
    const fn code(self) -> u8 {
        match self {
            Self::RelayOnly => 0,
            Self::BackupIpPath => 1,
            Self::Violated => 2,
            Self::Finished => 3,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::BackupIpPath,
            2 => Self::Violated,
            3 => Self::Finished,
            _ => Self::RelayOnly,
        }
    }

    /// Whether the user-visible promise "all traffic goes through the relay" still holds.
    pub const fn is_relay_only(self) -> bool {
        matches!(self, Self::RelayOnly | Self::BackupIpPath | Self::Finished)
    }
}

/// Reads `iroh`'s current paths and projects them into verdict samples.
fn sample_paths(conn: &Connection) -> Vec<ForceRelayPathSample> {
    conn.paths()
        .iter()
        .map(|path| ForceRelayPathSample {
            is_relay: path.is_relay(),
            selected: path.is_selected(),
            datagrams_sent: path.stats().udp_tx.datagrams,
        })
        .collect()
}

/// Judges whether the current connection still satisfies the forced relay contract (also checked
/// once right when dialing completes).
pub fn classify_force_relay_connection(conn: &Connection) -> ForceRelayPathVerdict {
    classify_force_relay_paths(&sample_paths(conn))
}

/// Forced relay connection watch guard: closes the connection immediately and records the state
/// when direct traffic is found.
pub struct RelayOnlyGuard {
    state: Arc<AtomicU8>,
    task: tokio::task::JoinHandle<()>,
}

impl RelayOnlyGuard {
    /// Starts the guard for an established relayed connection; the task ends automatically when the
    /// connection closes or the guard is dropped.
    pub fn spawn(conn: Connection) -> Self {
        let state = Arc::new(AtomicU8::new(RelayOnlyState::RelayOnly.code()));
        let published = state.clone();
        let task = tokio::spawn(async move {
            let closed: std::pin::Pin<
                Box<dyn Future<Output = iroh::endpoint::ConnectionError> + Send>,
            > = Box::pin(conn.closed());
            tokio::pin!(closed);
            // The first sample after connecting shares the verdict with the pre-dial check: the
            // earlier it is found, the fewer packets land on the direct path.
            if classify_force_relay_connection(&conn) == ForceRelayPathVerdict::DirectInUse {
                published.store(RelayOnlyState::Violated.code(), Ordering::Release);
                conn.close(
                    VarInt::from_u32(FORCE_RELAY_VIOLATION_CLOSE_CODE),
                    b"force relay: direct path in use",
                );
                return;
            }
            loop {
                tokio::select! {
                    _ = &mut closed => {
                        published.store(RelayOnlyState::Finished.code(), Ordering::Release);
                        return;
                    }
                    _ = tokio::time::sleep(RELAY_ONLY_POLL_INTERVAL) => {
                        match classify_force_relay_connection(&conn) {
                            ForceRelayPathVerdict::DirectInUse => {
                                published.store(RelayOnlyState::Violated.code(), Ordering::Release);
                                conn.close(
                                    VarInt::from_u32(FORCE_RELAY_VIOLATION_CLOSE_CODE),
                                    b"force relay: direct path in use",
                                );
                                return;
                            }
                            ForceRelayPathVerdict::BackupIpPath => {
                                published.store(RelayOnlyState::BackupIpPath.code(), Ordering::Release);
                            }
                            ForceRelayPathVerdict::RelayOnly => {
                                published.store(RelayOnlyState::RelayOnly.code(), Ordering::Release);
                            }
                        }
                    }
                }
            }
        });
        Self { state, task }
    }

    /// Returns the forced relay state from the latest sample.
    pub fn state(&self) -> RelayOnlyState {
        RelayOnlyState::from_code(self.state.load(Ordering::Acquire))
    }
}

impl Drop for RelayOnlyGuard {
    /// Stops sampling when the session ends, so background tasks do not leak.
    fn drop(&mut self) {
        self.task.abort();
    }
}
