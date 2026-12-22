//! Pure functions for safe WebRTC DataChannel chunking and reassembly: a 9-byte chunk header and at
//! most 15 KiB total per chunk.
//!
//! Design: browser SCTP has poor cross-implementation compatibility for single messages above about
//! 16 KiB (Chromium/Firefox/str0m limits differ),
//! so everything is cut into chunks within 15 KiB; on the `ordered:false, maxRetransmits:0` video
//! channel chunks may arrive out of order or be lost,
//! so the reassembler assembles each `(kind, message_id)` independently, evicts older incomplete
//! messages of the same kind once a newer one completes, and counts lost chunks so upper layers can
//! request an IDR to recover.
//!
//! Chunk header (big-endian): `kind:u8 | message_id:u32 | index:u16 | total:u16`.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use crate::{
    bulk::{BulkChannelKind, BulkFrame, decode_bulk_frame, encode_bulk_frame},
    error::ProtocolError,
    frame::{MAX_VIDEO_PAYLOAD_BYTES, VIDEO_FRAME_HEADER_SIZE},
};

/// Fixed label of the WebRTC reliable ordered control DataChannel (carries `encode_control_frame`).
pub const WEBRTC_DC_CTRL: &str = "nndesk-ctrl";
/// Fixed label of the WebRTC reliable ordered bulk stream DataChannel (carries the 5B substream
/// prefix + `encode_bulk_frame`).
pub const WEBRTC_DC_BULK: &str = "nndesk-bulk";
/// Fixed label of the WebRTC low-latency partially reliable media DataChannel (`ordered:false,
/// maxRetransmits:0`).
pub const WEBRTC_DC_MEDIA: &str = "nndesk-media";
/// Fixed byte size of the `nndesk-bulk` substream multiplexing prefix (`1B BulkChannelKind + 4B BE
/// stream_id`).
pub const WEBRTC_BULK_MUX_PREFIX_SIZE: usize = 5;

/// Fixed chunk header length (9 bytes).
pub const WEBRTC_CHUNK_HEADER_SIZE: usize = 9;
/// Maximum bytes of a single DataChannel message, header included (15 KiB).
pub const WEBRTC_MAX_CHUNK_BYTES: usize = 15 * 1024;
/// Maximum payload bytes a single chunk can carry.
pub const WEBRTC_MAX_CHUNK_PAYLOAD: usize = WEBRTC_MAX_CHUNK_BYTES - WEBRTC_CHUNK_HEADER_SIZE;
/// Maximum bytes of a single logical message (covers a 32 MiB video frame + the 28-byte frame
/// header).
pub const WEBRTC_MAX_MESSAGE_BYTES: usize =
    MAX_VIDEO_PAYLOAD_BYTES as usize + VIDEO_FRAME_HEADER_SIZE;
/// Maximum number of chunks one logical message may be split into (`ceil(WEBRTC_MAX_MESSAGE_BYTES /
/// WEBRTC_MAX_CHUNK_PAYLOAD) = 2186`),
/// preventing a forged `total = 65535` from triggering an amplification attack that preallocates
/// 65535 empty slots per message.
pub const WEBRTC_MAX_CHUNKS_PER_MESSAGE: u16 =
    WEBRTC_MAX_MESSAGE_BYTES.div_ceil(WEBRTC_MAX_CHUNK_PAYLOAD) as u16;
/// Default cap on incomplete messages pending at once in the reassembler.
pub const WEBRTC_DEFAULT_MAX_PENDING_MESSAGES: usize = 64;
/// Default cap on total pending bytes in the reassembler (64 MiB), so a malicious peer cannot
/// exhaust memory by only sending first chunks.
pub const WEBRTC_DEFAULT_MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// Logical message type carried on the DataChannel (first byte of the chunk header).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum WebRtcChannelKind {
    /// `nndesk-ctrl`: raw bytes from `encode_control_frame`.
    Control = 0x00,
    /// `nndesk-media`: 28-byte `VideoFrameHeader` + video payload.
    Video = 0x01,
    /// `nndesk-media`: raw `DatagramPacket` bytes (audio and so on).
    AudioDatagram = 0x02,
    /// `nndesk-bulk`: bulk stream frame.
    Bulk = 0x03,
}

