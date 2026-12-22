//! `webrtc-host` gate for per-display P-frame lock self-healing on video fragment loss, and
//! aggregator of real ICE candidate pair RTT/throughput statistics.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::{IncomingVideoFrame, PeerConnectionStats};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{
    DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader,
    WEBRTC_CHUNK_HEADER_SIZE, WebRtcChannelKind, WebRtcChunkHeader, WebRtcReassembler,
};
use str0m::stats::PeerStats;

use crate::{
    stats::{
        classify_ip_path_kind, duration_to_ceil_millis_u32, duration_to_millis_f32,
        format_display_ip, smooth_rtt_jitter_ms,
    },
    video_idr_demand::IDR_CALLBACK_THROTTLE,
};

const IDR_REMINDER_INTERVAL: Duration = Duration::from_millis(350);

/// Sender-side table of per-`display_id` fragment loss/congestion P-frame locks and throttled nag
/// state.
#[derive(Default)]
pub(crate) struct DisplayPframeLockTable {
    pending_displays: std::collections::BTreeSet<u16>,
    locked_since: HashMap<u16, Instant>,
    last_idr_fire: HashMap<u16, Instant>,
}

impl DisplayPframeLockTable {
    /// Records displays carried by the relay during negotiation; at the switch, keyframes must be
    /// resent for those reference chains.
    pub(crate) fn record_relay_display(&mut self, display_id: u16) {
        self.pending_displays.insert(display_id);
    }

    /// Locks delta frames before the switch until the new path writes a keyframe; asks for the
    /// primary display first when no video has been received yet.
    pub(crate) fn begin_upgrade(&mut self) -> Vec<u16> {
        if self.pending_displays.is_empty() {
            self.pending_displays.insert(0);
        }
        let displays = std::mem::take(&mut self.pending_displays);
        let now = Instant::now();
        for &display in &displays {
            self.lock_and_should_request_idr(display, now);
        }
        displays.into_iter().collect()
    }

    pub(crate) fn is_locked(&self, display_id: u16) -> bool {
        self.locked_since.contains_key(&display_id)
    }

    pub(crate) fn unlock(&mut self, display_id: u16) {
        self.locked_since.remove(&display_id);
    }

    /// Locks P-frame sending of a given display, deciding by a 150ms throttle whether to request a
    /// new IDR immediately.
    pub(crate) fn lock_and_should_request_idr(&mut self, display_id: u16, now: Instant) -> bool {
        self.locked_since.entry(display_id).or_insert(now);
        let should_fire = self
            .last_idr_fire
            .get(&display_id)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= IDR_CALLBACK_THROTTLE);
        if should_fire {
            self.last_idr_fire.insert(display_id, now);
        }
        should_fire
    }

    /// While a display is in the locked P-frame drop state, checks whether the 350ms periodic nag
    /// time has been reached.
    pub(crate) fn should_remind_locked_idr(&mut self, display_id: u16, now: Instant) -> bool {
        if !self.is_locked(display_id) {
            return false;
        }
        let due = self
            .last_idr_fire
            .get(&display_id)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= IDR_REMINDER_INTERVAL);
        if due {
            self.last_idr_fire.insert(display_id, now);
        }
        due
    }
}

/// Receiver-side `nndesk-media` 15KiB fragment reassembly and fragment-loss P-frame lock to IDR
/// self-healing state machine (pure in-memory, deterministically testable).
#[derive(Default)]
pub struct WebRtcVideoRxGate {
    reassembler: WebRtcReassembler,
    msg_display_hint: HashMap<u32, u16>,
    locked_displays: HashMap<u16, Instant>,
    last_seq_by_display: HashMap<u16, u64>,
    last_active_display: Option<u16>,
}

/// Result after feeding a single `nndesk-media` fragment on the receive side.
#[derive(Debug, Eq, PartialEq)]
pub enum VideoChunkFeedOutcome {
    /// The fragment is still waiting for the rest of the same frame, or was silently blocked by the
    /// P-frame lock gate.
    BufferedOrLocked { request_idr_for: Option<u16> },
    /// A video frame fully reassembled and passing the reference chain integrity check (with an
    /// optional rescue IDR request for another display's missing fragments).
    Frame {
        frame: IncomingVideoFrame,
        request_idr_for: Option<u16>,
    },
    /// A fully reassembled audio/datagram packet.
    Datagram(DatagramPacket),
}

impl WebRtcVideoRxGate {
    /// Creates an empty receiver-side media fragment reassembly and reference chain self-healing
    /// gate.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queries whether a given display is currently in the "P-frames locked waiting for IDR" state
    /// due to fragment loss.
    pub fn is_display_locked(&self, display_id: u16) -> bool {
        self.locked_displays.contains_key(&display_id)
    }

    /// Explicitly puts a given display into the P-frame lock state waiting for a brand-new IDR
    /// (e.g. when the downstream consumer channel is momentarily full and drops frames, so the
    /// reference chain does not corrupt the picture).
    pub fn lock_display(&mut self, display_id: u16) {
        self.locked_displays.insert(display_id, Instant::now());
    }

