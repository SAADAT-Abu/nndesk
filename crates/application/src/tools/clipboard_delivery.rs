//! Reliable delivery helper for clipboard control frames: transient congestion/timeouts only get
//! bounded backoff retries, never stalling the polling task permanently.
//!
//! Design: clipboard sync is a long-running polling task, and a single `send_control` failure
//! (congestion, P2P path switch, transient backend busy)
//! does not mean the session is gone. The early implementation `break`ed out of the loop directly,
//! so the UI still showed "clipboard sync on" while it
//! never synced again. Here "recoverable failure" and "session cancelled" are separated: only
//! cancellation may stop polling.
//!
//! @author kongweiguang

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{ControlMessage, error::AppError, ports::transport::PeerTransport};

/// Write cap per attempt, so congestion cannot hang the polling task indefinitely.
const CLIPBOARD_DELIVERY_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum attempts per round; further failures are left to the caller's next polling tick, keeping
/// the long-running task observable and not blocking other work.
const CLIPBOARD_DELIVERY_ATTEMPTS: u32 = 2;

/// Outcome of delivering one clipboard control frame in a round.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardDelivery {
    /// Successfully written to the control stream.
    Sent,
    /// Every attempt this round failed but the session is still alive; the caller must keep the
    /// polling task and continue on the next tick.
    Failed,
    /// The session was cancelled; the caller must stop polling.
    Cancelled,
}

/// Delivers one clipboard control message with bounded retries.
///
/// The return value deliberately distinguishes `Failed` from `Cancelled`: the former is a
/// recoverable transport/timeout problem, and the caller just logs a structured
/// warning and keeps polling; the latter means the session has ended and it must exit.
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
                    "Delivering the clipboard control frame timed out ({}ms)",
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

/// Net byte count of the current clipboard payload, reused for over-limit warnings and budget
/// checks (without triggering PNG decoding).
pub fn clipboard_payload_len(payload: &crate::ports::system::ClipboardPayload) -> usize {
    match payload {
        crate::ports::system::ClipboardPayload::Text(text) => text.len(),
        crate::ports::system::ClipboardPayload::ImagePng(png) => png.len(),
    }
}
