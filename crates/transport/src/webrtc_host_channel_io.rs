//! `webrtc-host` DataChannel 15KiB 分片收发、可靠队列入队、控制面 `Ping`/`Pong` 测距与出站命令执行辅助模块。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::atomic::Ordering,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_application::AppError;
use nndesk_protocol::{
    ControlMessage, IdrReason, WebRtcChannelKind, WebRtcReassembler, WebRtcSignalKind,
    decode_webrtc_bulk_mux, encode_control_frame, split_webrtc_message,
};
use str0m::{Candidate, Rtc, channel::ChannelId};
use tracing::{debug, warn};

use crate::{
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    webrtc_host_bridge::{WEBRTC_MEDIA_BACKPRESSURE_BYTES, WebRtcInboundEvent},
    webrtc_host_ice::WEBRTC_SCTP_MAX_BUFFERED_BYTES,
    webrtc_host_loop::{LoopSharedState, MediaBridgeCmd, ReliableBridgeCmd},
    webrtc_media_gate::{VideoChunkFeedOutcome, WebRtcVideoRxGate},
    webrtc_reliable_queue::{LosslessMpscOutbox, ReliableChannelTxQueue, ReliableWriteAck},
};

/// 在已经更新本地路由状态后向两端发布同一原因，保持浏览器与视频泵一致。
pub(crate) fn emit_fallback(
    signal_outbox: &mut LosslessMpscOutbox<ControlMessage>,
    inbound_outbox: &mut LosslessMpscOutbox<WebRtcInboundEvent>,
    reason: &str,
) {
    let _ = signal_outbox.push_lossless(ControlMessage::WebRtcSignal {
        kind: WebRtcSignalKind::FallbackRelay,
        payload: reason.to_owned(),
        mid: None,
        mline_index: None,
    });
    let _ = inbound_outbox.push_lossless(WebRtcInboundEvent::FallbackToRelay {
        reason: reason.to_owned(),
    });
}

/// 将 `split_webrtc_message` 产出的 15KiB 媒体分片序列写入不可靠 PR-SCTP DataChannel；
/// 任一分片遭 SCTP 缓冲区拒绝时立即返回 `false` 供视频通道触发按屏 P 帧锁死自愈。
pub(crate) fn write_media_chunks_to_channel(
    rtc: &mut Rtc,
    cid: ChannelId,
    chunks: &[Vec<u8>],
) -> bool {
    let Some(mut ch) = rtc.channel(cid) else {
        return false;
    };
    for chunk in chunks {
        if !matches!(ch.write(true, chunk), Ok(true)) {
            return false;
        }
    }
    true
}

/// 将一条可靠消息（`Control` 或 `Bulk`）拆分为 `<= 15KiB` 分片并送入对应通道的 `ReliableChannelTxQueue`，绝不静默丢片。
pub(crate) fn enqueue_reliable_payload(
    kind: WebRtcChannelKind,
    payload: &[u8],
    ack: Option<ReliableWriteAck>,
    next_msg_id: &mut u32,
    queue: &mut ReliableChannelTxQueue,
    rtc: &mut Rtc,
    cid: Option<ChannelId>,
) {
    match split_webrtc_message(kind, *next_msg_id, payload) {
        Ok(chunks) => {
            *next_msg_id = next_msg_id.wrapping_add(1);
            queue.enqueue(chunks, ack, rtc, cid);
        }
        Err(err) => {
            if let Some(tx) = ack {
                let _ = tx.send(Err(AppError::Protocol(err)));
            }
        }
    }
}