impl WebRtcChannelKind {
    /// Parses the message type from the first byte of the chunk header; unknown values return
    /// `InvalidTag`.
    pub fn from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            0x00 => Ok(Self::Control),
            0x01 => Ok(Self::Video),
            0x02 => Ok(Self::AudioDatagram),
            0x03 => Ok(Self::Bulk),
            other => Err(ProtocolError::InvalidTag {
                kind: "webrtc_chunk_kind",
                tag: other,
            }),
        }
    }
}

/// The parsed 9-byte chunk header.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WebRtcChunkHeader {
    pub kind: WebRtcChannelKind,
    pub message_id: u32,
    pub index: u16,
    pub total: u16,
}

impl WebRtcChunkHeader {
    /// Encodes as a 9-byte big-endian chunk header.
    pub fn encode(&self) -> [u8; WEBRTC_CHUNK_HEADER_SIZE] {
        let mut out = [0_u8; WEBRTC_CHUNK_HEADER_SIZE];
        out[0] = self.kind as u8;
        out[1..5].copy_from_slice(&self.message_id.to_be_bytes());
        out[5..7].copy_from_slice(&self.index.to_be_bytes());
        out[7..9].copy_from_slice(&self.total.to_be_bytes());
        out
    }

    /// Parses the chunk header from chunk bytes and validates `total >= 1` and `index < total`.
    pub fn decode(chunk: &[u8]) -> Result<Self, ProtocolError> {
        if chunk.len() < WEBRTC_CHUNK_HEADER_SIZE {
            return Err(ProtocolError::BufferTooShort {
                expected: WEBRTC_CHUNK_HEADER_SIZE,
                actual: chunk.len(),
            });
        }
        let header = Self {
            kind: WebRtcChannelKind::from_u8(chunk[0])?,
            message_id: u32::from_be_bytes([chunk[1], chunk[2], chunk[3], chunk[4]]),
            index: u16::from_be_bytes([chunk[5], chunk[6]]),
            total: u16::from_be_bytes([chunk[7], chunk[8]]),
        };
        if header.total == 0
            || header.total > WEBRTC_MAX_CHUNKS_PER_MESSAGE
            || header.index >= header.total
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "Invalid WebRTC fragment index or total: index={} total={} (limit {})",
                    header.index, header.total, WEBRTC_MAX_CHUNKS_PER_MESSAGE
                ),
            });
        }
        Ok(header)
    }
}

/// Cuts a logical message into DataChannel chunks of at most 15 KiB (an empty message still yields
/// 1 header-only chunk).
///
/// Constraint: a message above `WEBRTC_MAX_MESSAGE_BYTES` is rejected outright, never producing a
/// chunk sequence that cannot be reassembled.
pub fn split_webrtc_message(
    kind: WebRtcChannelKind,
    message_id: u32,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    if payload.len() > WEBRTC_MAX_MESSAGE_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: WEBRTC_MAX_MESSAGE_BYTES,
            actual: payload.len(),
        });
    }
    let total_chunks = payload.len().div_ceil(WEBRTC_MAX_CHUNK_PAYLOAD).max(1);
    let total = u16::try_from(total_chunks).map_err(|_| ProtocolError::PayloadTooLarge {
        max: usize::from(u16::MAX) * WEBRTC_MAX_CHUNK_PAYLOAD,
        actual: payload.len(),
    })?;
    let mut chunks = Vec::with_capacity(total_chunks);
    for index in 0..total {
        let start = usize::from(index) * WEBRTC_MAX_CHUNK_PAYLOAD;
        let end = (start + WEBRTC_MAX_CHUNK_PAYLOAD).min(payload.len());
        let header = WebRtcChunkHeader {
            kind,
            message_id,
            index,
            total,
        };
        let mut chunk = Vec::with_capacity(WEBRTC_CHUNK_HEADER_SIZE + end - start);
        chunk.extend_from_slice(&header.encode());
        chunk.extend_from_slice(&payload[start..end]);
        chunks.push(chunk);
    }
    Ok(chunks)
}

/// Assembly state of a single incomplete message.
struct PartialMessage {
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    arrival_seq: u64,
}

/// Bounded DataChannel chunk reassembler (one instance per DataChannel or per session).
pub struct WebRtcReassembler {
    pending: BTreeMap<(WebRtcChannelKind, u32), PartialMessage>,
    pending_bytes: usize,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    arrival_counter: u64,
    dropped_messages: u64,
    dropped_by_kind: [u64; 4],
}

impl Default for WebRtcReassembler {
    fn default() -> Self {
        Self::new(
            WEBRTC_DEFAULT_MAX_PENDING_MESSAGES,
            WEBRTC_DEFAULT_MAX_PENDING_BYTES,
        )
    }
}

