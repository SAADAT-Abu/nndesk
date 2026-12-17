//! 主控制流上的切换栅栏、累计确认与有界重放。@author kongweiguang

use crate::control_plane::ControlPlane;
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, P2pUpgradeMessage as Signal, encode_control_frame};
use std::{collections::VecDeque, time::Duration};

/// 控制写单次预算：主流背压或业务锁长期被占用时必须有界返回，
/// 否则一次卡死的切换会让「10s→30s→90s→300s」维护序列彻底停摆（审计 P1-07）。
const CONTROL_STREAM_WRITE_BUDGET: Duration = Duration::from_secs(5);

pub(crate) struct DirectWriter {
    nonce: u64,
    stream: noq::SendStream,
    connection: noq::Connection,
    acknowledged: u64,
    pending: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// 保留错误原因供会话层决定是否关闭主连接。
fn failed(err: impl std::fmt::Display) -> AppError {
    AppError::Transport(err.to_string())
}

/// 向主流写入完整帧，超出预算立即报错，绝不无限等待流控释放。
async fn write_bounded(stream: &mut noq::SendStream, frame: &[u8]) -> Result<(), AppError> {
    tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, stream.write_all(frame))
        .await
        .map_err(|_| AppError::Timeout("主控制流写入超出预算".to_owned()))?
        .map_err(failed)
}

/// 以统一预算获取异步锁；超时视为写端不可用而非继续排队。
async fn lock_bounded<'a, T>(
    lock: &'a tokio::sync::Mutex<T>,
) -> Result<tokio::sync::MutexGuard<'a, T>, AppError> {
    tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, lock.lock())
        .await
        .map_err(|_| AppError::Timeout("控制写队列锁等待超出预算".to_owned()))
}

impl ControlPlane {
    /// 业务顺序锁将栅栏与路由发布连为一次操作；每次写入与发布前均核验升级代次许可，
    /// 保证排队期间已取消或切为强制中继的轮次绝不发布过时直连写端。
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
                .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
            let primary = guard.as_mut().ok_or_else(|| failed("主流不可用"))?;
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
            .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
        Ok(())
    }

    /// 在下一次写入或回退前回收已确认前缀，主流读取因此无需争用业务锁。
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

    /// 先声明重放起点，再按原写入顺序恢复所有未确认消息。
    async fn replay(&self, mut writer: DirectWriter) -> Result<(), AppError> {
        self.apply_receipt(&mut writer);
        let mut guard = lock_bounded(&self.send).await?;
        let primary = guard.as_mut().ok_or_else(|| failed("主流不可用"))?;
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

    /// 旧轮的关闭事件不能撤销下一轮已发布的写端。
    pub(crate) async fn failback(&self, nonce: u64) -> Result<(), AppError> {
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        if direct.as_ref().is_some_and(|writer| writer.nonce == nonce) {
            self.replay(direct.take().expect("已匹配轮次")).await?;
        }
        Ok(())
    }

    /// 主流上的完整帧不能交错，独立写锁允许直连流控期间继续发送信令。
    async fn write_primary(&self, frame: &[u8]) -> Result<(), AppError> {
        let mut guard = lock_bounded(&self.send).await?;
        write_bounded(guard.as_mut().ok_or_else(|| failed("主流不可用"))?, frame).await
    }

    /// 保存完整帧后才写入可撤销的链路，写半帧时仍可在主流从帧头重放。
    pub(crate) async fn write(&self, msg: &ControlMessage) -> Result<(), AppError> {
        if !self.wait_ready().await? {
            return Err(failed("主控制流已关闭"));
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
