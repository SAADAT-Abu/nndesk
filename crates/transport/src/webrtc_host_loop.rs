//! `webrtc-host` `str0m` Sans-IO event main loop: strictly follows the single-step
//! `poll_output -> Timeout` invariant,
//! driving multi-NIC UDP send/receive, lossless async `ChannelBufferedAmountLow` backpressure, the
//! 2.5s split-brain-free soft fallback and real ICE RTT sampling.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_protocol::{
    ControlMessage, WEBRTC_DC_BULK, WEBRTC_DC_CTRL, WEBRTC_DC_MEDIA, WebRtcReassembler,
    WebRtcSignalKind,
};
use str0m::{
    Event, IceConnectionState, Input, Output, Rtc,
    channel::ChannelId,
    net::{Protocol, Receive},
};
use tokio::{net::UdpSocket, sync::mpsc};
use tracing::{debug, info};

use crate::{
    video_display_hub::DisplayIdrNeededCallback,
    webrtc_host_bridge::WebRtcInboundEvent,
    webrtc_host_channel_io::{
        emit_fallback, handle_bulk_chunk, handle_ctrl_chunk, handle_media_chunk, handle_media_cmd,
        handle_reliable_cmd, send_dc_ping,
    },
    webrtc_host_ice::BoundIceSocket,
    webrtc_media_gate::{DisplayPframeLockTable, SharedIceStats, WebRtcVideoRxGate},
    webrtc_reliable_queue::{LosslessMpscOutbox, ReliableChannelTxQueue, ReliableWriteAck},
};

const PING_SAMPLE_INTERVAL: Duration = Duration::from_millis(900);
const EXIT_DRAIN_BUDGET: Duration = Duration::from_millis(250);

/// Reliable control/bulk and lifecycle commands (separate from the high-frequency media queue, so
/// 60fps video frames cannot crowd out control and file streams).
pub(crate) enum ReliableBridgeCmd {
    RemoteIceCandidate(String),
    SendControl {
        framed: Vec<u8>,
        ack: Option<ReliableWriteAck>,
    },
    SendBulk {
        mux_bytes: Vec<u8>,
        ack: Option<ReliableWriteAck>,
    },
    SoftFallback,
    Shutdown,
}

/// Unreliable real-time audio/video send commands.
pub(crate) enum MediaBridgeCmd {
    SendVideo {
        display_id: u16,
        is_keyframe: bool,
        wire: Vec<u8>,
    },
    SendAudioDatagram {
        raw: Vec<u8>,
        is_audio: bool,
        ack: Option<tokio::sync::oneshot::Sender<bool>>,
    },
}

pub(crate) struct LoopSharedState {
    pub(crate) teardown: tokio::sync::watch::Receiver<Option<String>>,
    pub(crate) hard_terminated: Arc<AtomicBool>,
    pub(crate) ctrl_ready: Arc<AtomicBool>,
    pub(crate) media_ready: Arc<AtomicBool>,
    pub(crate) bulk_ready: Arc<AtomicBool>,
    pub(crate) soft_delayed: Arc<AtomicBool>,
    pub(crate) rtt_ms: Arc<AtomicU32>,
    pub(crate) audio_datagram_drops: Arc<AtomicU64>,
    pub(crate) pframe_locks: Arc<StdMutex<DisplayPframeLockTable>>,
    pub(crate) ice_stats: Arc<StdMutex<SharedIceStats>>,
    pub(crate) on_idr_needed: DisplayIdrNeededCallback,
    pub(crate) soft_fallback_timeout: Duration,
    pub(crate) hard_timeout: Duration,
}

struct UdpDatagram {
    destination: SocketAddr,
    source: SocketAddr,
    data: Vec<u8>,
}

