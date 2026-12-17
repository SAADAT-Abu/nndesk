//! 仅环回使用的 UDP 转发器，保持 socket 打开以模拟没有 ICMP 或 CONNECTION_CLOSE 的双向黑洞。@author kongweiguang

use nndesk_protocol::P2pUpgradeMessage;
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::net::UdpSocket;

pub struct PunchProxy {
    addr: SocketAddr,
    endpoints: Arc<Mutex<[Option<SocketAddr>; 2]>>,
    blocked: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl PunchProxy {
    /// 两个端点共用同一可达公网映射模型，TLS 与打洞包完全透传。
    pub async fn start() -> Arc<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let endpoints = Arc::new(Mutex::new([None; 2]));
        let routes = endpoints.clone();
        let blocked = Arc::new(AtomicBool::new(false));
        let loss = blocked.clone();
        let task = tokio::spawn(async move {
            let mut packet = [0; 65536];
            while let Ok((size, source)) = socket.recv_from(&mut packet).await {
                let [viewer, host] = *routes.lock().unwrap();
                let target = if Some(source) == viewer {
                    host
                } else if Some(source) == host {
                    viewer
                } else {
                    None
                };
                if let Some(target) = target
                    && !loss.load(Ordering::Acquire)
                {
                    socket.send_to(&packet[..size], target).await.unwrap();
                }
            }
        });
        Arc::new(Self {
            addr,
            endpoints,
            blocked,
            task,
        })
    }

    /// 仅替换信令中的网络候选，保留原轮次及双方真实证书指纹。
    pub fn redirect(&self, signal: &mut P2pUpgradeMessage) {
        let (slot, addrs) = match signal {
            P2pUpgradeMessage::Offer {
                direct_candidates, ..
            }
            | P2pUpgradeMessage::TraversalV2Offer {
                direct_candidates, ..
            } => (0, direct_candidates),
            P2pUpgradeMessage::Answer {
                direct_candidates, ..
            }
            | P2pUpgradeMessage::TraversalV2Answer {
                direct_candidates, ..
            } => (1, direct_candidates),
            _ => return,
        };
        self.endpoints.lock().unwrap()[slot] = addrs
            .iter()
            .filter_map(|addr| addr.parse::<SocketAddr>().ok())
            .find(|addr| addr.ip().is_loopback());
        *addrs = vec![self.addr.to_string()];
    }

    /// 丢弃后续全部包，不向任一端发送关闭通知。
    pub fn blackhole(&self) {
        self.blocked.store(true, Ordering::Release);
    }

    /// 恢复转发以验证短暂接收间隙后的链路。
    pub fn resume(&self) {
        self.blocked.store(false, Ordering::Release);
    }

    /// 记录实际打洞源端口，供关闭后立即重绑验证。
    pub fn viewer_addr(&self) -> SocketAddr {
        self.endpoints.lock().unwrap()[0].unwrap()
    }
}

impl Drop for PunchProxy {
    /// 测试完成即回收只属于该轮的 UDP 绑定。
    fn drop(&mut self) {
        self.task.abort();
    }
}
