//! Cutover fence, cumulative acknowledgement and bounded replay on the main control stream. @author
//! kongweiguang

use crate::control_plane::ControlPlane;
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, P2pUpgradeMessage as Signal, encode_control_frame};
use std::{collections::VecDeque, time::Duration};

/// Per-write budget for control: when the main stream's backpressure or the business lock is held
/// for long it must return within bounds,
/// otherwise one stuck cutover would stall the "10s->30s->90s->300s" maintenance sequence entirely
/// (audit P1-07).
const CONTROL_STREAM_WRITE_BUDGET: Duration = Duration::from_secs(5);

pub(crate) struct DirectWriter {
    nonce: u64,
    stream: noq::SendStream,
    connection: noq::Connection,
    acknowledged: u64,
    pending: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// Keeps the error reason so the session layer can decide whether to close the main connection.
fn failed(err: impl std::fmt::Display) -> AppError {
    AppError::Transport(err.to_string())
}

/// Writes a complete frame to the main stream, erroring immediately when over budget and never
/// waiting indefinitely for flow control.
async fn write_bounded(stream: &mut noq::SendStream, frame: &[u8]) -> Result<(), AppError> {
    tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, stream.write_all(frame))
        .await
        .map_err(|_| {
            AppError::Timeout("Writing the main control stream exceeded the budget".to_owned())
        })?
        .map_err(failed)
}

/// Acquires the async lock with a uniform budget; a timeout means the writer is unavailable rather
/// than continuing to queue.
async fn lock_bounded<'a, T>(
    lock: &'a tokio::sync::Mutex<T>,
) -> Result<tokio::sync::MutexGuard<'a, T>, AppError> {
    tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, lock.lock())
        .await
        .map_err(|_| {
            AppError::Timeout(
                "Waiting for the control write queue lock exceeded the budget".to_owned(),
            )
        })
}

impl ControlPlane {
    /// The business order lock links the fence and route publication into one operation; the
    /// upgrade generation permit is checked before every write and publication,
    /// so a round cancelled or switched to forced relay while queued never publishes a stale direct
    /// writer.
    pub(crate) async fn cutover(
        &self,
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
        permit: &crate::p2p_upgrade_actor::CutoverPermit,
    ) -> Result<(), AppError> {
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        let marker = ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
            session_nonce: nonce,
            switch_epoch: epoch,
        });
        {
            let mut guard = lock_bounded(&self.send).await?;
            permit
                .if_current(|| ())
                .ok_or_else(|| AppError::Cancelled("The upgrade permit was revoked".into()))?;
            let primary = guard
                .as_mut()
                .ok_or_else(|| failed("The main stream is unavailable"))?;
            write_bounded(primary, &encode_control_frame(&marker)?).await?;
        }
        permit
            .if_current(|| {
                *direct = Some(DirectWriter {
                    nonce,
                    stream,
                    connection,
                    acknowledged: 0,
                    pending: VecDeque::new(),
                    bytes: 0,
                });
            })
            .ok_or_else(|| AppError::Cancelled("The upgrade permit was revoked".into()))?;
        Ok(())
    }

    /// Reclaims the acknowledged prefix before the next write or fallback, so main stream reads
    /// need not contend for the business lock.
    fn apply_receipt(&self, writer: &mut DirectWriter) {
        if let Some((nonce, delivered)) = *self.received_receipt.borrow()
            && writer.nonce == nonce
            && delivered <= writer.acknowledged + writer.pending.len() as u64
        {
            while writer.acknowledged < delivered {
                writer.bytes -= writer.pending.pop_front().expect("确认范围已校验").len();
                writer.acknowledged += 1;
            }
        }
    }

    /// Declares the replay start first, then restores every unacknowledged message in the original
    /// write order.
    async fn replay(&self, mut writer: DirectWriter) -> Result<(), AppError> {
        self.apply_receipt(&mut writer);
        let mut guard = lock_bounded(&self.send).await?;
        let primary = guard
            .as_mut()
            .ok_or_else(|| failed("The main stream is unavailable"))?;
        let resume = Signal::ResumePrimary {
            session_nonce: writer.nonce,
            acknowledged: writer.acknowledged,
        };
        write_bounded(
            primary,
            &encode_control_frame(&ControlMessage::P2pUpgradeSignal(resume))?,
        )
        .await?;
        for frame in writer.pending {
            write_bounded(primary, &frame).await?;
        }
        Ok(())
    }

    /// A close event from the old round cannot revoke the writer the next round has already
    /// published.
    pub(crate) async fn failback(&self, nonce: u64) -> Result<(), AppError> {
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        if direct.as_ref().is_some_and(|writer| writer.nonce == nonce) {
            self.replay(direct.take().expect("已匹配轮次")).await?;
        }
        Ok(())
    }

    /// Complete frames on the main stream cannot interleave, and the separate write lock lets
    /// signalling continue while the direct path is flow controlled.
    async fn write_primary(&self, frame: &[u8]) -> Result<(), AppError> {
        let mut guard = lock_bounded(&self.send).await?;
        write_bounded(
            guard
                .as_mut()
                .ok_or_else(|| failed("The main stream is unavailable"))?,
            frame,
        )
        .await
    }

    /// The complete frame is saved before writing to the revocable link, so a half-written frame
    /// can still be replayed from the frame header on the main stream.
    pub(crate) async fn write(&self, msg: &ControlMessage) -> Result<(), AppError> {
        if !self.wait_ready().await? {
            return Err(failed("The main control stream is closed"));
        }
        let encoded = encode_control_frame(msg)?;
        if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
            return self.write_primary(&encoded).await;
        }
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        if let Some(writer) = direct.as_mut() {
            self.apply_receipt(writer);
            if writer.pending.len() < 256 && writer.bytes + encoded.len() <= 8 * 1024 * 1024 {
                writer.bytes += encoded.len();
                writer.pending.push_back(encoded);
                if write_bounded(
                    &mut writer.stream,
                    writer.pending.back().expect("完整帧已缓存"),
                )
                .await
                .is_ok()
                {
                    return Ok(());
                }
                writer.connection.close(0u32.into(), b"control write");
                return self.replay(direct.take().expect("存在直连写端")).await;
            }
            writer.connection.close(0u32.into(), b"control backlog");
            self.replay(direct.take().expect("存在直连写端")).await?;
        }
        self.write_primary(&encoded).await
    }
}