/// Runs the `str0m` Sans-IO host event loop: drains every `Output` until `Output::Timeout`,
/// responding to `ChannelBufferedAmountLow`
/// The soft timeout only resumes relay video; all three channels must finish the handshake before
/// the hard deadline.
pub(crate) async fn run_webrtc_host_loop(
    mut rtc: Rtc,
    sockets: Vec<BoundIceSocket>,
    (mut reliable_cmd_rx, mut media_cmd_rx): (
        mpsc::Receiver<ReliableBridgeCmd>,
        mpsc::Receiver<MediaBridgeCmd>,
    ),
    signal_out_tx: mpsc::Sender<ControlMessage>,
    inbound_tx: mpsc::Sender<WebRtcInboundEvent>,
    mut shared: LoopSharedState,
) {
    let (udp_tx, mut udp_rx) = mpsc::channel::<UdpDatagram>(512);
    let mut readers = Vec::with_capacity(sockets.len());
    let mut sock_map: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::with_capacity(sockets.len());
    let mut fallback_v4: Option<Arc<UdpSocket>> = None;
    let mut fallback_v6: Option<Arc<UdpSocket>> = None;

    for item in &sockets {
        sock_map.insert(item.local_addr, Arc::clone(&item.socket));
        if item.is_primary_v4
            || (item.local_addr.is_ipv4()
                && !item.local_addr.ip().is_loopback()
                && fallback_v4.is_none())
        {
            fallback_v4 = Some(Arc::clone(&item.socket));
        } else if item.local_addr.is_ipv6() && fallback_v6.is_none() {
            fallback_v6 = Some(Arc::clone(&item.socket));
        }
        let sock = Arc::clone(&item.socket);
        let dest = item.local_addr;
        let tx = udp_tx.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, source) = match sock.recv_from(&mut buf).await {
                    Ok(packet) => packet,
                    Err(err) if crate::udp_socket::is_transient_udp_recv_error(&err) => continue,
                    Err(_) => break,
                };
                if n > 0
                    && tx
                        .send(UdpDatagram {
                            destination: dest,
                            source,
                            data: buf[..n].to_vec(),
                        })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(udp_tx);

    let started_at = Instant::now();
    let soft_deadline = started_at + shared.soft_fallback_timeout;
    let hard_deadline = started_at + shared.hard_timeout;
    let mut upgrade_announced = false;
    let mut last_remote_addr: Option<SocketAddr> = None;
    let mut last_ping_at = started_at;
    let mut ping_seq: u64 = 1;

    let mut ctrl_cid: Option<ChannelId> = None;
    let mut media_cid: Option<ChannelId> = None;
    let mut bulk_cid: Option<ChannelId> = None;
    let mut ctrl_tx_queue = ReliableChannelTxQueue::default();
    let mut bulk_tx_queue = ReliableChannelTxQueue::default();
    let mut signal_outbox = LosslessMpscOutbox::new(signal_out_tx);
    let mut inbound_outbox = LosslessMpscOutbox::new(inbound_tx);
    let mut ctrl_reasm = WebRtcReassembler::default();
    let mut bulk_reasm = WebRtcReassembler::default();
    let mut media_gate = WebRtcVideoRxGate::new();
    let mut next_msg_id: u32 = 1;

    let send_udp = |source: SocketAddr, dest: SocketAddr, bytes: &[u8]| {
        let sock = sock_map.get(&source).or_else(|| {
            if dest.is_ipv4() {
                fallback_v4
                    .as_ref()
                    .or_else(|| sockets.first().map(|s| &s.socket))
            } else {
                fallback_v6
                    .as_ref()
                    .or_else(|| sockets.first().map(|s| &s.socket))
            }
        });
        if let Some(s) = sock
            && s.try_send_to(bytes, dest).is_ok()
        {
            shared
                .ice_stats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_udp_tx(bytes.len());
        }
    };

    let peer_reason;
    let exit_reason = 'outer: loop {
        if shared.hard_terminated.load(Ordering::Acquire) {
            break 'outer None;
        }
        if !upgrade_announced && Instant::now() >= hard_deadline {
            break 'outer Some("hard_timeout");
        }
        let next_timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => send_udp(tx.source, tx.destination, &tx.contents),
                Ok(Output::Event(evt)) => match evt {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected)
                    | Event::Closed => {
                        info!("WebRTC 被控端 ICE/DTLS 连接断开，无感热回退至 iroh-relay");
                        break 'outer Some("ice_disconnected");
                    }
                    Event::ChannelOpen(cid, label) => {
                        info!(%label, ?cid, "WebRTC 被控端 DataChannel 已打开");
                        match label.as_str() {
                            WEBRTC_DC_CTRL => {
                                ctrl_cid = Some(cid);
                                shared.ctrl_ready.store(true, Ordering::Release);
                                ctrl_tx_queue.on_channel_open(&mut rtc, cid);
                            }
                            WEBRTC_DC_MEDIA => {
                                media_cid = Some(cid);
                            }
                            WEBRTC_DC_BULK => {
                                bulk_cid = Some(cid);
                                shared.bulk_ready.store(true, Ordering::Release);
                                bulk_tx_queue.on_channel_open(&mut rtc, cid);
                            }
                            _ => {}
                        }
                        if !upgrade_announced
                            && ctrl_cid.is_some()
                            && media_cid.is_some()
                            && bulk_cid.is_some()
                        {
                            upgrade_announced = true;
                            let displays = {
                                let mut locks = shared
                                    .pframe_locks
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                let displays = locks.begin_upgrade();
                                shared.soft_delayed.store(false, Ordering::Release);
                                shared.media_ready.store(true, Ordering::Release);
                                displays
                            };
                            let _ = signal_outbox.push_lossless(ControlMessage::WebRtcSignal {
                                kind: WebRtcSignalKind::UpgradeReady,
                                payload: "p2p_ready".to_owned(),
                                mid: None,
                                mline_index: None,
                            });
                            for display in displays {
                                (shared.on_idr_needed)(display);
                            }
                            send_dc_ping(
                                &mut rtc,
                                ctrl_cid,
                                &mut ctrl_tx_queue,
                                &mut ping_seq,
                                &mut next_msg_id,
                            );
                            last_ping_at = Instant::now();
                        }
                    }
                    Event::ChannelBufferedAmountLow(cid) => {
                        if Some(cid) == ctrl_cid {
                            ctrl_tx_queue.on_buffered_amount_low(&mut rtc, ctrl_cid);
                        } else if Some(cid) == bulk_cid {
                            bulk_tx_queue.on_buffered_amount_low(&mut rtc, bulk_cid);
                        }
                    }
                    Event::ChannelClose(cid) => {
                        if ctrl_cid == Some(cid) {
                            ctrl_cid = None;
                            shared.ctrl_ready.store(false, Ordering::Release);
                            ctrl_tx_queue.fail_all("The WebRTC nndesk-ctrl channel is closed");
                        }
                        if media_cid == Some(cid) {
                            media_cid = None;
                            shared.media_ready.store(false, Ordering::Release);
                        }
                        if bulk_cid == Some(cid) {
                            bulk_cid = None;
                            shared.bulk_ready.store(false, Ordering::Release);
                            bulk_tx_queue.fail_all("The WebRTC nndesk-bulk channel is closed");
                        }
                        if upgrade_announced
                            && (ctrl_cid.is_none() || media_cid.is_none() || bulk_cid.is_none())
                        {
                            break 'outer Some("datachannel_closed");
                        }
                    }
                    Event::ChannelData(cd) => {
                        if Some(cd.id) == ctrl_cid {
                            handle_ctrl_chunk(
                                &mut rtc,
                                cd.id,
                                &cd.data,
                                (&mut ctrl_reasm, &mut ctrl_tx_queue, &mut next_msg_id),
                                (&mut inbound_outbox, &shared, last_remote_addr),
                            );
                        } else if Some(cd.id) == media_cid {
                            handle_media_chunk(
                                &cd.data,
                                &mut media_gate,
                                &mut signal_outbox,
                                &mut inbound_outbox,
                            );
                        } else if Some(cd.id) == bulk_cid {
                            handle_bulk_chunk(&cd.data, &mut bulk_reasm, &mut inbound_outbox);
                        }
                    }
                    Event::PeerStats(ps) => {
                        let mut guard = shared
                            .ice_stats
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.observe_peer_stats(&ps, last_remote_addr);
                        if guard.stats.rtt_ms > 0 {
                            shared.rtt_ms.store(guard.stats.rtt_ms, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    debug!(error = %err, "str0m poll_output 错误，回退至 iroh-relay");
                    break 'outer Some("rtc_error");
                }
            }
        };

        if !rtc.is_alive() {
            break 'outer Some("rtc_closed");
        }
        let now = Instant::now();
        if !upgrade_announced
            && now >= soft_deadline
            && !shared.soft_delayed.swap(true, Ordering::AcqRel)
        {
            emit_fallback(&mut signal_outbox, &mut inbound_outbox, "soft_timeout");
        }
        if upgrade_announced && now.saturating_duration_since(last_ping_at) >= PING_SAMPLE_INTERVAL
        {
            send_dc_ping(
                &mut rtc,
                ctrl_cid,
                &mut ctrl_tx_queue,
                &mut ping_seq,
                &mut next_msg_id,
            );
            last_ping_at = now;
        }

        let mut wait_dur = next_timeout
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(1), Duration::from_millis(250));
        if !upgrade_announced {
            let next_deadline = if shared.soft_delayed.load(Ordering::Acquire) {
                hard_deadline
            } else {
                soft_deadline.min(hard_deadline)
            };
            wait_dur = wait_dur.min(
                next_deadline
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            );
        }

        tokio::select! {
            biased;
            changed = shared.teardown.changed() => {
                if changed.is_err() { break 'outer None; }
                peer_reason = shared.teardown.borrow_and_update().clone();
                break 'outer peer_reason.as_deref();
            }
            res = signal_outbox.reserve_owned(), if signal_outbox.has_pending() => {
                match res {
                    Ok(permit) => signal_outbox.commit_permit(permit),
                    Err(_) => signal_outbox.clear(),
                }
            }
            res = inbound_outbox.reserve_owned(), if inbound_outbox.has_pending() => {
                match res {
                    Ok(permit) => inbound_outbox.commit_permit(permit),
                    Err(_) => inbound_outbox.clear(),
                }
            }
            pkt = udp_rx.recv() => {
                let Some(pkt) = pkt else { break 'outer Some("udp_closed"); };
                if let Ok(recv) = Receive::new(Protocol::Udp, pkt.source, pkt.destination, &pkt.data) {
                    let input = Input::Receive(Instant::now(), recv);
                    if rtc.accepts(&input) {
                        last_remote_addr = Some(pkt.source);
                        shared
                            .ice_stats
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .record_udp_rx(pkt.data.len(), pkt.source);
                        if rtc.handle_input(input).is_err() {
                            break 'outer Some("rtc_error");
                        }
                        if ctrl_tx_queue.has_pending() {
                            ctrl_tx_queue.flush(&mut rtc, ctrl_cid);
                        }
                        if bulk_tx_queue.has_pending() {
                            bulk_tx_queue.flush(&mut rtc, bulk_cid);
                        }
                    }
                }
            }
            rcmd = reliable_cmd_rx.recv() => {
                let Some(rcmd) = rcmd else { break 'outer None; };
                if !handle_reliable_cmd(
                    rcmd,
                    &mut rtc,
                    (ctrl_cid, bulk_cid),
                    (&mut ctrl_tx_queue, &mut bulk_tx_queue),
                    &mut next_msg_id,
                    &shared,
                ) {
                    break 'outer None;
                }
            }
            Some(mcmd) = media_cmd_rx.recv() => {
                handle_media_cmd(mcmd, &mut rtc, media_cid, &mut next_msg_id, &shared);
            }
            _ = tokio::time::sleep(wait_dur) => {
                if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                    break 'outer Some("rtc_error");
                }
                if ctrl_tx_queue.has_pending() {
                    ctrl_tx_queue.flush(&mut rtc, ctrl_cid);
                }
                if bulk_tx_queue.has_pending() {
                    bulk_tx_queue.flush(&mut rtc, bulk_cid);
                }
            }
        }
    };

    shared.hard_terminated.store(true, Ordering::Release);
    if let Some(reason) = exit_reason {
        emit_fallback(&mut signal_outbox, &mut inbound_outbox, reason);
    }
    rtc.disconnect();
    shared.ctrl_ready.store(false, Ordering::Release);
    shared.media_ready.store(false, Ordering::Release);
    shared.bulk_ready.store(false, Ordering::Release);
    ctrl_tx_queue.fail_all("The WebRTC session is closed or fell back to iroh-relay");
    bulk_tx_queue.fail_all("The WebRTC session is closed or fell back to iroh-relay");
    for task in readers {
        task.abort();
    }
    signal_outbox.drain_bounded(EXIT_DRAIN_BUDGET).await;
    inbound_outbox.drain_bounded(EXIT_DRAIN_BUDGET).await;
}
