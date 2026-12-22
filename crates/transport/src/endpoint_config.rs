//! Module defining the `IrohTransportEndpoint` startup config and chained builder.
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::ports::transport::RelayPolicy;

use crate::{endpoint_builder::CustomRelayHint, video_queue::VideoQueueConfig};

const DEFAULT_ONLINE_TIMEOUT: Duration = Duration::from_secs(4);

/// Startup parameters needed to build an `IrohTransportEndpoint`.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub oob_timing: crate::p2p_upgrade_actor::OobUpgradeTimingConfig,
    pub secret_key: Option<[u8; 32]>,
    pub relay_policy: RelayPolicy,
    pub custom_relay_hint: CustomRelayHint,
    pub proxy_url: Option<String>,
    pub accept_incoming: bool,
    pub accept_standalone_app: bool,
    pub enable_mdns: bool,
    pub online_timeout: Duration,
    pub strict_online_check: bool,
    pub enable_domestic_stun_probe: bool,
    pub bind_loopback_only: bool,
    pub force_relay: bool,
    pub video_queue: VideoQueueConfig,
}

impl Default for EndpointConfig {
    /// The app ALPN is opened only after the composition root confirms an interactive environment,
    /// so the service process never accepts it implicitly.
    fn default() -> Self {
        Self {
            secret_key: None,
            oob_timing: Default::default(),
            relay_policy: RelayPolicy::DefaultN0,
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            accept_standalone_app: false,
            enable_mdns: true,
            online_timeout: DEFAULT_ONLINE_TIMEOUT,
            strict_online_check: false,
            enable_domestic_stun_probe: true,
            bind_loopback_only: false,
            force_relay: false,
            video_queue: VideoQueueConfig::default(),
        }
    }
}

impl EndpointConfig {
    /// Builds a lightweight config with public relays disabled, bound only to the local loopback
    /// interface, so tests never touch public N0.
    pub fn loopback() -> Self {
        Self {
            secret_key: None,
            relay_policy: RelayPolicy::Disabled,
            oob_timing: Default::default(),
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            accept_standalone_app: false,
            enable_mdns: false,
            online_timeout: Duration::ZERO,
            strict_online_check: false,
            enable_domestic_stun_probe: false,
            bind_loopback_only: true,
            force_relay: false,
            video_queue: VideoQueueConfig::default(),
        }
    }

    /// Sets the 32-byte persistent Ed25519 private key seed.
    pub fn with_secret_key(mut self, key_bytes: [u8; 32]) -> Self {
        self.secret_key = Some(key_bytes);
        self
    }

    /// Sets the three-state relay policy at startup.
    pub fn with_relay_policy(mut self, policy: RelayPolicy) -> Self {
        self.relay_policy = policy;
        self
    }

    /// Sets the custom relay's QUIC QAD port and extra trusted certificate hints.
    pub fn with_custom_relay_hint(mut self, hint: CustomRelayHint) -> Self {
        self.custom_relay_hint = hint;
        self
    }

    /// Sets an explicit HTTP/HTTPS proxy address.
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// Controls whether LAN mDNS address discovery is enabled.
    pub fn with_mdns(mut self, enabled: bool) -> Self {
        self.enable_mdns = enabled;
        self
    }

    /// Sets the budget cap for waiting for the Home Relay to come online at startup.
    pub fn with_online_timeout(mut self, timeout: Duration) -> Self {
        self.online_timeout = timeout;
        self
    }

    /// Sets whether waiting for the Home Relay timing out is a strict error that aborts the bind.
    pub fn with_strict_online_check(mut self, strict: bool) -> Self {
        self.strict_online_check = strict;
        self
    }

    /// Controls whether the domestic STUN port mapping pre-probe runs in `DefaultN0` and
    /// self-hosted `Custom` relay modes.
    pub fn with_domestic_stun_probe(mut self, enabled: bool) -> Self {
        self.enable_domestic_stun_probe = enabled;
        self
    }

    /// Controls whether default outbound dials use forced secure relay (only
    /// `TransportAddr::Relay`, with connection-level hole punching switches disabled).
    pub fn with_force_relay(mut self, force_relay: bool) -> Self {
        self.force_relay = force_relay;
        self
    }

    /// Sets the video send queue capacity and timeout parameters.
    pub fn with_video_queue(mut self, video_queue: VideoQueueConfig) -> Self {
        self.video_queue = video_queue;
        self
    }
}
