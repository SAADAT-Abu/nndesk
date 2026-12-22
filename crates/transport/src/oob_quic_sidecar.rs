//! Separate direct endpoint. The peer fingerprint must come from the authenticated control stream,
//! and the TLS handshake independently verifies proof of private key possession.
//! @author kongweiguang

use std::{
    fmt::Display,
    io::{self, IoSliceMut},
    net::SocketAddr,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};

use nndesk_application::AppError;
use noq::{
    AsyncUdpSocket, Runtime, UdpSender,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{self, ring},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};

use crate::oob_punch_engine::OobPunchSuccess;

pub struct EphemeralSidecarIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub cert_sha256: [u8; 32],
}

/// Gets standard SHA-256 from the fixed ring cipher suite, without implementing hashing ourselves
/// or depending on the process default provider.
pub fn cert_sha256(der: &[u8]) -> [u8; 32] {
    ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("TLS 1.3 suite")
        .common
        .hash_provider
        .hash(der)
        .as_ref()
        .try_into()
        .expect("SHA-256 length")
}

/// A separate ECDSA key is generated every time, avoiding certificate reuse across rounds.
pub fn generate_ephemeral_sidecar_identity() -> Result<EphemeralSidecarIdentity, AppError> {
    let identity =
        rcgen::generate_simple_self_signed(vec!["sidecar.invalid".into()]).map_err(transport)?;
    let cert_der = identity.cert.der().to_vec();
    Ok(EphemeralSidecarIdentity {
        cert_sha256: cert_sha256(&cert_der),
        cert_der,
        key_der: identity.signing_key.serialize_der(),
    })
}

/// Keeps the original cause of TLS, QUIC or socket failures.
fn transport(error: impl Display) -> AppError {
    AppError::Transport(error.to_string())
}

#[derive(Debug)]
struct PinnedSha256CertVerifier([u8; 32]);

impl PinnedSha256CertVerifier {
    /// This endpoint only trusts the full DER fingerprint of this round's leaf certificate.
    fn verify_pin(&self, cert: &CertificateDer<'_>) -> Result<(), Error> {
        if cert_sha256(cert.as_ref()) == self.0 {
            Ok(())
        } else {
            Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }
}

macro_rules! verify_signatures {
    () => {
        /// Even though the config only enables TLS 1.3, the legacy version entry also performs real
        /// signature verification.
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &ring::default_provider().signature_verification_algorithms,
            )
        }
        /// Binds the handshake transcript and certificate public key, stopping peers that only
        /// replay the leaf certificate.
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &ring::default_provider().signature_verification_algorithms,
            )
        }
        /// Publishes the same algorithm set as the actual verifier.
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    };
}

impl ServerCertVerifier for PinnedSha256CertVerifier {
    /// Uses control plane pinning instead of public CA and domain name trust.
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.verify_pin(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }
    verify_signatures!();
}

impl ClientCertVerifier for PinnedSha256CertVerifier {
    /// Uses the default mandatory client authentication; the empty CA hint lets the peer choose its
    /// ephemeral self-signed certificate.
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    /// Two-way pinning uses the same leaf certificate criterion.
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.verify_pin(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }
    verify_signatures!();
}

type SenderSlot = Mutex<Pin<Box<dyn UdpSender>>>;

/// Keeps the negotiated raw socket and each sender's own write readiness slot, so every handle can
/// be revoked synchronously after draining.
#[derive(Debug)]
struct SocketLease {
    socket: Box<dyn AsyncUdpSocket>,
    senders: Vec<Arc<SenderSlot>>,
    last_receive: tokio::time::Instant,
}

#[derive(Debug)]
struct LeasedSocket(Arc<Mutex<Option<SocketLease>>>);

struct LeaseOwner(Arc<Mutex<Option<SocketLease>>>);

impl Drop for LeaseOwner {
    /// Holds the revocation right from before handing over to QUIC, so cancelling mid-handshake
    /// also reclaims the port immediately.
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}
#[derive(Debug)]
struct LeasedSender(Weak<SenderSlot>);

/// Only decorates Tokio's UDP ownership; Endpoint::new takes over the winning socket as-is.
#[derive(Debug)]
struct SidecarRuntime(Arc<Mutex<Option<SocketLease>>>);

impl Runtime for SidecarRuntime {
    /// Keeps using the Tokio clock to match the protocol stack's loss and drain timers.
    fn new_timer(&self, instant: std::time::Instant) -> Pin<Box<dyn noq::AsyncTimer>> {
        noq::TokioRuntime.new_timer(instant)
    }
    /// Every QUIC driver task uses the reactor the endpoint currently lives on.
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        noq::TokioRuntime.spawn(future);
    }
    /// The original socket is registered only once, and the lease manages the close boundary of the
    /// reader and each sender uniformly.
    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        *self.0.lock().unwrap() = Some(SocketLease {
            socket: noq::TokioRuntime.wrap_udp_socket(socket)?,
            senders: Vec::new(),
            last_receive: tokio::time::Instant::now(),
        });
        Ok(Box::new(LeasedSocket(self.0.clone())))
    }
}

