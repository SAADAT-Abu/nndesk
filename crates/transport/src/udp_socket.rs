//! STUN 与直连探测共用套接字选项，单个不可达候选不应中断后续收包。
//!
//! @author kongweiguang

use std::{
    io,
    net::{SocketAddr, UdpSocket},
};

/// 在注册到异步运行时前关闭 WinSock 的 UDP 端口不可达上报，保留真正的初始化错误。
#[cfg(windows)]
pub fn disable_udp_connreset(socket: &UdpSocket) -> io::Result<()> {
    use std::{os::windows::io::AsRawSocket, ptr};
    use windows_sys::Win32::Networking::WinSock::{
        SIO_UDP_CONNRESET, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
    };

    let disabled: windows_sys::core::BOOL = 0;
    let mut returned = 0;
    // SAFETY: 同步调用期间句柄由 socket 持有，输入 BOOL 与返回字节数均为有效栈地址。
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

/// 非 Windows 系统没有这项 WinSock 设置，沿用平台的 UDP 错误语义。
#[cfg(not(windows))]
pub fn disable_udp_connreset(_socket: &UdpSocket) -> io::Result<()> {
    Ok(())
}

/// 先配置再交给 Tokio，避免首次探测在套接字选项生效前发出。
pub async fn bind_resilient_udp_socket(addr: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    socket.set_nonblocking(true)?;
    disable_udp_connreset(&socket)?;
    tokio::net::UdpSocket::from_std(socket)
}

/// 这些接收错误允许继续等待其他候选；权限与套接字配置错误应交由调用方处理。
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

/// 按绑定地址族设置单播跳数，拒绝零或溢出值，避免平台截断后报告成功。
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

/// 读取当前单播 TTL/Hop Limit，供可选低 TTL 预热在结束后恢复系统原值而非硬编码。
pub fn try_get_unicast_ttl(socket: &tokio::net::UdpSocket) -> Option<u32> {
    let options = socket2::SockRef::from(socket);
    let addr = socket.local_addr().ok()?;
    match addr {
        SocketAddr::V4(_) => options.ttl_v4().ok(),
        SocketAddr::V6(_) => options.unicast_hops_v6().ok(),
    }
}

/// 恢复先前记录的原始 TTL；失败时调用方必须弃用该套接字，避免带错误跳数继续发包或交接。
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
