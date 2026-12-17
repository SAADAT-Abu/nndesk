//! 业务和主流信令分别排队，调用方撤销等待也不会取消半帧。@author kongweiguang

use crate::control_plane::ControlPlane;
use nndesk_application::AppError;
use nndesk_protocol::ControlMessage;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

pub(crate) enum WriteOp {
    Message(ControlMessage),
    Cutover {
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
        permit: crate::p2p_upgrade_actor::CutoverPermit,
    },
    Failback(u64),
}

type Completion = oneshot::Sender<Result<(), AppError>>;
type Request = (WriteOp, Option<Completion>);
#[derive(Clone)]
pub(crate) struct ControlWriter {
    business: mpsc::Sender<Request>,
    signals: mpsc::Sender<Request>,
    pub(crate) receipts: watch::Sender<Option<(u64, u64)>>,
}

impl ControlWriter {
    /// 业务 FIFO 保留切换顺序，独立信令泵在直连写满时仍能刷新主流上的累计确认。
    pub(crate) fn start(
        control: Arc<ControlPlane>,
        shutdown: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (business, mut requests) = mpsc::channel::<Request>(64);
        let (signals, mut signal_rx) = mpsc::channel::<Request>(64);
        let (receipts, mut receipt_rx) = watch::channel(None::<(u64, u64)>);
        let task = tokio::spawn(async move {
            let run = async {
                while let Some((op, completion)) = requests.recv().await {
                    let result = match op {
                        WriteOp::Message(message) => control.write(&message).await,
                        WriteOp::Cutover {
                            nonce,
                            epoch,
                            stream,
                            connection,
                            permit,
                        } => {
                            control
                                .cutover(nonce, epoch, stream, connection, &permit)
                                .await
                        }
                        WriteOp::Failback(nonce) => control.failback(nonce).await,
                    };
                    if let Some(completion) = completion {
                        let _ = completion.send(result);
                    } else if let Err(err) = result {
                        tracing::warn!(%err,"异步控制帧写入失败");
                    }
                }
            };
            let primary = async {
                loop {
                    tokio::select! {
                        changed = receipt_rx.changed() => {
                            if changed.is_err() { return; }
                            let latest = *receipt_rx.borrow_and_update();
                            if let Some((session_nonce, delivered)) = latest {
                                let msg = nndesk_protocol::P2pUpgradeMessage::ControlReceipt { session_nonce, delivered };
                                if let Err(err) = control.write(&ControlMessage::P2pUpgradeSignal(msg)).await {
                                    tracing::warn!(%err, "主流累计确认失败");
                                    return;
                                }
                            }
                        }
                        request = signal_rx.recv() => {
                            let Some((WriteOp::Message(msg), completion)) = request else { return; };
                            let result = control.write(&msg).await;
                            if let Some(completion) = completion { let _ = completion.send(result); }
                            else if let Err(err) = result { tracing::warn!(%err, "主流信令失败"); }
                        }
                    }
                }
            };
            tokio::select! {_=run=>(),_=primary=>(),_=shutdown.cancelled()=>()}
        });
        (
            Self {
                business,
                signals,
                receipts,
            },
            task,
        )
    }

    /// 主路径信令必须绕过可能被直连流控暂停的业务队列。
    fn lane(&self, op: &WriteOp) -> &mpsc::Sender<Request> {
        if matches!(op, WriteOp::Message(ControlMessage::P2pUpgradeSignal(_))) {
            &self.signals
        } else {
            &self.business
        }
    }

    /// 同步入队保留容量上限，调用方可立即响应过载。
    pub(crate) fn enqueue(&self, message: ControlMessage) -> bool {
        let op = WriteOp::Message(message);
        self.lane(&op).try_send((op, None)).is_ok()
    }

    /// 应答只表示完整帧写入或路由恢复完成，丢弃应答接收端不会破坏顺序。
    pub(crate) async fn submit(&self, op: WriteOp) -> Result<(), AppError> {
        let (send, recv) = oneshot::channel();
        self.lane(&op)
            .send((op, Some(send)))
            .await
            .map_err(|_| AppError::Transport("控制写队列已关闭".into()))?;
        recv.await
            .map_err(|_| AppError::Transport("控制写任务已关闭".into()))?
    }

    /// 信令与业务分别保序，调用方都可等到完整帧写入结束。
    pub(crate) async fn write(&self, message: ControlMessage) -> Result<(), AppError> {
        self.submit(WriteOp::Message(message)).await
    }
}