/// A closed logical handle can never reopen the UDP port.
fn closed() -> io::Error {
    io::ErrorKind::NotConnected.into()
}

impl UdpSender for LeasedSender {
    /// Each QUIC write task still has its own waker and only briefly borrows the sender while
    /// actually polling.
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &noq::udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.0
            .upgrade()
            .ok_or_else(closed)?
            .lock()
            .unwrap()
            .as_mut()
            .poll_send(transmit, cx)
    }
    /// Passes through platform GSO capability to keep throughput after the switch.
    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.0.upgrade().map_or(NonZeroUsize::MIN, |sender| {
            sender.lock().unwrap().max_transmit_segments()
        })
    }
}

impl AsyncUdpSocket for LeasedSocket {
    /// Strong references are concentrated in the lease, so connection clones the business layer
    /// keeps after close do not hold the port.
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        let mut guard = self.0.lock().unwrap();
        let sender = guard
            .as_mut()
            .map(|lease| {
                let sender = Arc::new(Mutex::new(lease.socket.create_sender()));
                let weak = Arc::downgrade(&sender);
                lease.senders.push(sender);
                weak
            })
            .unwrap_or_default();
        Box::pin(LeasedSender(sender))
    }
    /// Uses the existing lease lock to record the real receive time, so the heartbeat task waking
    /// late is not counted toward link liveness.
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [noq::udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut guard = self.0.lock().unwrap();
        let lease = guard.as_mut().ok_or_else(closed)?;
        let received = lease.socket.poll_recv(cx, bufs, meta);
        if matches!(received, Poll::Ready(Ok(n)) if n > 0) {
            lease.last_receive = tokio::time::Instant::now();
        }
        received
    }
    /// Reads the real winning binding and keeps the system error.
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(closed)?
            .socket
            .local_addr()
    }
    /// Passes through batch receive capability to match the platform buffer layout.
    fn max_receive_segments(&self) -> NonZeroUsize {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .map_or(NonZeroUsize::MIN, |lease| {
                lease.socket.max_receive_segments()
            })
    }
    /// Keeps the real socket's fragmentation policy to support path MTU probing.
    fn may_fragment(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|lease| lease.socket.may_fragment())
    }
}

/// Provides the same low-latency policy as the Iroh side; callers can override the budget before
/// connecting.
pub fn sidecar_transport_config() -> noq_proto::TransportConfig {
    let mut ack = noq::AckFrequencyConfig::default();
    ack.ack_eliciting_threshold(1u32.into())
        .max_ack_delay(Some(Duration::from_millis(2)));
    let mut cfg = noq_proto::TransportConfig::default();
    cfg.congestion_controller_factory(crate::default_congestion_controller_factory())
        .ack_frequency_config(Some(ack))
        .keep_alive_interval(Some(Duration::from_secs(5)))
        .max_idle_timeout(Some(noq::VarInt::from_u32(15_000).into()))
        .datagram_receive_buffer_size(Some(256 * 1024))
        .datagram_send_buffer_size(256 * 1024);
    cfg
}

pub struct DirectQuicSidecar {
    connection: noq::Connection,
    endpoint: noq::Endpoint,
    lease: LeaseOwner,
    local: SocketAddr,
    remote: SocketAddr,
}

