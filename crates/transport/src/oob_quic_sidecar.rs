//! 独立直连端点。对端指纹必须来自已认证的控制流，TLS 握手再独立验证私钥持有证明。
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

/// 从固定 ring 密码套件取得标准 SHA-256，无需自行实现散列或依赖进程默认 provider。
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

/// 每次生成独立的 ECDSA 密钥，避免跨轮证书复用。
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

/// 保留 TLS、QUIC 或 socket 故障的原始原因。
fn transport(error: impl Display) -> AppError {
    AppError::Transport(error.to_string())
}

#[derive(Debug)]
struct PinnedSha256CertVerifier([u8; 32]);

impl PinnedSha256CertVerifier {
    /// 此端点只信任本轮叶证书的完整 DER 指纹。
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
        /// 即使配置只启用 TLS 1.3，旧版本入口也执行真实的签名校验。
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
        /// 绑定握手 transcript 与证书公钥，阻止仅重放叶证书的对端。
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
        /// 发布与实际验签器一致的算法集。
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    };
}

impl ServerCertVerifier for PinnedSha256CertVerifier {
    /// 以控制面钉扎代替公共 CA 和域名信任。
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
    /// 使用默认的强制客户端认证，空 CA 提示允许对端选择其临时自签证书。
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    /// 双向钉扎使用相同的叶证书判据。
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

/// 保留已协商的原始 socket 和各自独立的写就绪槽，排空后可同步撤销全部句柄。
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
    /// 从移交给 QUIC 前开始持有撤销权，握手中途取消时同样立即收回端口。
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}
#[derive(Debug)]
struct LeasedSender(Weak<SenderSlot>);

/// 仅装饰 Tokio 的 UDP 所有权，Endpoint::new 原样接管获胜 socket。
#[derive(Debug)]
struct SidecarRuntime(Arc<Mutex<Option<SocketLease>>>);

impl Runtime for SidecarRuntime {
    /// 沿用 Tokio 时钟以匹配协议栈的丢包和排空定时器。
    fn new_timer(&self, instant: std::time::Instant) -> Pin<Box<dyn noq::AsyncTimer>> {
        noq::TokioRuntime.new_timer(instant)
    }
    /// 所有 QUIC 驱动任务使用端点当前所在的 reactor。
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        noq::TokioRuntime.spawn(future);
    }
    /// 原套接字只注册一次，租约统一管理读端和各个发送器的关闭边界。
    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        *self.0.lock().unwrap() = Some(SocketLease {
            socket: noq::TokioRuntime.wrap_udp_socket(socket)?,
            senders: Vec::new(),
            last_receive: tokio::time::Instant::now(),
        });
        Ok(Box::new(LeasedSocket(self.0.clone())))
    }
}

/// 已关闭的逻辑句柄永远不能重新打开 UDP 端口。
fn closed() -> io::Error {
    io::ErrorKind::NotConnected.into()
}

impl UdpSender for LeasedSender {
    /// 每个 QUIC 写任务仍有独立 waker，只在实际轮询期间短暂借用发送器。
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
    /// 透传平台 GSO 能力以维持切换后的吞吐。
    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.0.upgrade().map_or(NonZeroUsize::MIN, |sender| {
            sender.lock().unwrap().max_transmit_segments()
        })
    }
}

impl AsyncUdpSocket for LeasedSocket {
    /// 强引用集中在租约中，业务层保留关闭后的连接克隆也不会占用端口。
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
    /// 利用已有租约锁记录真实收包时刻，不把心跳协程晚醒的时间算入链路存活期。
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
    /// 读取真实的获胜绑定并保留系统错误。
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(closed)?
            .socket
            .local_addr()
    }
    /// 透传批量接收能力以匹配平台缓冲布局。
    fn max_receive_segments(&self) -> NonZeroUsize {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .map_or(NonZeroUsize::MIN, |lease| {
                lease.socket.max_receive_segments()
            })
    }
    /// 沿用真实 socket 的分片策略以支持路径 MTU 探测。
    fn may_fragment(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|lease| lease.socket.may_fragment())
    }
}

/// 提供与 Iroh 侧一致的低延迟策略，调用方可在建链前覆盖预算。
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
    /// 客户端必须等待 HANDSHAKE_DONE，确认服务端已接受本端证书。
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
    /// 服务端只接纳已验证 UDP 四元组上的本轮客户端。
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
    /// 两端共用 socket 交接与截止时间，禁用跨尝试恢复和零往返应用数据。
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
                        .ok_or_else(|| transport("端点已关闭"))?;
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
                return Err(transport("无有效的直连 RTT"));
            }
            Ok(conn)
        })
        .await
        .map_err(|_| AppError::Timeout("直连 QUIC 握手".into()))??;
        endpoint.set_server_config(None);
        Ok(Self {
            connection,
            endpoint,
            lease,
            local,
            remote,
        })
    }
    /// 允许适配器借用或克隆同一条已认证连接。
    pub fn connection(&self) -> &noq::Connection {
        &self.connection
    }
    /// 仅在 QUIC 入站计数增长后读取时间，裸 UDP 数据不能单独续期。租约撤销时停止保活。
    pub(crate) fn last_receive(&self) -> Option<tokio::time::Instant> {
        self.lease
            .0
            .lock()
            .unwrap()
            .as_ref()
            .map(|lease| lease.last_receive)
    }
    /// 返回探测与握手共同验证的对端地址。
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote
    }
    /// 记录端口以支持关闭后核对资源回收。
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
    /// 仅查询本 sidecar 的默认路径。
    pub fn rtt(&self) -> Duration {
        self.connection.rtt(noq::PathId::ZERO).unwrap_or_default()
    }
    /// 透传 QUIC 统计，用于升级后链路评估。
    pub fn stats(&self) -> noq::ConnectionStats {
        self.connection.stats()
    }
    /// 采用协议栈终态避免额外的状态同步。
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }
    /// 等待 QUIC 排空后同步撤销实际 socket，即使上层仍保留流或连接克隆。
    pub async fn close(&self, reason: &[u8]) {
        self.connection.close(0u32.into(), reason);
        self.endpoint.close(0u32.into(), reason);
        let _ = tokio::time::timeout(Duration::from_millis(500), self.endpoint.wait_idle()).await;
        self.lease.0.lock().unwrap().take();
    }
}
