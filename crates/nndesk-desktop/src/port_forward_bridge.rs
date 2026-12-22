//! Plane 3 TCP 端口映射双向字节流桥接子模块（主控端入站隧道握手与热重连、被控端目标连接与全双工流转发）。
//!
//! 设计约束：
//! - 首帧 `PortForwardFrame::Open` 读取受会话取消令牌与 5s 握手超时保护，防止半开流永久挂起；
//! - `bridge_tcp_and_bulk` 完整支持标准 TCP 半关闭（Half-Close）：任一侧正常 EOF（`Ok(0)` 或收到 `Close`）
//!   仅向对向发送 `Close` / `shutdown()` FIN 信号并保留另一半方向排空（上限 10s），确保 HTTP/1.0、`curl`
//!   及请求发完立即半关闭写端的客户端完整收到被控端响应字节；仅在传输异常或取消时立即中止双向任务。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::PortProtocol;
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::port_forward_runtime::TransportRefreshFn;

const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_FORWARD_HALF_CLOSE_DRAIN: Duration = Duration::from_secs(10);
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// 主控端单条入站 TCP 隧道桥接参数规格，避免过多位置参数。
pub(crate) struct ViewerTcpTunnelSpec {
    pub(crate) transport_slot: Arc<RwLock<Arc<dyn PeerTransport>>>,
    pub(crate) refresher: Option<TransportRefreshFn>,
    pub(crate) stream_id: u64,
    pub(crate) rule_id: Uuid,
    pub(crate) target_host: String,
    pub(crate) target_port: u16,
    pub(crate) cancel: CancellationToken,
}

/// 被控端处理单条 Plane 3 `PortForward` 批量流：真实连接目标 TCP 服务并双向转发载荷。
pub async fn handle_host_port_forward_stream(
    stream: Box<dyn BulkStream>,
    cancel: CancellationToken,
) {
    let open_frame = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stream.close().await;
            return;
        }
        res = tokio::time::timeout(PORT_FORWARD_CONNECT_TIMEOUT, stream.recv_frame()) => match res {
            Ok(Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open {
                stream_id,
                protocol,
                target_host,
                target_port,
                ..
            })))) => (stream_id, protocol, target_host, target_port),
            _ => {
                let _ = stream.close().await;
                return;
            }
        }
    };
    let (stream_id, protocol, target_host, target_port) = open_frame;

    if protocol != PortProtocol::Tcp {
        let _ = stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id,
                accepted: false,
                reason: Some(
                    "The host currently only supports the TCP port forwarding protocol".to_owned(),
                ),
            }))
            .await;
        let _ = stream.close().await;
        return;
    }

    let connect_host = {
        let trimmed = target_host.trim();
        if trimmed.is_empty() {
            "127.0.0.1"
        } else {
            trimmed
        }
    };
    let connect_res = tokio::time::timeout(
        PORT_FORWARD_CONNECT_TIMEOUT,
        TcpStream::connect((connect_host, target_port)),
    )
    .await;

    let tcp = match connect_res {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!(
                        "The host failed to connect to the target {connect_host}:{target_port}: {err}"
                    )),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
        Err(_) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!(
                        "The host timed out connecting to the target {connect_host}:{target_port}"
                    )),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
    };

    if stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
        .await
        .is_err()
    {
        let _ = stream.close().await;
        return;
    }

    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
}

