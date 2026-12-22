//! 无头被控端真实全双工 TCP 端口映射子流执行器（`bulk_handler` 子模块）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::transport::BulkStream;
use nndesk_domain::PortProtocol;
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// 被控端处理单条 Plane 3 `PortForward` 批量流：真实连接目标 TCP 服务并全双工桥接载荷。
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

    let connect_res = tokio::time::timeout(
        PORT_FORWARD_CONNECT_TIMEOUT,
        TcpStream::connect((target_host.as_str(), target_port)),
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
                        "The host failed to connect to the target {target_host}:{target_port}: {err}"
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
                        "The host timed out connecting to the target {target_host}:{target_port}"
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

    debug!(stream_id, %target_host, target_port, "The headless host established a real TCP port forwarding bridge");
    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
}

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
    let cancel_tx = bridge_cancel.clone();
    let cancel_rx = bridge_cancel.clone();
    let stop_rx_on_local_close = bridge_cancel.clone();
    let stop_tx_on_remote_close = bridge_cancel.clone();

    let bulk_tx = Arc::clone(&bulk);
    let to_bulk = tokio::spawn(async move {
        let mut buf = vec![0u8; PORT_FORWARD_CHUNK_BYTES];
        loop {
            let n = tokio::select! {
                _ = cancel_tx.cancelled() => break,
                res = tcp_read.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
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
                break;
            }
        }
        let _ = bulk_tx
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason: None,
            }))
            .await;
        stop_rx_on_local_close.cancel();
    });

    let bulk_rx = Arc::clone(&bulk);
    let from_bulk = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                _ = cancel_rx.cancelled() => break,
                res = bulk_rx.recv_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                }
            };
            match frame {
                BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id: id,
                    payload,
                }) if id == stream_id => {
                    if tcp_write.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                BulkFrame::PortForward(PortForwardFrame::Close { stream_id: id, .. })
                    if id == stream_id =>
                {
                    break;
                }
                _ => {}
            }
        }
        let _ = tcp_write.shutdown().await;
        stop_tx_on_remote_close.cancel();
    });

    let _ = tokio::join!(to_bulk, from_bulk);
    let _ = bulk.close().await;
}