/// 在 `nndesk-ctrl` 有序队列上入队微秒级 `ControlMessage::Ping`，与业务控制帧严格整包串行不交错。
pub(crate) fn send_dc_ping(
    rtc: &mut Rtc,
    ctrl_cid: Option<ChannelId>,
    ctrl_queue: &mut ReliableChannelTxQueue,
    ping_seq: &mut u64,
    next_msg_id: &mut u32,
) {
    if ctrl_cid.is_none() {
        return;
    };
    let ping = ControlMessage::Ping {
        seq: *ping_seq,
        client_ts_us: now_unix_us(),
    };
    *ping_seq = ping_seq.wrapping_add(1);
    if let Ok(framed) = encode_control_frame(&ping) {
        enqueue_reliable_payload(
            WebRtcChannelKind::Control,
            &framed,
            None,
            next_msg_id,
            ctrl_queue,
            rtc,
            ctrl_cid,
        );
    }
}

/// 重组并处理 `nndesk-ctrl` 入站分片：内建 `Ping`/`Pong` 实时往返 RTT/抖动更新，并通过无损队列上送业务控制帧。
pub(crate) fn handle_ctrl_chunk(
    rtc: &mut Rtc,
    cid: ChannelId,
    data: &[u8],
    (reasm, ctrl_queue, next_msg_id): (
        &mut WebRtcReassembler,
        &mut ReliableChannelTxQueue,
        &mut u32,
    ),
    (inbound_outbox, shared, remote_addr): (
        &mut LosslessMpscOutbox<WebRtcInboundEvent>,
        &LoopSharedState,
        Option<SocketAddr>,
    ),
) {
    let Ok(Some((WebRtcChannelKind::Control, framed))) = reasm.push(data) else {
        return;
    };
    match decode_control_frame_tolerant(&framed) {
        Ok(ControlFrameDecode::Known(ControlMessage::Ping { seq, client_ts_us })) => {
            let pong = ControlMessage::Pong {
                seq,
                client_ts_us,
                host_rx_us: now_unix_us(),
            };
            if let Ok(resp) = encode_control_frame(&pong) {
                enqueue_reliable_payload(
                    WebRtcChannelKind::Control,
                    &resp,
                    None,
                    next_msg_id,
                    ctrl_queue,
                    rtc,
                    Some(cid),
                );
            }
        }
        Ok(ControlFrameDecode::Known(ControlMessage::Pong { client_ts_us, .. })) => {
            let now_us = now_unix_us();
            let rtt_us = now_us.saturating_sub(client_ts_us).max(1);
            let mut guard = shared
                .ice_stats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.observe_ping_rtt(rtt_us, remote_addr);
            shared.rtt_ms.store(guard.stats.rtt_ms, Ordering::Relaxed);
        }
        Ok(ControlFrameDecode::Known(msg)) => {
            let _ = inbound_outbox.push_lossless(WebRtcInboundEvent::Control(msg));
        }
        Ok(ControlFrameDecode::UnknownVariant(tag)) => {
            warn!(
                variant_tag = tag,
                "WebRTC nndesk-ctrl 收到未知新版控制消息变体，已安全跳过"
            );
        }
        Err(err) => warn!(error = %err, "WebRTC nndesk-ctrl 解码控制帧失败"),
    }
}

/// 处理 `nndesk-media` PR-SCTP 入站分片：缺片或下游媒体缓冲满时按 `display_id` 锁死 P 帧并无损投递 `RequestIdr`。
pub(crate) fn handle_media_chunk(
    data: &[u8],
    gate: &mut WebRtcVideoRxGate,
    signal_outbox: &mut LosslessMpscOutbox<ControlMessage>,
    inbound_outbox: &mut LosslessMpscOutbox<WebRtcInboundEvent>,
) {
    match gate.feed_chunk(data) {
        Ok(VideoChunkFeedOutcome::BufferedOrLocked { request_idr_for }) => {
            if let Some(display_id) = request_idr_for {
                let _ = signal_outbox.push_lossless(ControlMessage::RequestIdr {
                    display_id,
                    reason: IdrReason::PacketLoss,
                });
            }
        }
        Ok(VideoChunkFeedOutcome::Frame {
            frame,
            request_idr_for,
        }) => {
            if let Some(display_id) = request_idr_for {
                let _ = signal_outbox.push_lossless(ControlMessage::RequestIdr {
                    display_id,
                    reason: IdrReason::PacketLoss,
                });
            }
            let frame_display = frame.header.display_id;
            if !inbound_outbox.try_send_best_effort(WebRtcInboundEvent::Video(frame)) {
                gate.lock_display(frame_display);
                let _ = signal_outbox.push_lossless(ControlMessage::RequestIdr {
                    display_id: frame_display,
                    reason: IdrReason::PacketLoss,
                });
            }
        }
        Ok(VideoChunkFeedOutcome::Datagram(pkt)) => {
            let _ = inbound_outbox.try_send_best_effort(WebRtcInboundEvent::Datagram(pkt));
        }
        Err(err) => debug!(error = %err, "WebRTC nndesk-media 丢弃损坏媒体分片"),
    }
}