/// 主控端为单条本地 TCP 客户端打开 Plane 3 `PortForward` 流；若原传输句柄已断线且配置了 `refresher`，自动热重连后重试一次。
pub(crate) async fn run_viewer_tcp_tunnel(
    tcp: TcpStream,
    spec: ViewerTcpTunnelSpec,
) -> Result<(), AppError> {
    let ViewerTcpTunnelSpec {
        transport_slot,
        refresher,
        stream_id,
        rule_id,
        target_host,
        target_port,
        cancel,
    } = spec;

    let initial_transport = Arc::clone(&transport_slot.read().unwrap_or_else(|p| p.into_inner()));
    let stream = match initial_transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await
    {
        Ok(s) => s,
        Err(first_err) => {
            let Some(refresh) = refresher else {
                return Err(first_err);
            };
            let fresh = refresh().await.map_err(|_| first_err)?;
            *transport_slot.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&fresh);
            fresh.open_bulk_stream(BulkChannelKind::PortForward).await?
        }
    };

    stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id,
            rule_id,
            protocol: PortProtocol::Tcp,
            target_host,
            target_port,
        }))
        .await?;

    let ack_frame = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stream.close().await;
            return Err(AppError::Cancelled("Listening stopped during the port forwarding handshake".to_owned()));
        }
        res = tokio::time::timeout(PORT_FORWARD_CONNECT_TIMEOUT, stream.recv_frame()) => {
            match res {
                Ok(frame_res) => frame_res?,
                Err(_) => {
                    let _ = stream.close().await;
                    return Err(AppError::Transport("Timed out waiting for the peer port forwarding OpenAck handshake".to_owned()));
                }
            }
        }
    };

    match ack_frame {
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id: ack_id,
            accepted: true,
            ..
        })) if ack_id == stream_id => {}
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck { reason, .. })) => {
            let _ = stream.close().await;
            return Err(AppError::Transport(reason.unwrap_or_else(|| {
                "The peer refused the port forwarding tunnel".to_owned()
            })));
        }
        other => {
            let _ = stream.close().await;
            return Err(AppError::Transport(format!(
                "The port forwarding handshake received an unexpected response: {other:?}"
            )));
        }
    }

    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
    Ok(())
}

/// 全双工桥接单条 `TcpStream` 与 Plane 3 `BulkStream`，支持 TCP 半关闭排空与异常即时联动收尾。
async fn bridge_tcp_and_bulk(
    tcp: TcpStream,
    bulk: Box<dyn BulkStream>,
    stream_id: u64,
    cancel: CancellationToken,
) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let bulk: Arc<dyn BulkStream> = Arc::from(bulk);

    let bridge_cancel = cancel.child_token();
    let drain_guard_cancel = bridge_cancel.child_token();
    let bulk_tx = Arc::clone(&bulk);
    let cancel_tx = bridge_cancel.clone();
    let cancel_rx = bridge_cancel.clone();
    let abort_on_tx = bridge_cancel.clone();
    let abort_on_rx = bridge_cancel.clone();
    let drain_tx = drain_guard_cancel.clone();
    let drain_rx = drain_guard_cancel.clone();

    let to_bulk = tokio::spawn(async move {
        let mut buf = vec![0u8; PORT_FORWARD_CHUNK_BYTES];
        let clean_eof = loop {
            let n = tokio::select! {
                _ = cancel_tx.cancelled() => break false,
                res = tcp_read.read(&mut buf) => match res {
                    Ok(0) => break true,
                    Err(_) => break false,
                    Ok(n) => n,
                }
            };
            if bulk_tx
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id,
                    payload: buf[..n].to_vec(),
                }))
                .await
                .is_err()
            {
                break false;
            }
        };
        let _ = bulk_tx
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason: None,
            }))
            .await;
        let _ = bulk_tx.close().await;
        if clean_eof {
            spawn_half_close_watchdog(drain_tx, abort_on_tx);
        } else {
            abort_on_tx.cancel();
        }
    });

    let bulk_rx = Arc::clone(&bulk);
    let from_bulk = tokio::spawn(async move {
        let clean_eof = loop {
            let frame = tokio::select! {
                _ = cancel_rx.cancelled() => break false,
                res = bulk_rx.recv_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break true,
                    Err(_) => break false,
                }
            };
            match frame {
                BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id: id,
                    payload,
                }) if id == stream_id => {
                    if tcp_write.write_all(&payload).await.is_err() {
                        break false;
                    }
                }
                BulkFrame::PortForward(PortForwardFrame::Close { stream_id: id, .. })
                    if id == stream_id =>
                {
                    break true;
                }
                _ => {}
            }
        };
        let _ = tcp_write.shutdown().await;
        if clean_eof {
            spawn_half_close_watchdog(drain_rx, abort_on_rx);
        } else {
            abort_on_rx.cancel();
        }
    });

    let _ = tokio::join!(to_bulk, from_bulk);
    drain_guard_cancel.cancel();
    let _ = bulk.close().await;
}

/// 当单侧正常半关闭后启动有界排空看门狗，既允许对向完整返回 HTTP 响应，又防止僵尸半开套接字无限滞留。
fn spawn_half_close_watchdog(guard: CancellationToken, bridge_cancel: CancellationToken) {
    tokio::spawn(async move {
        tokio::select! {
            _ = guard.cancelled() => {}
            _ = tokio::time::sleep(PORT_FORWARD_HALF_CLOSE_DRAIN) => {
                bridge_cancel.cancel();
            }
        }
    });
}
