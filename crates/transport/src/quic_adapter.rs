//! 四平面共用的静态分派接口。保留底层错误类型，使流复位、正常关闭与连接故障仍可区分。
//! @author kongweiguang

use bytes::Bytes;
use iroh::endpoint as iroh_quic;
use nndesk_application::ports::transport::ConnectionPurpose;
use nndesk_protocol::{APP_PROTOCOL_ALPN, PROTOCOL_ALPN};
use noq::{
    ClosedStream, ConnectionError, ReadExactError, ReadToEndError, SendDatagramError, VarInt,
    WriteError,
};

/// 只从主连接的 ALPN 恢复用途，旁路媒体连接不得改变认证边界。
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
    /// 单向流保留所属连接标记，供视频分片独立复位。
    pub async fn open_uni(&self) -> Result<QuicSendStream, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.open_uni().await.map(QuicSendStream::Iroh),
            Self::Noq(conn) => conn.open_uni().await.map(QuicSendStream::Noq),
        }
    }
    /// 双工流的两半始终来自同一条 QUIC 连接。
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
    /// 直接等待底层接收队列，避免额外的转发任务。
    pub async fn accept_uni(&self) -> Result<QuicRecvStream, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.accept_uni().await.map(QuicRecvStream::Iroh),
            Self::Noq(conn) => conn.accept_uni().await.map(QuicRecvStream::Noq),
        }
    }
    /// 同时交付读写所有权，让控制平面自行安排并发。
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
    /// 转移 Bytes 所有权，避免复制实时数据报。
    pub fn send_datagram(&self, data: Bytes) -> Result<(), SendDatagramError> {
        match self {
            Self::Iroh(conn) => conn.send_datagram(data),
            Self::Noq(conn) => conn.send_datagram(data),
        }
    }
    /// 保持报文边界与 QUIC 原生丢包语义。
    pub async fn read_datagram(&self) -> Result<Bytes, ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.read_datagram().await,
            Self::Noq(conn) => conn.read_datagram().await,
        }
    }
    /// 从当前路径读取预算，以便切换后重新计算分片。
    pub fn max_datagram_size(&self) -> Option<usize> {
        match self {
            Self::Iroh(conn) => conn.max_datagram_size(),
            Self::Noq(conn) => conn.max_datagram_size(),
        }
    }
    /// 保留应用关闭码及传输错误，供切换策略分类。
    pub fn close_reason(&self) -> Option<ConnectionError> {
        match self {
            Self::Iroh(conn) => conn.close_reason(),
            Self::Noq(conn) => conn.close_reason(),
        }
    }
    /// 只关闭此逻辑连接，端点生命周期由组合方控制。
    pub fn close(&self, code: VarInt, reason: &[u8]) {
        match self {
            Self::Iroh(conn) => conn.close(code, reason),
            Self::Noq(conn) => conn.close(code, reason),
        }
    }
}

impl QuicSendStream {
    /// 两种端点使用同一版本的流类型，交给已有 GoP 调度器后无需重复适配。
    pub(crate) fn into_inner(self) -> noq::SendStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// 当前版本的 Iroh 重导出同一 noq 流，使用可变借用即可零分配复用操作。
    fn inner(&mut self) -> &mut noq::SendStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// 完整写入一帧，保留底层流控与复位错误。
    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
        self.inner().write_all(bytes).await
    }
    /// 发出 FIN，允许对端读尽已排队字节。
    pub fn finish(&mut self) -> Result<(), ClosedStream> {
        self.inner().finish()
    }
    /// 透传复位码使接收方可以判定丢弃原因。
    pub fn reset(&mut self, code: VarInt) -> Result<(), ClosedStream> {
        self.inner().reset(code)
    }
    /// 复用连接内的优先级调度，隔离批量流与控制流。
    pub fn set_priority(&mut self, priority: i32) -> Result<(), ClosedStream> {
        self.inner().set_priority(priority)
    }
    /// 返回去除方向与发起端位的序号。
    pub fn stream_index(&self) -> u64 {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream.id().index(),
        }
    }
}

impl QuicRecvStream {
    /// 保留原生流的分段读取和复位语义。
    pub(crate) fn into_inner(self) -> noq::RecvStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// 两种来源共享底层读取约束，避免类型擦除。
    pub(crate) fn inner(&mut self) -> &mut noq::RecvStream {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream,
        }
    }
    /// 强制调用方声明上限，防止不可信流撑大缓冲。
    pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, ReadToEndError> {
        self.inner().read_to_end(limit).await
    }
    /// 定长帧遇到提前结束时保留明确错误。
    pub async fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), ReadExactError> {
        self.inner().read_exact(bytes).await
    }
    /// 接收侧与发送侧使用相同的流序号语义。
    pub fn stream_index(&self) -> u64 {
        match self {
            Self::Iroh(stream) | Self::Noq(stream) => stream.id().index(),
        }
    }
}