    /// Feeds a raw `nndesk-media` fragment: recognizes the first fragment's `display_id`
    /// automatically and detects `WebRtcReassembler` fragment loss and sequence gaps.
    pub fn feed_chunk(&mut self, chunk: &[u8]) -> Result<VideoChunkFeedOutcome, String> {
        let header = WebRtcChunkHeader::decode(chunk).map_err(|e| e.to_string())?;
        if header.kind == WebRtcChannelKind::Video
            && header.index == 0
            && chunk.len() >= WEBRTC_CHUNK_HEADER_SIZE + VIDEO_FRAME_HEADER_SIZE
            && let Ok(vh) = VideoFrameHeader::decode(
                &chunk
                    [WEBRTC_CHUNK_HEADER_SIZE..WEBRTC_CHUNK_HEADER_SIZE + VIDEO_FRAME_HEADER_SIZE],
            )
        {
            if self.msg_display_hint.len() >= 128 {
                self.msg_display_hint.clear();
            }
            self.msg_display_hint
                .insert(header.message_id, vh.display_id);
            self.last_active_display = Some(vh.display_id);
        }

        let assembled = self.reassembler.push(chunk).map_err(|e| e.to_string())?;
        let dropped_video = self.reassembler.take_dropped_for(WebRtcChannelKind::Video);
        let mut need_idr: Option<u16> = None;

        if dropped_video > 0 {
            let hinted = self
                .msg_display_hint
                .get(&header.message_id)
                .copied()
                .or(self.last_active_display)
                .unwrap_or(0);
            self.locked_displays.insert(hinted, Instant::now());
            need_idr = Some(hinted);
        }

        let Some((kind, full)) = assembled else {
            return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                request_idr_for: need_idr,
            });
        };

        match kind {
            WebRtcChannelKind::AudioDatagram => {
                let pkt = DatagramPacket::decode(&full).map_err(|e| e.to_string())?;
                Ok(VideoChunkFeedOutcome::Datagram(pkt))
            }
            WebRtcChannelKind::Video => {
                self.msg_display_hint.remove(&header.message_id);
                if full.len() < VIDEO_FRAME_HEADER_SIZE {
                    return Err("The reassembled WebRTC video message is shorter than the 28-byte frame header".to_owned());
                }
                let vh = VideoFrameHeader::decode(&full[..VIDEO_FRAME_HEADER_SIZE])
                    .map_err(|e| e.to_string())?;
                let payload = full[VIDEO_FRAME_HEADER_SIZE..].to_vec();
                if payload.len() != vh.payload_len as usize {
                    return Err("The reassembled WebRTC video frame payload length does not match the frame header".to_owned());
                }
                let display_id = vh.display_id;
                self.last_active_display = Some(display_id);
                let is_kf = (vh.flags & FrameFlags::KEY_FRAME) != 0;

                if is_kf {
                    self.locked_displays.remove(&display_id);
                    if need_idr == Some(display_id) {
                        need_idr = None;
                    }
                    self.last_seq_by_display.insert(display_id, vh.frame_seq);
                    return Ok(VideoChunkFeedOutcome::Frame {
                        frame: IncomingVideoFrame {
                            header: vh,
                            payload,
                        },
                        request_idr_for: need_idr,
                    });
                }

                if self.locked_displays.contains_key(&display_id) {
                    return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                        request_idr_for: need_idr.or(Some(display_id)),
                    });
                }

                if let Some(&prev_seq) = self.last_seq_by_display.get(&display_id) {
                    if vh.frame_seq <= prev_seq {
                        return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                            request_idr_for: need_idr,
                        });
                    }
                    if vh.frame_seq > prev_seq.saturating_add(1) {
                        self.locked_displays.insert(display_id, Instant::now());
                        return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                            request_idr_for: Some(display_id),
                        });
                    }
                }
                self.last_seq_by_display.insert(display_id, vh.frame_seq);
                Ok(VideoChunkFeedOutcome::Frame {
                    frame: IncomingVideoFrame {
                        header: vh,
                        payload,
                    },
                    request_idr_for: need_idr,
                })
            }
            _ => Err("nndesk-media received a non-media fragment".to_owned()),
        }
    }
}

/// Aggregates the STUN RTT of real nominated ICE candidate pairs from `str0m::stats::PeerStats`,
/// channel `Ping`/`Pong` microsecond RTT and live UDP byte throughput.
#[derive(Default)]
pub(crate) struct SharedIceStats {
    pub(crate) stats: PeerConnectionStats,
    pub(crate) jitter_ms: f32,
    last_rtt_ms_f32: f32,
    total_udp_tx_bytes: u64,
    total_udp_rx_bytes: u64,
    last_tx_bytes: u64,
    last_rx_bytes: u64,
    last_at: Option<Instant>,
}

impl SharedIceStats {
    /// Records the encrypted packet bytes really sent by the underlying ICE UDP sockets (covering
    /// all DataChannel / SCTP / DTLS traffic).
    pub(crate) fn record_udp_tx(&mut self, bytes: usize) {
        self.total_udp_tx_bytes = self.total_udp_tx_bytes.saturating_add(bytes as u64);
    }

