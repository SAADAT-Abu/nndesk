//! Two-stage STUN regression on the same hole punching port. @author kongweiguang
use super::*;

/// When the primary node returns an invalid mapping, the backup node should receive a probe from
/// the original port and return a usable candidate.
#[tokio::test]
async fn fallback_preserves_punch_socket() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let fallback = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let fallback_host = fallback.local_addr().unwrap().to_string();
    let servers = [fallback_host.as_str()];
    let extras = [primary.local_addr().unwrap()];
    let responder = async {
        for (server, ip) in [(&primary, [0, 0, 0, 0]), (&fallback, [61, 183, 115, 203])] {
            let mut packet = [0; 32];
            let (_, source) = server.recv_from(&mut packet).await.unwrap();
            assert_eq!(source, socket.local_addr().unwrap());
            packet[..4].copy_from_slice(&[1, 1, 0, 12]);
            packet[20..28].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x12, 0x34]);
            packet[28..].copy_from_slice(&ip);
            server.send_to(&packet, source).await.unwrap();
        }
    };
    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &[], &extras, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(
        probe.external_addr,
        Some("61.183.115.203:4660".parse().unwrap())
    );
}
