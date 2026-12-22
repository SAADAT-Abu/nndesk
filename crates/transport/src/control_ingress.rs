//! Two reliable control streams share one delivery cursor, with cutover markers dividing the order.
//! @author kongweiguang

use crate::{
    bulk_stream::read_length_prefixed_frame,
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    control_plane::ControlPlane,
};
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, MAX_CONTROL_FRAME_BYTES, P2pUpgradeMessage as Signal};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

pub(crate) type ControlItem = Result<Option<ControlMessage>, AppError>;

#[derive(Default)]
struct Cursor {
    nonce: Option<u64>,
    delivered: u64,
    skip: u64,
}

pub(crate) struct ControlIngress {
    cursor: Mutex<Cursor>,
    tx: mpsc::Sender<ControlItem>,
}

/// Unknown later protocol variants can be skipped, while corrupted known frames remain errors.
async fn next(recv: &mut noq::RecvStream) -> ControlItem {
    while let Some(frame) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await? {
        match decode_control_frame_tolerant(&frame)? {
            ControlFrameDecode::Known(msg) => return Ok(Some(msg)),
            ControlFrameDecode::UnknownVariant(tag) => tracing::warn!(tag, "跳过未知控制帧"),
        }
    }
    Ok(None)
}

impl ControlIngress {
    /// A bounded delivery channel propagates business backpressure back to both QUIC streams.
    pub(crate) fn new() -> (Arc<Self>, mpsc::Receiver<ControlItem>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Arc::new(Self {
                cursor: Mutex::default(),
                tx,
            }),
            rx,
        )
    }

    /// Complete frame reads on the resident main stream never lose a half frame when the
    /// application cancels a single receive.
    pub(crate) async fn primary(&self, control: Arc<ControlPlane>) {
        let result = async {
            if !control.wait_ready().await? {
                return Ok(None);
            }
            let mut guard = control.recv.lock().await;
            let Some(recv) = guard.as_mut() else {
                return Ok(None);
            };
            while let Some(msg) = next(recv).await? {
                match msg {
                    ControlMessage::P2pUpgradeSignal(Signal::ControlReceipt {
                        session_nonce,
                        delivered,
                    }) => {
                        control
                            .received_receipt
                            .send_replace(Some((session_nonce, delivered)));
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::ResumePrimary {
                        session_nonce,
                        acknowledged,
                    }) => {
                        let mut cursor = self.cursor.lock().await;
                        if cursor.nonce == Some(session_nonce) {
                            cursor.skip = cursor.delivered.saturating_sub(acknowledged);
                            cursor.nonce = None;
                        }
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
                        session_nonce,
                        ..
                    }) => {
                        *self.cursor.lock().await = Cursor {
                            nonce: Some(session_nonce),
                            ..Default::default()
                        };
                    }
                    ControlMessage::P2pUpgradeSignal(_) => (),
                    _ => {
                        let mut cursor = self.cursor.lock().await;
                        if cursor.skip > 0 {
                            cursor.skip -= 1;
                            continue;
                        }
                    }
                }
                if self.tx.send(Ok(Some(msg))).await.is_err() {
                    break;
                }
            }
            Ok(None)
        }
        .await;
        let _ = self.tx.send(result).await;
    }

    /// Direct reads only start after both sides' fences arrive, and the replay cursor and business
    /// enqueue are committed in the same critical section.
    pub(crate) async fn direct(
        &self,
        nonce: u64,
        mut recv: noq::RecvStream,
        receipts: &tokio::sync::watch::Sender<Option<(u64, u64)>>,
    ) -> Result<(), AppError> {
        while let Some(msg) = next(&mut recv).await? {
            if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
                return Err(AppError::Transport(
                    "The direct control stream received signaling reserved for the main path"
                        .into(),
                ));
            }
            let delivered = {
                let mut cursor = self.cursor.lock().await;
                if cursor.nonce != Some(nonce) {
                    break;
                }
                if self.tx.send(Ok(Some(msg))).await.is_err() {
                    break;
                }
                cursor.delivered += 1;
                cursor.delivered
            };
            receipts.send_replace(Some((nonce, delivered)));
        }
        Ok(())
    }
}
