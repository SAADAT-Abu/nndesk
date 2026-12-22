//! Business and main stream signalling are queued separately, so a caller abandoning its wait never
//! cancels a half frame. @author kongweiguang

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
    /// The business FIFO keeps cutover order, and the separate signalling pump can still flush
    /// cumulative acks on the main stream while the direct path is full.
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

    /// Main path signalling must bypass the business queue, which may be paused by direct path flow
    /// control.
    fn lane(&self, op: &WriteOp) -> &mpsc::Sender<Request> {
        if matches!(op, WriteOp::Message(ControlMessage::P2pUpgradeSignal(_))) {
            &self.signals
        } else {
            &self.business
        }
    }

    /// Synchronous enqueue keeps a capacity cap, so callers can react to overload immediately.
    pub(crate) fn enqueue(&self, message: ControlMessage) -> bool {
        let op = WriteOp::Message(message);
        self.lane(&op).try_send((op, None)).is_ok()
    }

    /// A reply only means the complete frame was written or the route was restored; dropping the
    /// reply receiver does not break ordering.
    pub(crate) async fn submit(&self, op: WriteOp) -> Result<(), AppError> {
        let (send, recv) = oneshot::channel();
        self.lane(&op)
            .send((op, Some(send)))
            .await
            .map_err(|_| AppError::Transport("The control write queue is closed".into()))?;
        recv.await
            .map_err(|_| AppError::Transport("The control write task is closed".into()))?
    }

    /// Signalling and business traffic each keep their order, and callers can both wait until the
    /// complete frame is written.
    pub(crate) async fn write(&self, message: ControlMessage) -> Result<(), AppError> {
        self.submit(WriteOp::Message(message)).await
    }
}