impl DirectQuicSidecar {
    /// The client must wait for HANDSHAKE_DONE to confirm the server accepted this side's
    /// certificate.
    pub async fn establish_client(
        punched: OobPunchSuccess,
        local_id: &EphemeralSidecarIdentity,
        expected_peer_sha256: [u8; 32],
        transport_cfg: noq_proto::TransportConfig,
        timeout: Duration,
    ) -> Result<Self, AppError> {
        Self::establish(
            punched,
            local_id,
            expected_peer_sha256,
            transport_cfg,
            timeout,
            false,
        )
        .await
    }
    /// The server only admits this round's client on the verified UDP four-tuple.
    pub async fn establish_server(
        punched: OobPunchSuccess,
        local_id: &EphemeralSidecarIdentity,
        expected_peer_sha256: [u8; 32],
        transport_cfg: noq_proto::TransportConfig,
        timeout: Duration,
    ) -> Result<Self, AppError> {
        Self::establish(
            punched,
            local_id,
            expected_peer_sha256,
            transport_cfg,
            timeout,
            true,
        )
        .await
    }
    /// Both sides share the socket handover and deadline, with cross-attempt resumption and
    /// zero-RTT application data disabled.
    async fn establish(
        punched: OobPunchSuccess,
        id: &EphemeralSidecarIdentity,
        pin: [u8; 32],
        cfg: noq_proto::TransportConfig,
        timeout: Duration,
        server: bool,
    ) -> Result<Self, AppError> {
        let verifier = Arc::new(PinnedSha256CertVerifier(pin));
        let provider = Arc::new(ring::default_provider());
        let chain = vec![CertificateDer::from(id.cert_der.clone())];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone()));
        let alpn = vec![nndesk_protocol::PROTOCOL_ALPN.to_vec()];
        let (server_cfg, client_cfg) = if server {
            let mut tls = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(transport)?
                .with_client_cert_verifier(verifier)
                .with_single_cert(chain, key)
                .map_err(transport)?;
            tls.alpn_protocols = alpn;
            tls.send_tls13_tickets = 0;
            let mut config = noq::ServerConfig::with_crypto(Arc::new(
                QuicServerConfig::try_from(tls).map_err(transport)?,
            ));
            config.transport_config(Arc::new(cfg));
            (Some(config), None)
        } else {
            let mut tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(transport)?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_auth_cert(chain, key)
                .map_err(transport)?;
            tls.alpn_protocols = alpn;
            tls.resumption = rustls::client::Resumption::disabled();
            let mut config = noq::ClientConfig::new(Arc::new(
                QuicClientConfig::try_from(tls).map_err(transport)?,
            ));
            config.transport_config(Arc::new(cfg));
            (None, Some(config))
        };
        let local = punched.socket.local_addr().map_err(transport)?;
        let remote = punched.remote_addr;
        let lease = LeaseOwner(Arc::new(Mutex::new(None)));
        let endpoint = noq::Endpoint::new(
            noq::EndpointConfig::default(),
            server_cfg,
            punched.socket,
            Arc::new(SidecarRuntime(lease.0.clone())),
        )
        .map_err(transport)?;
        let connection = tokio::time::timeout(timeout, async {
            let conn = if let Some(config) = client_cfg {
                endpoint
                    .connect_with(config, remote, "sidecar.invalid")
                    .map_err(transport)?
                    .await
                    .map_err(transport)?
            } else {
                loop {
                    let incoming = endpoint
                        .accept()
                        .await
                        .ok_or_else(|| transport("The endpoint is closed"))?;
                    if incoming.remote_address() == remote {
                        break incoming.await.map_err(transport)?;
                    }
                    incoming.ignore();
                }
            };
            conn.handshake_confirmed().await.map_err(transport)?;
            if let Some(reason) = conn.close_reason() {
                return Err(transport(reason));
            }
            if conn.rtt(noq::PathId::ZERO).is_none_or(|rtt| rtt.is_zero()) {
                return Err(transport("No valid direct RTT"));
            }
            Ok(conn)
        })
        .await
        .map_err(|_| AppError::Timeout("Direct QUIC handshake".into()))??;
        endpoint.set_server_config(None);
        Ok(Self {
            connection,
            endpoint,
            lease,
            local,
            remote,
        })
    }
    /// Allows adapters to borrow or clone the same authenticated connection.
    pub fn connection(&self) -> &noq::Connection {
        &self.connection
    }
    /// Time is only read after the QUIC inbound counter grows, and raw UDP data alone cannot renew.
    /// Keepalive stops when the lease is revoked.
    pub(crate) fn last_receive(&self) -> Option<tokio::time::Instant> {
        self.lease
            .0
            .lock()
            .unwrap()
            .as_ref()
            .map(|lease| lease.last_receive)
    }
    /// Returns the peer address verified by both the probe and the handshake.
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote
    }
    /// Records the port so resource reclamation can be checked after close.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
    /// Only queries this sidecar's default path.
    pub fn rtt(&self) -> Duration {
        self.connection.rtt(noq::PathId::ZERO).unwrap_or_default()
    }
    /// Passes through QUIC statistics for link evaluation after the upgrade.
    pub fn stats(&self) -> noq::ConnectionStats {
        self.connection.stats()
    }
    /// Uses the protocol stack's terminal state to avoid extra state synchronization.
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }
    /// Waits for QUIC to drain, then synchronously revokes the actual socket, even if upper layers
    /// still hold stream or connection clones.
    pub async fn close(&self, reason: &[u8]) {
        self.connection.close(0u32.into(), reason);
        self.endpoint.close(0u32.into(), reason);
        let _ = tokio::time::timeout(Duration::from_millis(500), self.endpoint.wait_idle()).await;
        self.lease.0.lock().unwrap().take();
    }
}