/// 重组 `nndesk-bulk` 有序可靠 DataChannel 分片并通过无损队列上送 `BulkFrame`，严禁 `try_send` 丢块。
pub(crate) fn handle_bulk_chunk(
    data: &[u8],
    reasm: &mut WebRtcReassembler,
    inbound_outbox: &mut LosslessMpscOutbox<WebRtcInboundEvent>,
) {
    if let Ok(Some((WebRtcChannelKind::Bulk, mux_bytes))) = reasm.push(data)
        && let Ok((kind, stream_id, frame)) = decode_webrtc_bulk_mux(&mux_bytes)
    {
        let _ = inbound_outbox.push_lossless(WebRtcInboundEvent::Bulk {
            kind,
            stream_id,
            frame,
        });
    }
}

/// 执行可靠控制/批量/信令命令（与高频媒体通道完全隔离）；返回 `false` 表示应优雅退出主循环。
pub(crate) fn handle_reliable_cmd(
    cmd: ReliableBridgeCmd,
    rtc: &mut Rtc,
    (ctrl_cid, bulk_cid): (Option<ChannelId>, Option<ChannelId>),
    (ctrl_queue, bulk_queue): (&mut ReliableChannelTxQueue, &mut ReliableChannelTxQueue),
    next_msg_id: &mut u32,
    shared: &LoopSharedState,
) -> bool {
    match cmd {
        ReliableBridgeCmd::Shutdown => {
            rtc.disconnect();
            false
        }
        ReliableBridgeCmd::SoftFallback => {
            if !shared.media_ready.load(Ordering::Acquire) {
                shared.soft_delayed.store(true, Ordering::Release);
            }
            true
        }
        ReliableBridgeCmd::RemoteIceCandidate(raw) => {
            let cleaned = raw.trim().trim_start_matches("a=");
            if !cleaned.is_empty()
                && let Ok(cand) = Candidate::from_sdp_string(cleaned)
            {
                rtc.add_remote_candidate(cand);
            }
            true
        }
        ReliableBridgeCmd::SendControl { framed, ack } => {
            enqueue_reliable_payload(
                WebRtcChannelKind::Control,
                &framed,
                ack,
                next_msg_id,
                ctrl_queue,
                rtc,
                ctrl_cid,
            );
            true
        }
        ReliableBridgeCmd::SendBulk { mux_bytes, ack } => {
            enqueue_reliable_payload(
                WebRtcChannelKind::Bulk,
                &mux_bytes,
                ack,
                next_msg_id,
                bulk_queue,
                rtc,
                bulk_cid,
            );
            true
        }
    }
}

