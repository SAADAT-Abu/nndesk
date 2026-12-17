//! 剪贴板控制帧可靠投递助手：瞬时拥塞/超时只做有界退避重试，绝不让轮询任务永久停摆。
//!
//! 设计原因：剪贴板同步是长驻轮询任务，单次 `send_control` 失败（拥塞、P2P 换路、后端瞬时繁忙）
//! 不代表会话已断开。早期实现直接 `break` 退出循环，导致 UI 仍显示"剪贴板同步已开启"却永久
//! 不再同步。这里把"可恢复失败"与"会话取消"分开：只有取消才允许停止轮询。
//!
//! @author kongweiguang

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{ControlMessage, error::AppError, ports::transport::PeerTransport};

/// 单次尝试的写入上限，避免拥塞把轮询任务无限期挂起。
const CLIPBOARD_DELIVERY_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
/// 单轮最多尝试次数；更多失败交由调用方的下一拍轮询继续，保持长驻任务可观测且不阻塞其它工作。
const CLIPBOARD_DELIVERY_ATTEMPTS: u32 = 2;

/// 单轮剪贴板控制帧投递结局。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardDelivery {
    /// 已成功写入控制流。
    Sent,
    /// 本轮全部尝试失败，但会话仍存活；调用方必须保留轮询任务并在下一拍继续。
    Failed,
    /// 会话已取消，调用方必须停止轮询。
    Cancelled,
}

/// 有界重试投递一帧剪贴板控制消息。
///
/// 返回值语义刻意区分 `Failed` 与 `Cancelled`：前者是可恢复的传输/超时问题，调用方记录结构化
/// 告警后继续轮询即可；后者说明会话已结束，必须退出。
pub async fn deliver_clipboard_control(
    transport: &dyn PeerTransport,
    cancel: &CancellationToken,
    message: &ControlMessage,
) -> (ClipboardDelivery, Option<AppError>) {
    let mut last_error = None;
    for attempt in 1..=CLIPBOARD_DELIVERY_ATTEMPTS {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return (ClipboardDelivery::Cancelled, None),
            result = tokio::time::timeout(
                CLIPBOARD_DELIVERY_ATTEMPT_TIMEOUT,
                transport.send_control(message),
            ) => result,
        };
        match result {
            Ok(Ok(())) => return (ClipboardDelivery::Sent, None),
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => {
                last_error = Some(AppError::Timeout(format!(
                    "剪贴板控制帧投递超时（{}ms）",
                    CLIPBOARD_DELIVERY_ATTEMPT_TIMEOUT.as_millis()
                )));
            }
        }
        if attempt < CLIPBOARD_DELIVERY_ATTEMPTS {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return (ClipboardDelivery::Cancelled, None),
                _ = tokio::time::sleep(Duration::from_millis(80)) => {}
            }
        }
    }
    (ClipboardDelivery::Failed, last_error)
}

/// 当前剪贴板载荷的净字节数，供超限告警与预算判断复用（不触发 PNG 解码）。
pub fn clipboard_payload_len(payload: &crate::ports::system::ClipboardPayload) -> usize {
    match payload {
        crate::ports::system::ClipboardPayload::Text(text) => text.len(),
        crate::ports::system::ClipboardPayload::ImagePng(png) => png.len(),
    }
}