impl WebRtcReassembler {
    /// Creates a reassembler with custom pending message count and byte caps (each at least 1).
    pub fn new(max_pending_messages: usize, max_pending_bytes: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            pending_bytes: 0,
            max_pending_messages: max_pending_messages.max(1),
            max_pending_bytes: max_pending_bytes.max(WEBRTC_MAX_CHUNK_BYTES),
            arrival_counter: 0,
            dropped_messages: 0,
            dropped_by_kind: [0; 4],
        }
    }

    /// Total incomplete messages dropped so far because of lost chunks, exceeded limits, or
    /// eviction by a newer message.
    pub fn dropped_messages(&self) -> u64 {
        self.dropped_messages
    }

    /// Queries how many incomplete messages were dropped so far for a given channel kind (e.g.
    /// `WebRtcChannelKind::Video`).
    pub fn dropped_for(&self, kind: WebRtcChannelKind) -> u64 {
        self.dropped_by_kind[kind as usize]
    }

    /// Atomically reads and resets the dropped message delta for a channel kind (the video channel
    /// uses it to detect missing chunks, lock P-frames and send `RequestIdr`).
    pub fn take_dropped_for(&mut self, kind: WebRtcChannelKind) -> u64 {
        std::mem::take(&mut self.dropped_by_kind[kind as usize])
    }

    /// Number of incomplete messages currently pending.
    pub fn pending_messages(&self) -> usize {
        self.pending.len()
    }

    /// Total payload bytes used by currently pending incomplete messages (always `<=
    /// max_pending_bytes`).
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Feeds one DataChannel chunk; returns `Some((kind, complete message))` once assembled,
    /// otherwise `None`.
    ///
    /// Constraint: duplicate chunks are ignored idempotently; an inconsistent `total` for the same
    /// message, an oversized chunk, or exceeding the message/pending byte caps returns an error and
    /// drops that message;
    /// before every new chunk is written (including later chunks of an existing `key`), other
    /// oldest incomplete messages are evicted to strictly respect `max_pending_bytes`;
    /// once a message completes, incomplete messages of the same kind with an older `message_id`
    /// (compared with u32 wraparound) are evicted, so an unordered channel never pends forever.
    pub fn push(
        &mut self,
        chunk: &[u8],
    ) -> Result<Option<(WebRtcChannelKind, Vec<u8>)>, ProtocolError> {
        if chunk.len() > WEBRTC_MAX_CHUNK_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: WEBRTC_MAX_CHUNK_BYTES,
                actual: chunk.len(),
            });
        }
        let header = WebRtcChunkHeader::decode(chunk)?;
        let body = &chunk[WEBRTC_CHUNK_HEADER_SIZE..];
        if header.total == 1 {
            self.evict_older_than(header.kind, header.message_id);
            return Ok(Some((header.kind, body.to_vec())));
        }
        let key = (header.kind, header.message_id);
        let is_new = !self.pending.contains_key(&key);
        if is_new {
            if body.len() > self.max_pending_bytes {
                return Err(ProtocolError::PayloadTooLarge {
                    max: self.max_pending_bytes,
                    actual: body.len(),
                });
            }
            self.make_room(body.len(), true, None);
            self.arrival_counter += 1;
            self.pending.insert(
                key,
                PartialMessage {
                    parts: vec![None; usize::from(header.total)],
                    received: 0,
                    bytes: 0,
                    arrival_seq: self.arrival_counter,
                },
            );
        } else {
            let current_bytes = {
                let entry = self.pending.get(&key).expect("existing pending entry");
                if entry.parts.len() != usize::from(header.total) {
                    self.discard(key);
                    return Err(ProtocolError::InvalidPayload {
                        reason: "The fragment total for the same WebRTC message is inconsistent"
                            .to_owned(),
                    });
                }
                if entry.parts[usize::from(header.index)].is_some() {
                    return Ok(None);
                }
                entry.bytes
            };
            let next_bytes = current_bytes.saturating_add(body.len());
            let single_cap = WEBRTC_MAX_MESSAGE_BYTES.min(self.max_pending_bytes);
            if next_bytes > single_cap {
                self.discard(key);
                return Err(ProtocolError::PayloadTooLarge {
                    max: single_cap,
                    actual: next_bytes,
                });
            }
            self.make_room(body.len(), false, Some(key));
        }

        let entry = self
            .pending
            .get_mut(&key)
            .expect("pending entry present after room check");
        entry.parts[usize::from(header.index)] = Some(body.to_vec());
        entry.received += 1;
        entry.bytes += body.len();
        self.pending_bytes += body.len();
        if entry.received < header.total {
            return Ok(None);
        }
        let done = self.pending.remove(&key).expect("completed entry present");
        self.pending_bytes = self.pending_bytes.saturating_sub(done.bytes);
        let mut message = Vec::with_capacity(done.bytes);
        for part in done.parts.into_iter().flatten() {
            message.extend_from_slice(&part);
        }
        self.evict_older_than(header.kind, header.message_id);
        Ok(Some((header.kind, message)))
    }

    /// Clears all pending messages (called when ICE disconnects and falls back to the relay),
    /// counting them as dropped.
    pub fn reset(&mut self) {
        for (kind, _) in self.pending.keys() {
            self.dropped_messages += 1;
            self.dropped_by_kind[*kind as usize] += 1;
        }
        self.pending.clear();
        self.pending_bytes = 0;
    }

    /// Makes room for an incoming chunk: when over the message count or byte cap, evicts the oldest
    /// other incomplete messages in arrival order.
    fn make_room(
        &mut self,
        incoming: usize,
        need_message_slot: bool,
        exclude: Option<(WebRtcChannelKind, u32)>,
    ) {
        while (need_message_slot && self.pending.len() >= self.max_pending_messages)
            || self.pending_bytes.saturating_add(incoming) > self.max_pending_bytes
        {
            let oldest = self
                .pending
                .iter()
                .filter(|(k, _)| Some(**k) != exclude)
                .min_by_key(|(_, partial)| partial.arrival_seq)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => self.discard(key),
                None => break,
            }
        }
    }

    /// Evicts incomplete messages of the same kind whose `message_id` is older than `completed_id`
    /// (u32 wraparound-safe comparison).
    fn evict_older_than(&mut self, kind: WebRtcChannelKind, completed_id: u32) {
        let stale: Vec<(WebRtcChannelKind, u32)> = self
            .pending
            .keys()
            .filter(|(k, id)| {
                *k == kind && *id != completed_id && completed_id.wrapping_sub(*id) < (1 << 31)
            })
            .copied()
            .collect();
        for key in stale {
            self.discard(key);
        }
    }

    /// Drops a single incomplete message, maintaining the byte count and per-kind drop statistics.
    fn discard(&mut self, key: (WebRtcChannelKind, u32)) {
        if let Some(partial) = self.pending.remove(&key) {
            self.pending_bytes = self.pending_bytes.saturating_sub(partial.bytes);
            self.dropped_messages += 1;
            self.dropped_by_kind[key.0 as usize] += 1;
        }
    }
}