/// 执行不可靠实时媒体（视频帧 / 音频 Datagram）发送命令。
pub(crate) fn handle_media_cmd(
    cmd: MediaBridgeCmd,
    rtc: &mut Rtc,
    media_cid: Option<ChannelId>,
    next_msg_id: &mut u32,
    shared: &LoopSharedState,
) {
    match cmd {
        MediaBridgeCmd::SendAudioDatagram { raw, is_audio, ack } => {
            let accepted = write_audio_datagram_to_channel(rtc, media_cid, &raw, next_msg_id);
            if !accepted && is_audio {
                // writer 拒绝与 mpsc 入队拒绝使用同一计数口径，且不把 mouse/telemetry 误计为音频。
                shared.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(ack) = ack {
                let _ = ack.send(accepted);
            }
        }
        MediaBridgeCmd::SendVideo {
            display_id,
            is_keyframe,
            wire,
        } => {
            send_video_over_media_channel(
                rtc,
                media_cid,
                display_id,
                is_keyframe,
                &wire,
                next_msg_id,
                shared,
            );
        }
    }
}

/// 返回音频 Datagram 是否完整写入 PR-SCTP；任何背压、分片或 writer 失败都明确返回 `false`。
fn write_audio_datagram_to_channel(
    rtc: &mut Rtc,
    media_cid: Option<ChannelId>,
    raw: &[u8],
    next_msg_id: &mut u32,
) -> bool {
    let Some(cid) = media_cid else {
        return false;
    };
    let buffered = rtc
        .channel(cid)
        .map_or(usize::MAX, |mut ch| ch.buffered_amount());
    if buffered > WEBRTC_MEDIA_BACKPRESSURE_BYTES
        || buffered.saturating_add(raw.len()) > WEBRTC_SCTP_MAX_BUFFERED_BYTES
    {
        return false;
    }
    let Ok(chunks) = split_webrtc_message(WebRtcChannelKind::AudioDatagram, *next_msg_id, raw)
    else {
        return false;
    };
    *next_msg_id = next_msg_id.wrapping_add(1);
    write_media_chunks_to_channel(rtc, cid, &chunks)
}

/// 将单帧视频按 15KiB 分片投递至 `nndesk-media` PR-SCTP 通道；若 SCTP 缓冲超阈值或分片写入失败，
/// 仅锁死当前 `display_id` 的后续 P 帧并触发按屏 IDR 回调，绝不波及其它屏幕。
fn send_video_over_media_channel(
    rtc: &mut Rtc,
    media_cid: Option<ChannelId>,
    display_id: u16,
    is_keyframe: bool,
    wire: &[u8],
    next_msg_id: &mut u32,
    shared: &LoopSharedState,
) {
    let Some(cid) = media_cid else {
        return;
    };
    let buffered = rtc
        .channel(cid)
        .map_or(usize::MAX, |mut ch| ch.buffered_amount());
    let over_budget = (!is_keyframe && buffered > WEBRTC_MEDIA_BACKPRESSURE_BYTES)
        || buffered.saturating_add(wire.len()) > WEBRTC_SCTP_MAX_BUFFERED_BYTES;
    if over_budget {
        lock_display_and_notify_idr(display_id, shared);
        return;
    }
    let Ok(chunks) = split_webrtc_message(WebRtcChannelKind::Video, *next_msg_id, wire) else {
        return;
    };
    *next_msg_id = next_msg_id.wrapping_add(1);
    if write_media_chunks_to_channel(rtc, cid, &chunks) {
        if is_keyframe {
            shared
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .unlock(display_id);
        }
    } else {
        lock_display_and_notify_idr(display_id, shared);
    }
}

/// 标记指定 `display_id` 进入出站 P 帧丢弃锁死态，并在节流允许时回调宿主编码器立刻生成新 IDR。
fn lock_display_and_notify_idr(display_id: u16, shared: &LoopSharedState) {
    let fire = shared
        .pframe_locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .lock_and_should_request_idr(display_id, Instant::now());
    if fire {
        (shared.on_idr_needed)(display_id);
    }
}

/// 读取当前 UNIX 墙钟微秒时间戳，供 `ControlMessage::Ping`/`Pong` 携带往返时戳。
fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
