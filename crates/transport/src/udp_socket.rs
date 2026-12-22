//! Socket options shared by STUN and direct probes; a single unreachable candidate should not stop
//! later receives.
//!
//! @author kongweiguang

use std::{
    io,
    net::{SocketAddr, UdpSocket},
};

/// Turns off WinSock UDP port unreachable reporting before registering with the async runtime,
/// keeping real initialization errors.
#[cfg(windows)]
pub fn disable_udp_connreset(socket: &UdpSocket) -> io::Result<()> {
    use std::{os::windows::io::AsRawSocket, ptr};
    use windows_sys::Win32::Networking::WinSock::{
        SIO_UDP_CONNRESET, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
    };

    let disabled: windows_sys::core::BOOL = 0;
    let mut returned = 0;
    // SAFETY: the handle is held by socket during the synchronous call, and the input BOOL and
    // returned byte count are valid stack addresses.
    let status = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as _,
            SIO_UDP_CONNRESET,
            ptr::from_ref(&disabled).cast(),
            size_of_val(&disabled) as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
            None,
        )
    };
    if status == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

/// Non-Windows systems have no such WinSock setting and keep the platform's UDP error semantics.
#[cfg(not(windows))]
pub fn disable_udp_connreset(_socket: &UdpSocket) -> io::Result<()> {
    Ok(())
}

/// Configures first, then hands over to Tokio, so the first probe is never sent before the socket
/// options take effect.
pub async fn bind_resilient_udp_socket(addr: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    socket.set_nonblocking(true)?;
    disable_udp_connreset(&socket)?;
    tokio::net::UdpSocket::from_std(socket)
}

/// These receive errors allow waiting for other candidates; permission and socket configuration
/// errors should be left to the caller.
pub fn is_transient_udp_recv_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(10054 | 10052)) {
        return true;
    }
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
    )
}

/// Sets the unicast hop count by the bound address family, rejecting zero or overflowing values so
/// platform truncation is not reported as success.
pub fn try_set_low_ttl(socket: &tokio::net::UdpSocket, ttl: u32) -> bool {
    if !(1..=255).contains(&ttl) {
        return false;
    }
    let options = socket2::SockRef::from(socket);
    socket
        .local_addr()
        .and_then(|addr| match addr {
            SocketAddr::V4(_) => options.set_ttl_v4(ttl),
            SocketAddr::V6(_) => options.set_unicast_hops_v6(ttl),
        })
        .is_ok()
}

/// Reads the current unicast TTL/Hop Limit, so the optional low-TTL warm-up can restore the
/// original system value afterwards instead of a hard-coded one.
pub fn try_get_unicast_ttl(socket: &tokio::net::UdpSocket) -> Option<u32> {
    let options = socket2::SockRef::from(socket);
    let addr = socket.local_addr().ok()?;
    match addr {
        SocketAddr::V4(_) => options.ttl_v4().ok(),
        SocketAddr::V6(_) => options.unicast_hops_v6().ok(),
    }
}

/// Restores the previously recorded original TTL; on failure the caller must abandon the socket, so
/// it does not keep sending or hand over with the wrong hop count.
pub fn restore_unicast_ttl(socket: &tokio::net::UdpSocket, ttl: u32) -> bool {
    if !(1..=255).contains(&ttl) {
        return false;
    }
    let options = socket2::SockRef::from(socket);
    socket
        .local_addr()
        .and_then(|addr| match addr {
            SocketAddr::V4(_) => options.set_ttl_v4(ttl),
            SocketAddr::V6(_) => options.set_unicast_hops_v6(ttl),
        })
        .is_ok()
}