/// Encodes an `nndesk-bulk` multi-substream frame: `[1B BulkChannelKind][4B BE stream_id]` +
/// `encode_bulk_frame`.
///
/// Design: a WebRTC DataChannel lacks QUIC's native ability to open arbitrary bi-streams, so a
/// 5-byte header multiplexes multiple file/terminal streams;
/// Convention: the browser (offerer) allocates odd `stream_id`s and the host (answerer) even ones,
/// so stream numbers opened by both ends never collide.
pub fn encode_webrtc_bulk_mux(
    kind: BulkChannelKind,
    stream_id: u32,
    frame: &BulkFrame,
) -> Result<Vec<u8>, ProtocolError> {
    let encoded = encode_bulk_frame(frame)?;
    let mut out = Vec::with_capacity(WEBRTC_BULK_MUX_PREFIX_SIZE + encoded.len());
    out.push(kind as u8);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&encoded);
    Ok(out)
}

/// Decodes an `nndesk-bulk` multi-substream frame, returning `(BulkChannelKind, stream_id,
/// BulkFrame)`.
pub fn decode_webrtc_bulk_mux(
    bytes: &[u8],
) -> Result<(BulkChannelKind, u32, BulkFrame), ProtocolError> {
    if bytes.len() < WEBRTC_BULK_MUX_PREFIX_SIZE {
        return Err(ProtocolError::BufferTooShort {
            expected: WEBRTC_BULK_MUX_PREFIX_SIZE,
            actual: bytes.len(),
        });
    }
    let kind = BulkChannelKind::from_byte(bytes[0])?;
    let stream_id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let frame = decode_bulk_frame(&bytes[WEBRTC_BULK_MUX_PREFIX_SIZE..])?;
    Ok((kind, stream_id, frame))
}
