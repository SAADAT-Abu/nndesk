//! Plane 2 video GoP order-preserving Uni-Stream receive engine: supervises inbound substream read
//! tasks, feeding complete frames by monotonic `stream_id` into
//! the per-display slotted `IncomingVideoQueue`, rescuing the `display_id` attribution from bytes
//! already received when a first frame is Reset halfway,
//! and automatically filtering reset signals from stale `draining_gop` streams already taken over
//! by a newer GoP keyframe.
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex as StdMutex};

use crate::quic_adapter::QuicConn;
use iroh::endpoint::{ReadError, RecvStream, VarInt};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec};
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

pub use crate::video_idr_demand::is_read_exact_stream_reset;
pub use crate::video_incoming_queue::{
    IncomingVideoQueue, MAX_BUFFERED_FRAMES_PER_DISPLAY, MAX_TRACKED_DISPLAYS, VideoRecvEvent,
};
use crate::{
    video_idr_demand::wait_optional_delay,
    video_queue::VideoFrameBacklog,
    video_sender::{IdrNeededCallback, VIDEO_RESET_ERROR_CODE},
};

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;

/// Explicit classification of how a single inbound video GoP Uni-Stream read ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoGopStreamOutcome {
    /// The peer ended the stream normally at a complete frame boundary (EOF).
    Completed,
    /// The peer sent `RESET_STREAM` or cut off halfway through reading the frame header/payload;
    /// the viewer should send `RequestIdr` as needed.
    StreamReset {
        display_id: Option<u16>,
        partial_frame_seq: Option<u64>,
    },
    /// An illegal frame header was received, and the substream is blocked and dropped locally.
    InvalidHeader,
}

/// Rescues the `display_id` and `frame_seq` attribution from the frame header prefix bytes of a
/// first frame truncated by `RESET_STREAM` halfway:
/// - in the big-endian `VideoFrameHeader` layout, `[0..8]` is `frame_seq`, `[16..18]` is
///   `display_id`, `[18]` is `codec` and `[19]` is `flags`;
/// - when `>= 20` bytes have been read with valid `codec`/`flags`, or `>= 18` bytes with
///   `display_id < MAX_TRACKED_DISPLAYS`,
///   the owning display can be restored precisely, removing the blind spot of losing `display_id`
///   when a newly subscribed secondary display's first frame is Reset in multi-display sessions.
pub fn salvage_partial_header_attribution(header_prefix: &[u8]) -> (Option<u16>, Option<u64>) {
    if header_prefix.len() < 18 {
        return (None, None);
    }
    let seq = u64::from_be_bytes(header_prefix[0..8].try_into().expect("8-byte seq"));
    let display_id = u16::from_be_bytes(header_prefix[16..18].try_into().expect("2-byte display"));
    if header_prefix.len() >= 20 {
        let valid_meta = WireVideoCodec::from_byte(header_prefix[18]).is_ok()
            && FrameFlags::from_bits(header_prefix[19]).is_ok();
        if valid_meta {
            return (Some(display_id), Some(seq));
        }
        return (None, None);
    }
    if usize::from(display_id) < MAX_TRACKED_DISPLAYS {
        (Some(display_id), Some(seq))
    } else {
        (None, None)
    }
}

/// Background Plane 2 video frame receive loop: supervises every inbound Uni-Stream read task
/// through a `JoinSet`,
/// notifying immediately when a valid `StreamReset` not covered by a new keyframe is detected, and
/// nagging for self-healing on a `500ms` period.
pub async fn run_video_receiver(
    conn: QuicConn,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    on_stream_reset: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_RECEIVERS));
    let mut active_readers = JoinSet::new();

    loop {
        let queue_wake = incoming_video.notified();
        tokio::pin!(queue_wake);
        queue_wake.as_mut().enable();
        let reminder_delay = incoming_video.next_reset_reminder_delay(std::time::Instant::now());
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(_) = active_readers.join_next(), if !active_readers.is_empty() => continue,
            _ = wait_optional_delay(reminder_delay), if reminder_delay.is_some() => {
                if incoming_video.poll_reset_reminder(std::time::Instant::now()) {
                    on_stream_reset();
                }
                continue;
            }
            _ = &mut queue_wake, if reminder_delay.is_none() => continue,
            res = conn.accept_uni() => res,
        };
        let recv = match accepted {
            Ok(stream) => stream,
            Err(err) => {
                debug!(error = %err, "Plane 2 视频 Uni-Stream 接收循环退出");
                break;
            }
        };

        let permit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = Arc::clone(&permits).acquire_owned() => match res {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let mut stream_seq = recv.stream_index() & crate::video_epoch::STREAM_MASK;
        let permitted = epoch.clone();
        let queue = Arc::clone(&incoming_video);
        let metrics_backlog = Arc::clone(&backlog);
        let reset_cb = Arc::clone(&on_stream_reset);
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                outcome = read_namespaced_stream(recv.into_inner(), &mut stream_seq, Some(permitted.as_ref()), Arc::clone(&queue), metrics_backlog) => {
                    if let VideoGopStreamOutcome::StreamReset {
                        display_id,
                        partial_frame_seq,
                    } = outcome
                        && queue.record_stream_reset_from_stream(
                            Some(stream_seq),
                            display_id,
                            partial_frame_seq,
                        )
                    {
                        reset_cb();
                    }
                }
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    if matches!(conn, QuicConn::Iroh(_)) {
        incoming_video.close();
    }
}

