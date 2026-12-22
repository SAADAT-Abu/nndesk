//! `IrohTransportEndpoint`'s implementation of the
//! `application::ports::transport::TransportEndpoint` port.
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::EndpointIdentity;

use crate::{
    endpoint::{CustomRelayHint, IrohTransportEndpoint},
    endpoint_builder::spawn_bounded_endpoint_close,
    net_env::{detect_local_tun_ips, sanitize_direct_socket_addrs_excluding},
};

#[async_trait::async_trait]
impl TransportEndpoint for IrohTransportEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    /// Tickets and out-of-band traversal share the interface ownership filter, so enterprise VPN
    /// addresses are never announced.
    fn local_direct_addrs(&self) -> Vec<String> {
        let Ok(endpoint) = self.current_endpoint() else {
            return Vec::new();
        };
        sanitize_direct_socket_addrs_excluding(
            endpoint.addr().ip_addrs().copied(),
            &detect_local_tun_ips(),
        )
        .into_iter()
        .map(|sa| sa.to_string())
        .collect()
    }

    fn local_net_env_snapshot(&self) -> nndesk_domain::PeerNetEnvSnapshot {
        let env = crate::net_env::detect_local_network_env();
        nndesk_domain::PeerNetEnvSnapshot {
            nat_kind: self.cached_nat_topology().into_domain(),
            has_global_ipv6: env.has_global_ipv6,
            tun_interface: env.tun_interface,
            proxy_detected: env.proxy_detected,
            hw_encode: false,
            capture_backend: String::new(),
            missing_permissions: Vec::new(),
        }
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.apply_relay_policy_with_hint(policy, CustomRelayHint::default())
            .await
    }

    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.connect_peer(target, deadline).await?;
        Ok(Box::new(transport))
    }

    /// Purpose and relay policy are orthogonal; explicit dials must also keep the user's forced
    /// relay choice.
    async fn connect_with_purpose(
        &self,
        target: PeerAddress,
        purpose: nndesk_application::ports::transport::ConnectionPurpose,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let options = crate::PeerConnectOptions::new(self.is_force_relay());
        Ok(Box::new(
            self.connect_peer_with_purpose(target, options, purpose, deadline)
                .await?,
        ))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.accept_peer().await?;
        Ok(Box::new(transport))
    }

    /// Cancels the corresponding mapping probe before closing the active endpoint, so background
    /// tasks do not keep holding network resources.
    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        let budget = ShutdownDeadline::at(deadline);
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        let endpoint = {
            let active = self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.stun.cancel.cancel();
            active.endpoint.clone()
        };

        let remaining = budget.remaining();
        if remaining.is_zero() {
            spawn_bounded_endpoint_close(endpoint);
            return Err(AppError::Timeout(
                "The deadline ran out before closing the local Iroh endpoint".to_owned(),
            ));
        }

        if tokio::time::timeout(remaining, endpoint.close())
            .await
            .is_err()
        {
            spawn_bounded_endpoint_close(endpoint);
            return Err(AppError::Timeout(
                "Closing the local Iroh endpoint exceeded the bounded deadline".to_owned(),
            ));
        }
        Ok(())
    }
}
