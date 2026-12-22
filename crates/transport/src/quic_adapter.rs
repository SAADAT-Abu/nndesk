//! Static dispatch interface shared by the four planes. Keeps the underlying error types, so stream
//! resets, normal closes and connection failures can still be told apart.
//! @author kongweiguang

use bytes::Bytes;
use iroh::endpoint as iroh_quic;
use nndesk_application::ports::transport::ConnectionPurpose;
use nndesk_protocol::{APP_PROTOCOL_ALPN, PROTOCOL_ALPN};
use noq::{
    ClosedStream, ConnectionError, ReadExactError, ReadToEndError, SendDatagramError, VarInt,
    WriteError,
};

/// The purpose is only recovered from the main connection's ALPN; sidecar media connections must
/// not change the authentication boundary.
pub(crate) fn negotiated_purpose(conn: &iroh_quic::Connection) -> Option<ConnectionPurpose> {
    match conn.alpn() {
        PROTOCOL_ALPN => Some(ConnectionPurpose::Desktop),
        APP_PROTOCOL_ALPN => Some(ConnectionPurpose::StandaloneApp),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub enum QuicConn {
    Iroh(iroh_quic::Connection),
    Noq(noq::Connection),
}
#[derive(Debug)]
pub enum QuicSendStream {
    Iroh(iroh_quic::SendStream),
    Noq(noq::SendStream),
}
#[derive(Debug)]
pub enum QuicRecvStream {
    Iroh(iroh_quic::RecvStream),
    Noq(noq::RecvStream),
}

impl QuicConn {
    /// Uni-streams keep their owning connection marker, so video fragments can be reset
    /// independently.
    pub async fn open_uni(&self) -> Result<QuicSendStream, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.open_uni().await.map(QuicSendStream::Iroh),
            Self::Noq(conn) => conn.open_uni().await.map(QuicSendStream::Noq),
        }
    }
    /// Both halves of a duplex stream always come from the same QUIC connection.
    pub async fn open_bi(&self) -> Result<(QuicSendStream, QuicRecvStream), ConnectionError> {
        match self {
            Self::Iroh(conn) => conn
                .open_bi()
                .await
                .map(|(send, recv)| (QuicSendStream::Iroh(send), QuicRecvStream::Iroh(recv))),
            Self::Noq(conn) => conn
                .open_bi()
                .await
                .map(|(send, recv)| (QuicSendStream::Noq(send), QuicRecvStream::Noq(recv))),
        }
    }
    /// Waits on the underlying receive queue directly, avoiding an extra forwarding task.
    pub async fn accept_uni(&self) -> Result<QuicRecvStream, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.accept_uni().await.map(QuicRecvStream::Iroh),
            Self::Noq(conn) => conn.accept_uni().await.map(QuicRecvStream::Noq),
        }
    }
    /// Hands over read and write ownership together, letting the control plane arrange concurrency
    /// itself.
    pub async fn accept_bi(&self) -> Result<(QuicSendStream, QuicRecvStream), ConnectionError> {
        match self {
            Self::Iroh(conn) => conn
                .accept_bi()
                .await
                .map(|(send, recv)| (QuicSendStream::Iroh(send), QuicRecvStream::Iroh(recv))),
            Self::Noq(conn) => conn
                .accept_bi()
                .await
                .map(|(send, recv)| (QuicSendStream::Noq(send), QuicRecvStream::Noq(recv))),
        }
    }
    /// Moves Bytes ownership, avoiding copying real-time datagrams.
    pub fn send_datagram(&self, data: Bytes) -> Result<(), SendDatagramError> {
        match self {
            Self::Iroh(conn) => conn.send_datagram(data),
            Self::Noq(conn) => conn.send_datagram(data),
        }
    }
    /// Keeps packet boundaries and QUIC's native loss semantics.
    pub async fn read_datagram(&self) -> Result<Bytes, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.read_datagram().await,
            Self::Noq(conn) => conn.read_datagram().await,
        }
    }
    /// Reads the budget from the current path, so fragmentation is recomputed after a switch.
    pub fn max_datagram_size(&self) -> Option<usize> {
        match self {
            Self::Iroh(conn) => conn.max_datagram_size(),
            Self::Noq(conn) => conn.max_datagram_size(),
        }
    }
    /// Keeps the application close code and transport error for the cutover policy to classify.
    pub fn close_reason(&self) -> Option<ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.close_reason(),
            Self::Noq(conn) => conn.close_reason(),
        }
    }
    /// Only closes this logical connection; the endpoint lifetime is controlled by the composer.
    pub fn close(&self, code: VarInt, reason: &[u8]) {
        match self {
            Self::Iroh(conn) => conn.close(code, reason),
            Self::Noq(conn) => conn.close(code, reason),
        }
    }
}

impl QuicSendStream {
    /// Both endpoint kinds use the same stream types, so they can be handed to the existing GoP
    /// scheduler without adapting twice.
    pub(crate) fn into_inner(self) -> noq::SendStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// The current Iroh version re-exports the same noq streams, so mutable borrows reuse
    /// operations with zero allocation.
    fn inner(&mut self) -> &mut noq::SendStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// Writes a whole frame, keeping underlying flow control and reset errors.
    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
        self.inner().write_all(bytes).await
    }
    /// Sends FIN, letting the peer read all queued bytes.
    pub fn finish(&mut self) -> Result<(), ClosedStream> {
        self.inner().finish()
    }
    /// Passes through the reset code so the receiver can tell why data was dropped.
    pub fn reset(&mut self, code: VarInt) -> Result<(), ClosedStream> {
        self.inner().reset(code)
    }
    /// Reuses in-connection priority scheduling to isolate bulk streams from the control stream.
    pub fn set_priority(&mut self, priority: i32) -> Result<(), ClosedStream> {
        self.inner().set_priority(priority)
    }
    /// Returns the sequence number with the direction and initiator bits removed.
    pub fn stream_index(&self) -> u64 {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream.id().index(),
        }
    }
}

impl QuicRecvStream {
    /// Keeps the native stream's chunked reads and reset semantics.
    pub(crate) fn into_inner(self) -> noq::RecvStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// Both sources share the underlying read constraints, avoiding type erasure.
    pub(crate) fn inner(&mut self) -> &mut noq::RecvStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// Forces callers to declare a limit, so untrusted streams cannot grow the buffer.
    pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, ReadToEndError> {
        self.inner().read_to_end(limit).await
    }
    /// A fixed-length frame that ends early keeps an explicit error.
    pub async fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), ReadExactError> {
        self.inner().read_exact(bytes).await
    }
    /// The receive side uses the same stream sequence number semantics as the send side.
    pub fn stream_index(&self) -> u64 {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream.id().index(),
        }
    }
}
