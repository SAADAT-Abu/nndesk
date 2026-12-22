//! Verifies the actual receive queue and hop count options on the loopback interface, avoiding a
//! dependency on public reachability.
//!
//! @author kongweiguang

use nndesk_transport::{bind_resilient_udp_socket, is_transient_udp_recv_error, try_set_low_ttl};
use socket2::SockRef;
use std::{
    io::{self, ErrorKind},
    net::SocketAddr,
    time::Duration,
};
use tokio::{net::UdpSocket, time::timeout};

/// First send to a released port, then reply from an active port, requiring the first receive to
/// succeed.
#[tokio::test]
async fn closed_loopback_port_does_not_poison_next_receive() -> io::Result<()> {
    let bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let receiver = bind_resilient_udp_socket(bind_addr).await?;
    let sender = UdpSocket::bind(bind_addr).await?;
    let closed = std::net::UdpSocket::bind(bind_addr)?.local_addr()?;
    receiver.send_to(b"probe", closed).await?;
    sender.send_to(b"reply", receiver.local_addr()?).await?;
    let mut buf = [0; 32];
    let (len, source) = timeout(Duration::from_secs(2), receiver.recv_from(&mut buf)).await??;
    assert_eq!(&buf[..len], b"reply");
    assert_eq!(source, sender.local_addr()?);
    Ok(())
}

/// Allows the next receive to recover, retrying only on the agreed transient errors.
#[test]
fn transient_errors_exclude_permanent_failures() {
    for kind in [
        ErrorKind::ConnectionReset,
        ErrorKind::Interrupted,
        ErrorKind::WouldBlock,
        ErrorKind::ConnectionRefused,
        ErrorKind::ConnectionAborted,
    ] {
        assert!(is_transient_udp_recv_error(&kind.into()));
    }
    for kind in [ErrorKind::PermissionDenied, ErrorKind::InvalidInput] {
        assert!(!is_transient_udp_recv_error(&kind.into()));
    }
    #[cfg(windows)]
    for raw in [10052, 10054] {
        assert!(is_transient_udp_recv_error(&io::Error::from_raw_os_error(
            raw
        )));
    }
}

/// Reads back the kernel hop count per address family, confirming illegal values do not change the
/// existing setting and it can be restored after probing.
#[tokio::test]
async fn unicast_hop_limits_can_be_restored() -> io::Result<()> {
    for addr in [
        SocketAddr::from(([127, 0, 0, 1], 0)),
        SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
    ] {
        let socket = match bind_resilient_udp_socket(addr).await {
            Err(err)
                if addr.is_ipv6()
                    && matches!(
                        err.kind(),
                        ErrorKind::AddrNotAvailable | ErrorKind::Unsupported
                    ) =>
            {
                continue;
            }
            result => result?,
        };
        let options = SockRef::from(&socket);
        let hops = || {
            if addr.is_ipv4() {
                options.ttl_v4()
            } else {
                options.unicast_hops_v6()
            }
        };
        let original = hops()?;
        for valid in [1, 255] {
            assert!(try_set_low_ttl(&socket, valid));
            assert_eq!(hops()?, valid);
        }
        for invalid in [0, 256, u32::MAX] {
            assert!(!try_set_low_ttl(&socket, invalid));
            assert_eq!(hops()?, 255);
        }
        // On macOS/BSD, `IPV6_UNICAST_HOPS` of a newly created IPv6 socket returns a kernel
        // sentinel value (-1/0) by default,
        // not an explicit `1..=255` hop count; consistent with production `oob_punch_engine`, it
        // falls back to restoring 64.
        let restore_ttl = if (1..=255).contains(&original) {
            original
        } else {
            64
        };
        assert!(try_set_low_ttl(&socket, restore_ttl));
        assert_eq!(hops()?, restore_ttl);
    }
    Ok(())
}
