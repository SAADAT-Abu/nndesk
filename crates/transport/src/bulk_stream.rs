//! Plane 3 low-priority bulk substream adapter and length-prefixed frame read/write helpers.
//!
//! Reader and writer each hold separate async locks on `SendStream` and `RecvStream`, supporting
//! full-duplex concurrency for file transfer, port mapping and remote terminal;
//! the send side slices large frames gently into 16 KiB pieces with cooperative yielding, and
//! together with the low QUIC stream priority ensures high-priority control and video frames are
//! never starved.
//!
//! @author kongweiguang

use crate::quic_adapter::{QuicRecvStream, QuicSendStream};
use iroh::endpoint::{ReadError, ReadExactError, RecvStream};
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_protocol::{
    BulkFrame, MAX_BULK_FRAME_BYTES, ProtocolError, decode_bulk_frame, encode_bulk_frame,
};
use tokio::sync::Mutex;

const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 3 per-write slice cap (16 KiB): after each slice it yields one scheduling slot,
/// so a single 4 MiB file chunk under full load cannot monopolize a Tokio worker or fill the QUIC
/// pending window and cause Plane 0/1/2 tail latency jitter.
pub const BULK_WRITE_SLICE_BYTES: usize = 16 * 1024;

/// Plane 3 bulk substream implementation on top of a separate low-priority Iroh Bi-Stream.
pub struct IrohBulkStream {
    send: Mutex<QuicSendStream>,
    recv: Mutex<QuicRecvStream>,
    write_slice_bytes: usize,
}

impl IrohBulkStream {
    /// Builds a bulk substream handle from a duplex stream that has completed the routing
    /// first-byte exchange and been set to low priority.
    pub(crate) fn new(send: QuicSendStream, recv: QuicRecvStream) -> Self {
        Self {
            send: Mutex::new(send),
            recv: Mutex::new(recv),
            write_slice_bytes: BULK_WRITE_SLICE_BYTES,
        }
    }

    /// Returns the effective per-write slice size of this bulk substream, for diagnostics and load
    /// tests to confirm QoS slicing is in effect.
    pub fn write_slice_bytes(&self) -> usize {
        self.write_slice_bytes
    }
}

#[async_trait::async_trait]
impl BulkStream for IrohBulkStream {
    /// Encodes a `BulkFrame` as a 4-byte big-endian length-prefixed frame and writes it to the
    /// low-priority stream in gentle `write_slice_bytes` slices.
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let encoded = encode_bulk_frame(frame)?;
        let slice_len = self.write_slice_bytes.max(1024);
        let mut send = self.send.lock().await;
        if encoded.len() <= slice_len {
            return send.write_all(&encoded).await.map_err(|err| {
                AppError::Transport(format!("Failed to send the bulk stream frame: {err}"))
            });
        }

        let mut offset = 0usize;
        while offset < encoded.len() {
            let end = (offset + slice_len).min(encoded.len());
            send.write_all(&encoded[offset..end]).await.map_err(|err| {
                AppError::Transport(format!("Failed to send the bulk stream frame slice: {err}"))
            })?;
            offset = end;
            if offset < encoded.len() {
                // Yields a scheduling slot gently, so high-priority Plane 0 control and Plane 2
                // video frames keep getting send opportunities while files transfer at full speed.
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    /// Reads the next complete `BulkFrame` from the separate receive stream; returns `Ok(None)`
    /// when the peer closes gracefully.
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut recv = self.recv.lock().await;
        let Some(framed) = read_length_prefixed_frame(recv.inner(), MAX_BULK_FRAME_BYTES).await?
        else {
            return Ok(None);
        };
        let frame = decode_bulk_frame(&framed)?;
        Ok(Some(frame))
    }

    /// Gracefully finishes the send half of the bulk substream (repeated closes count as idempotent
    /// success).
    async fn close(&self) -> Result<(), AppError> {
        let mut send = self.send.lock().await;
        let _ = send.finish();
        Ok(())
    }
}

/// Safely reads a single 4-byte big-endian length-prefixed frame from a QUIC `RecvStream`
/// (returning the full buffer including the prefix).
///
/// `max_payload_bytes` is enforced before allocating the body buffer, so a malicious length field
/// cannot cause OOM;
/// `Ok(None)` is returned only when the stream ends or the connection closes exactly at a frame
/// boundary, and a truncated half packet is a strict error.
pub(crate) async fn read_length_prefixed_frame(
    recv: &mut RecvStream,
    max_payload_bytes: usize,
) -> Result<Option<Vec<u8>>, AppError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    match recv.read_exact(&mut prefix).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(ReadExactError::FinishedEarly(read)) => {
            return Err(AppError::Protocol(ProtocolError::BufferTooShort {
                expected: LENGTH_PREFIX_BYTES,
                actual: read,
            }));
        }
        Err(ReadExactError::ReadError(err)) => {
            if is_graceful_stream_close(&err) {
                return Ok(None);
            }
            return Err(AppError::Transport(format!(
                "Failed to read the stream frame length prefix: {}",
                describe_read_error(&err)
            )));
        }
    }

    let payload_len = u32::from_be_bytes(prefix) as usize;
    if payload_len > max_payload_bytes {
        return Err(AppError::Protocol(ProtocolError::PayloadTooLarge {
            max: max_payload_bytes,
            actual: payload_len,
        }));
    }

    let mut framed = vec![0u8; LENGTH_PREFIX_BYTES + payload_len];
    framed[..LENGTH_PREFIX_BYTES].copy_from_slice(&prefix);
    if payload_len > 0 {
        match recv.read_exact(&mut framed[LENGTH_PREFIX_BYTES..]).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(read)) => {
                return Err(AppError::Protocol(ProtocolError::BufferTooShort {
                    expected: payload_len,
                    actual: read,
                }));
            }
            Err(ReadExactError::ReadError(err)) => {
                return Err(AppError::Transport(format!(
                    "Failed to read the stream frame payload: {}",
                    describe_read_error(&err)
                )));
            }
        }
    }

    Ok(Some(framed))
}

/// Keeps the underlying QUIC `ConnectionError` details, so `ReadError::ConnectionLost` does not
/// fold timeouts/resets into a generic `connection lost`.
fn describe_read_error(err: &ReadError) -> String {
    match err {
        ReadError::ConnectionLost(conn_err) => format!("{err} (cause: {conn_err})"),
        other => other.to_string(),
    }
}

/// Returns whether an underlying QUIC read error is an end signal caused by the peer or this side
/// closing the connection normally.
pub(crate) fn is_graceful_stream_close(err: &ReadError) -> bool {
    matches!(
        err,
        ReadError::ConnectionLost(
            iroh::endpoint::ConnectionError::ApplicationClosed(_)
                | iroh::endpoint::ConnectionError::LocallyClosed
        ) | ReadError::ClosedStream
    )
}