enum HeaderReadResult {
    Complete([u8; VIDEO_FRAME_HEADER_SIZE]),
    CleanEof,
    ConnectionLost,
    ResetOrTruncated {
        salvaged_display_id: Option<u16>,
        salvaged_seq: Option<u64>,
    },
}

/// Reads the 28-byte video frame header in pieces: keeps the prefix bytes already received, so the
/// `display_id` attribution can still be rescued if the stream is `Reset` mid-header.
async fn read_header_preserving_prefix(recv: &mut RecvStream) -> HeaderReadResult {
    let mut buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
    let mut filled = 0usize;
    while filled < VIDEO_FRAME_HEADER_SIZE {
        match recv.read(&mut buf[filled..]).await {
            Ok(Some(0)) | Ok(None) => {
                if filled == 0 {
                    return HeaderReadResult::CleanEof;
                }
                let (salvaged_display_id, salvaged_seq) =
                    salvage_partial_header_attribution(&buf[..filled]);
                return HeaderReadResult::ResetOrTruncated {
                    salvaged_display_id,
                    salvaged_seq,
                };
            }
            Ok(Some(n)) => {
                filled = filled.saturating_add(n);
            }
            Err(ReadError::ConnectionLost(_)) => return HeaderReadResult::ConnectionLost,
            Err(_) => {
                let (salvaged_display_id, salvaged_seq) =
                    salvage_partial_header_attribution(&buf[..filled]);
                return HeaderReadResult::ResetOrTruncated {
                    salvaged_display_id,
                    salvaged_seq,
                };
            }
        }
    }
    HeaderReadResult::Complete(buf)
}

/// Reads a single inbound video GoP Uni-Stream: feeds it into `IncomingVideoQueue` by QUIC
/// monotonic stream sequence,
/// making sure late old frames of a `draining_gop` arriving after the new IDR are strictly dropped,
/// and returning the display and sequence context precisely on `Reset`.
pub async fn read_video_gop_stream(
    recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) -> VideoGopStreamOutcome {
    let mut stream_seq = recv.id().index();
    read_namespaced_stream(recv, &mut stream_seq, None, incoming_video, backlog).await
}

/// Both authenticated connections share the peer's send generation, advanced only by valid
/// preambles and independent of this side's send path.
async fn read_namespaced_stream(
    mut recv: RecvStream,
    stream_seq: &mut u64,
    permitted: Option<&std::sync::atomic::AtomicU64>,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) -> VideoGopStreamOutcome {
    let mut last_display_id: Option<u16> = None;
    let mut last_frame_seq: Option<u64> = None;
    loop {
        let header_buf = match read_header_preserving_prefix(&mut recv).await {
            HeaderReadResult::Complete(buf) => buf,
            HeaderReadResult::CleanEof | HeaderReadResult::ConnectionLost => {
                trace!("入站视频 GoP Uni-Stream 正常结束");
                return VideoGopStreamOutcome::Completed;
            }
            HeaderReadResult::ResetOrTruncated {
                salvaged_display_id,
                salvaged_seq,
            } => {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!("入站视频 GoP Uni-Stream 在帧头阶段被 reset 或半截中断");
                return VideoGopStreamOutcome::StreamReset {
                    display_id: salvaged_display_id.or(last_display_id),
                    partial_frame_seq: salvaged_seq.or(last_frame_seq),
                };
            }
        };

        if last_frame_seq.is_none()
            && *stream_seq <= crate::video_epoch::STREAM_MASK
            && let Some(limit) = permitted
            && let Some(epoch) = crate::video_epoch::decode(&header_buf)
        {
            if epoch < limit.fetch_max(epoch, std::sync::atomic::Ordering::AcqRel) {
                return VideoGopStreamOutcome::Completed;
            }
            *stream_seq |= epoch << 48;
            continue;
        }
        if permitted.is_some_and(|limit| {
            *stream_seq >> 48 < limit.load(std::sync::atomic::Ordering::Acquire)
        }) {
            return VideoGopStreamOutcome::Completed;
        }
        let header = match VideoFrameHeader::decode(&header_buf) {
            Ok(header) => header,
            Err(err) => {
                warn!(error = %err, "收到非法 Plane 2 视频帧头，已丢弃该子流");
                let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));
                return VideoGopStreamOutcome::InvalidHeader;
            }
        };
        last_display_id = Some(header.display_id);
        last_frame_seq = Some(header.frame_seq);

        let mut payload = vec![0u8; header.payload_len as usize];
        if header.payload_len > 0
            && let Err(err) = recv.read_exact(&mut payload).await
        {
            if is_read_exact_stream_reset(&err, false) {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!(
                    frame_seq = header.frame_seq,
                    error = ?err,
                    "入站视频 GoP Uni-Stream 在载荷阶段被 reset 或半截断开"
                );
                return VideoGopStreamOutcome::StreamReset {
                    display_id: Some(header.display_id),
                    partial_frame_seq: Some(header.frame_seq),
                };
            }
            return VideoGopStreamOutcome::Completed;
        }

        incoming_video.push_from_stream(Some(*stream_seq), IncomingVideoFrame { header, payload });
    }
}