    /// Records the encrypted packet bytes really received by the underlying ICE UDP sockets and
    /// fills in the remote path classification.
    pub(crate) fn record_udp_rx(&mut self, bytes: usize, source: SocketAddr) {
        self.total_udp_rx_bytes = self.total_udp_rx_bytes.saturating_add(bytes as u64);
        if self.stats.path_kind == TransportPathKind::Connecting {
            self.stats.path_kind = classify_ip_path_kind(source.ip());
            self.stats.remote_addr = Some(format_display_ip(source.ip()));
        }
    }

    /// Refreshes the up/down bitrates (kbps) for the current time window, shared by on-demand reads
    /// in `stats_with_jitter()` and timed `PeerStats` refreshes.
    pub(crate) fn refresh_bitrates(&mut self, now: Instant) {
        if let Some(prev_at) = self.last_at {
            let dt = now.saturating_duration_since(prev_at).as_secs_f64();
            if dt >= 0.05 {
                let dtx = self.total_udp_tx_bytes.saturating_sub(self.last_tx_bytes);
                let drx = self.total_udp_rx_bytes.saturating_sub(self.last_rx_bytes);
                self.stats.tx_bitrate_kbps = ((dtx as f64 * 8.0 / 1000.0) / dt).round() as u32;
                self.stats.rx_bitrate_kbps = ((drx as f64 * 8.0 / 1000.0) / dt).round() as u32;
                self.last_tx_bytes = self.total_udp_tx_bytes;
                self.last_rx_bytes = self.total_udp_rx_bytes;
                self.last_at = Some(now);
            }
        } else {
            self.last_tx_bytes = self.total_udp_tx_bytes;
            self.last_rx_bytes = self.total_udp_rx_bytes;
            self.last_at = Some(now);
        }
    }

    /// Absorbs `str0m` `Event::PeerStats` nominated ICE candidate pair statistics: a local `<1ms`
    /// loopback/LAN STUN RTT
    /// is floored to `1ms` when `responses_received > 0`, never overwriting an already measured
    /// `Pong` RTT with `Duration::ZERO`.
    pub(crate) fn observe_peer_stats(
        &mut self,
        ps: &PeerStats,
        fallback_remote: Option<SocketAddr>,
    ) {
        let pair_remote = ps
            .selected_candidate_pair
            .as_ref()
            .map(|p| p.remote.addr)
            .or(fallback_remote);
        if let Some(sa) = pair_remote {
            self.stats.path_kind = classify_ip_path_kind(sa.ip());
            self.stats.remote_addr = Some(format_display_ip(sa.ip()));
        }
        let measured_rtt = ps
            .selected_candidate_pair
            .as_ref()
            .and_then(|p| {
                if p.responses_received > 0 {
                    p.current_round_trip_time
                        .map(|d| d.max(Duration::from_micros(1)))
                } else {
                    p.current_round_trip_time.filter(|d| !d.is_zero())
                }
            })
            .or_else(|| ps.rtt.filter(|d| !d.is_zero()));
        if let Some(rtt) = measured_rtt {
            let rtt_f32 = duration_to_millis_f32(rtt);
            self.jitter_ms = smooth_rtt_jitter_ms(self.jitter_ms, self.last_rtt_ms_f32, rtt_f32);
            self.last_rtt_ms_f32 = rtt_f32;
            self.stats.rtt_ms = duration_to_ceil_millis_u32(rtt).max(1);
        }
        if let Some(loss) = ps.egress_loss_fraction {
            self.stats.packet_loss_pct = (loss * 100.0).clamp(0.0, 100.0);
        }
        self.total_udp_tx_bytes = self.total_udp_tx_bytes.max(ps.peer_bytes_tx);
        self.total_udp_rx_bytes = self.total_udp_rx_bytes.max(ps.peer_bytes_rx);
        self.refresh_bitrates(ps.timestamp);
    }

    /// Absorbs `nndesk-ctrl` DataChannel `Ping`/`Pong` microsecond round-trip samples, refreshing
    /// `stats.rtt_ms` and smoothed jitter live.
    pub(crate) fn observe_ping_rtt(&mut self, rtt_us: u64, fallback_remote: Option<SocketAddr>) {
        let rtt = Duration::from_micros(rtt_us.max(1));
        let rtt_f32 = duration_to_millis_f32(rtt);
        self.jitter_ms = smooth_rtt_jitter_ms(self.jitter_ms, self.last_rtt_ms_f32, rtt_f32);
        self.last_rtt_ms_f32 = rtt_f32;
        self.stats.rtt_ms = duration_to_ceil_millis_u32(rtt).max(1);
        if let Some(sa) = fallback_remote {
            self.stats.path_kind = classify_ip_path_kind(sa.ip());
            if self.stats.remote_addr.is_none() {
                self.stats.remote_addr = Some(format_display_ip(sa.ip()));
            }
        }
        self.refresh_bitrates(Instant::now());
    }
}
