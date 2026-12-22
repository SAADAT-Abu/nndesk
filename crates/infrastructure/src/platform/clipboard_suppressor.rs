//! Clipboard four-layer anti-loopback state machine: a capacity `32` ring of multiple
//! fingerprints + a pixel perceptual hash + a 1000ms empty read protection window + local unchanged dedup.
//!
//! Design points (adopting `recentHashes` and `computeCanonicalImagePixelHash` from OpenUU's
//! `ClipboardSyncManager`):
//! - **multiple fingerprints**: text has only one canonical BLAKE3; images carry a "decoded RGBA
//!   canonical digest", a "raw encoded byte digest" and
//!   a "`64x64` premultiplied sRGB RGBA per-channel `& 0xF8` pixel perceptual hash", and any one
//!   hit counts as loopback;
//! - **ring**: the last `32` remote writes are all kept (with a TTL), absorbing A->B->C->A
//!   multi-machine relays and delayed re-encode bounces;
//! - **time-limited perceptual hash**: the pixel perceptual hash only takes part in matching within
//!   `CLIPBOARD_PERCEPTUAL_MATCH_WINDOW` after a remote write,
//!   and the first perceptual hit "learns" the exact digest after re-encoding into the same record,
//!   relying on the exact digest to keep suppressing afterwards;
//!   this way it is immune to macOS ColorSync / Win GDI+ / Snipaste re-encode ping-pong, without
//!   wrongly swallowing a "similar new image" the user captures later.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use image::{RgbaImage, imageops::FilterType as ResizeFilter};
use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::clipboard_codec::{canonical_clipboard_digest, decode_png_to_rgba},
};

/// Default loopback suppression protection window (milliseconds) after a remote clipboard write.
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS: u64 = 1_000;
/// Default loopback suppression protection duration (1000ms) after a remote clipboard write.
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW: Duration =
    Duration::from_millis(CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS);
/// Capacity of the multi-fingerprint ring (the last 32 remote writes).
pub const CLIPBOARD_FINGERPRINT_POOL_CAPACITY: usize = 32;
/// Validity of the exact digests of ring history entries: after it, even identical content counts
/// as the user actively copying again.
pub const CLIPBOARD_FINGERPRINT_HISTORY_TTL: Duration = Duration::from_secs(60);
/// Time window in which the pixel perceptual hash takes part in matching: system/screenshot tool
/// re-encoding usually happens within a few hundred milliseconds of the write.
pub const CLIPBOARD_PERCEPTUAL_MATCH_WINDOW: Duration = Duration::from_secs(3);
/// Thumbnail side length of the pixel perceptual hash (`64x64`).
pub const PERCEPTUAL_HASH_SIDE: u32 = 64;
/// Per-channel mask of the pixel perceptual hash: keeps the high 5 bits and erases the low 3 bits
/// (+/-7/255) of color management and resampling error.
pub const PERCEPTUAL_CHANNEL_MASK: u8 = 0xF8;

const PERCEPTUAL_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:perceptual64:v1:";
const RAW_BYTES_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:raw-png:v1:";

/// Decision result of the clipboard read anti-loopback state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardReadDecision {
    SuppressRemoteEcho,
    SuppressUnchangedLocal,
    Emit,
}

/// The set of multiple fingerprints of one piece of clipboard content.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClipboardFingerprintSet {
    /// Exact digests: the first is the canonical content digest (normalized text / decoded image
    /// RGBA), optionally followed by the raw encoded byte digest.
    pub exact: Vec<blake3::Hash>,
    /// Image-only pixel perceptual hash; `None` for text.
    pub perceptual: Option<blake3::Hash>,
}

impl ClipboardFingerprintSet {
    /// Builds from a single canonical digest (compatible with old single-fingerprint callers and
    /// file list digests).
    pub fn from_digest(digest: blake3::Hash) -> Self {
        Self {
            exact: vec![digest],
            perceptual: None,
        }
    }

    /// Returns the first canonical digest, for display through compatibility interfaces such as
    /// `last_suppressed_digest`.
    pub fn primary(&self) -> Option<blake3::Hash> {
        self.exact.first().copied()
    }

    /// Returns whether the exact digests of two fingerprint sets intersect.
    fn exact_intersects(&self, other: &Self) -> bool {
        self.exact.iter().any(|hash| other.exact.contains(hash))
    }

    /// Returns whether the pixel perceptual hashes of two fingerprint sets are the same (not the
    /// same if either is missing).
    fn perceptual_matches(&self, other: &Self) -> bool {
        matches!((self.perceptual, other.perceptual), (Some(a), Some(b)) if a == b)
    }

    /// Merges another set's exact digests into this one (deduplicated), for learning new byte
    /// fingerprints after re-encoding; capped at 8 to prevent unbounded growth.
    fn absorb_exact(&mut self, other: &Self) {
        for hash in &other.exact {
            if self.exact.len() >= 8 {
                break;
            }
            if !self.exact.contains(hash) {
                self.exact.push(*hash);
            }
        }
    }
}

/// Computes the multiple fingerprints of a clipboard payload: text has only the canonical digest;
/// an image is decoded once to get the RGBA canonical digest, raw byte digest and pixel perceptual
/// hash together.
pub fn clipboard_fingerprints(
    payload: &ClipboardPayload,
) -> Result<ClipboardFingerprintSet, InfraError> {
    match payload {
        ClipboardPayload::Text(_) => Ok(ClipboardFingerprintSet::from_digest(
            canonical_clipboard_digest(payload)?,
        )),
        ClipboardPayload::ImagePng(png) => {
            let (width, height, rgba) = decode_png_to_rgba(png)?;
            let canonical = canonical_rgba_digest(width, height, &rgba);
            let mut raw = blake3::Hasher::new();
            raw.update(RAW_BYTES_DIGEST_DOMAIN);
            raw.update(png);
            Ok(ClipboardFingerprintSet {
                exact: vec![canonical, raw.finalize()],
                perceptual: Some(perceptual_image_hash(width, height, &rgba)?),
            })
        }
    }
}

/// RGBA canonical digest exactly matching `canonical_clipboard_digest`, reusing already decoded
/// pixels to avoid decoding twice.
fn canonical_rgba_digest(width: u32, height: u32, rgba: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk:clipboard:rgba:v1:");
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(rgba);
    hasher.finalize()
}

/// Computes the `64x64` premultiplied sRGB RGBA per-channel `& 0xF8` pixel perceptual hash (with
/// the original width and height attached).
///
/// Trade-off: alpha is premultiplied first so fully transparent pixels become zero (GDI+ zeroes the
/// color of transparent pixels, while macOS keeps it),
/// then it is downscaled with a triangle filter and the low 3 bits masked, so PNG<->TIFF<->DIB
/// round trips and +/-7/255 color management errors get the same digest;
/// the original width and height are included in the digest, so solid color images of different
/// sizes are not confused.
pub fn perceptual_image_hash(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<blake3::Hash, InfraError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| InfraError::Clipboard {
            reason: "Perceptual hash image size calculation overflowed".to_owned(),
        })?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(InfraError::Clipboard {
            reason: format!(
                "Invalid perceptual hash RGBA buffer: {width}x{height} expected {expected} bytes, actual {} bytes",
                rgba.len()
            ),
        });
    }
    let mut premultiplied = rgba.to_vec();
    let (chunks, _) = premultiplied.as_chunks_mut::<4>();
    for px in chunks {
        let alpha = u16::from(px[3]);
        for channel in &mut px[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
    let image =
        RgbaImage::from_raw(width, height, premultiplied).ok_or_else(|| InfraError::Clipboard {
            reason: "Failed to build the perceptual hash RGBA image matrix".to_owned(),
        })?;
    let thumb = image::imageops::resize(
        &image,
        PERCEPTUAL_HASH_SIDE,
        PERCEPTUAL_HASH_SIDE,
        ResizeFilter::Triangle,
    );
    let mut masked = thumb.into_raw();
    for byte in &mut masked {
        *byte &= PERCEPTUAL_CHANNEL_MASK;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(PERCEPTUAL_DIGEST_DOMAIN);
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(&masked);
    Ok(hasher.finalize())
}

#[derive(Clone, Debug)]
struct RemoteWriteRecord {
    fingerprints: ClipboardFingerprintSet,
    written_at: Instant,
}

impl RemoteWriteRecord {
    /// Returns whether a read fingerprint is loopback of this remote write: an exact digest hit
    /// within the TTL (or as the current active entry),
    /// or a pixel perceptual hash hit within the perceptual window; a perceptual hit learns the new
    /// exact digest.
    fn matches_and_learn(
        &mut self,
        read: &ClipboardFingerprintSet,
        now: Instant,
        ignore_ttl: bool,
    ) -> bool {
        let age = now.saturating_duration_since(self.written_at);
        if (ignore_ttl || age < CLIPBOARD_FINGERPRINT_HISTORY_TTL)
            && self.fingerprints.exact_intersects(read)
        {
            return true;
        }
        if age < CLIPBOARD_PERCEPTUAL_MATCH_WINDOW && self.fingerprints.perceptual_matches(read) {
            self.fingerprints.absorb_exact(read);
            return true;
        }
        false
    }
}

/// Pure logic clipboard loopback suppression state machine (a capacity `32` multi-fingerprint
/// ring + a ring of the last `16` virtual file mount sequence numbers).
#[derive(Clone, Debug)]
pub struct ClipboardLoopSuppressor {
    suppression_window: Duration,
    /// The most recent remote write currently in effect (armed): suppressed indefinitely until
    /// different content appears locally.
    armed: Option<RemoteWriteRecord>,
    /// History ring of the last 32 remote writes (including a copy of the current active entry).
    history: VecDeque<RemoteWriteRecord>,
    /// System sequence numbers from the last 16 local mounts of remote virtual file clipboards,
    /// preventing bidirectional file polling loopback.
    virtual_offer_sequences: VecDeque<u64>,
    /// The last local observation of the text/image channel (can be cleared by non-payload
    /// formats).
    last_observed_local: Option<ClipboardFingerprintSet>,
    /// The last local observation digest of the file list channel: physically isolated from the
    /// text/image slot,
    /// so `on_non_payload_format()` triggered by a text read during a local `CF_HDROP` copy never
    /// clears it, fixing at the root an endless resend storm every beat.
    last_observed_local_files: Option<blake3::Hash>,
}

impl Default for ClipboardLoopSuppressor {
    /// Builds the four-layer anti-loopback state machine with the default `1000ms` empty read
    /// protection window.
    fn default() -> Self {
        Self::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW)
    }
}

impl ClipboardLoopSuppressor {
    /// Builds the anti-loopback state machine with the given empty read protection window.
    pub fn new(suppression_window: Duration) -> Self {
        Self {
            suppression_window,
            armed: None,
            history: VecDeque::with_capacity(CLIPBOARD_FINGERPRINT_POOL_CAPACITY),
            virtual_offer_sequences: VecDeque::with_capacity(16),
            last_observed_local: None,
            last_observed_local_files: None,
        }
    }

    /// Registers the system sequence number after a local mount or withdrawal of a remote virtual
    /// file clipboard (keeping the last 16, strictly preventing a C<->H ping-pong storm).
    pub fn record_virtual_offer_sequence(&mut self, seq: u64) {
        if seq == 0 {
            return;
        }
        if self.virtual_offer_sequences.len() >= 16 {
            let _ = self.virtual_offer_sequences.pop_front();
        }
        if !self.virtual_offer_sequences.contains(&seq) {
            self.virtual_offer_sequences.push_back(seq);
        }
    }

    /// Returns whether the current system clipboard sequence number was produced by this machine's
    /// own virtual file supply mount.
    pub fn is_virtual_offer_sequence(&self, seq: Option<u64>) -> bool {
        seq.is_some_and(|s| s != 0 && self.virtual_offer_sequences.contains(&s))
    }

    /// Registers a successful remote file list write: pushes it into the anti-loopback pool and
    /// marks the file channel's local observation in sync.
    pub fn record_remote_file_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.record_remote_write(digest, now);
        self.last_observed_local_files = Some(digest);
    }

    /// Registers the single fingerprint of a successful remote clipboard write (old compatible
    /// interface, used where there is no perceptual hash such as file lists).
    pub fn record_remote_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.record_remote_write_set(ClipboardFingerprintSet::from_digest(digest), now);
    }

    /// Registers the multiple fingerprints of a successful remote clipboard write: sets it as the
    /// current active entry and pushes it into the ring, evicting the oldest at 32.
    pub fn record_remote_write_set(&mut self, fingerprints: ClipboardFingerprintSet, now: Instant) {
        let record = RemoteWriteRecord {
            fingerprints: fingerprints.clone(),
            written_at: now,
        };
        if self.history.len() >= CLIPBOARD_FINGERPRINT_POOL_CAPACITY {
            let _ = self.history.pop_front();
        }
        self.history.push_back(record.clone());
        self.armed = Some(record);
        self.last_observed_local = Some(fingerprints);
    }

    /// Returns whether the given time `now` is still within the empty read protection window after
    /// the most recent remote write.
    pub fn is_within_suppression_window(&self, now: Instant) -> bool {
        self.armed.as_ref().is_some_and(|record| {
            now.saturating_duration_since(record.written_at) < self.suppression_window
        })
    }

    /// Returns the canonical fingerprint of the remote write currently in effect.
    pub fn last_suppressed_digest(&self) -> Option<blake3::Hash> {
        self.armed
            .as_ref()
            .and_then(|record| record.fingerprints.primary())
    }

    /// Returns the number of entries currently kept in the ring (for diagnostics and tests).
    pub fn fingerprint_pool_len(&self) -> usize {
        self.history.len()
    }

    /// Handles an empty clipboard read: within the protection window all state is kept against
    /// X11/Wayland transient empty read jitter;
    /// outside the window the clipboard is treated as really cleared, clearing the active entry,
    /// the ring and local dedup, after which any content is a new user action.
    pub fn on_empty_read(&mut self, now: Instant) {
        if self.is_within_suppression_window(now) {
            return;
        }
        self.armed = None;
        self.history.clear();
        self.last_observed_local = None;
        self.last_observed_local_files = None;
    }

    /// Handles custom non-text/non-image formats (such as virtual files mounted by
    /// `OleSetClipboard`, `CF_HDROP` or private formats of Excel/graphics apps):
    /// only clears the last local observation of the text/image channel, **strictly keeping the
    /// file list observation slot, the capacity-32 remote anti-loopback history fingerprint pool
    /// and the current suppression state**.
    pub fn on_non_payload_format(&mut self) {
        self.last_observed_local = None;
    }

    /// When the clipboard no longer contains a file list the file channel observation slot is
    /// cleared, so the user copying the same files again later is still reported as a new action.
    pub fn on_file_list_absent(&mut self) {
        self.last_observed_local_files = None;
    }

    /// Evaluates the canonical digest of a file list read: first matching remote loopback, then
    /// deduplicating against the separate file channel observation slot.
    pub fn evaluate_file_list_read(
        &mut self,
        digest: blake3::Hash,
        now: Instant,
    ) -> ClipboardReadDecision {
        self.evaluate_file_list_read_since(digest, false, now)
    }

    /// File list evaluation with sequence number semantics: `sequence_changed == true` means the OS
    /// has confirmed a new clipboard generation the consumer has not seen,
    /// which must be let through (still blocking remote loopback), otherwise the second consumer
    /// (Desktop / RemoteApp) would forever miss the same Explorer copy
    /// because the first consumer consumed the shared file dedup slot.
    pub fn evaluate_file_list_read_since(
        &mut self,
        digest: blake3::Hash,
        sequence_changed: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if self.matches_remote_echo(&ClipboardFingerprintSet::from_digest(digest), now) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }
        self.armed = None;
        if !sequence_changed && self.last_observed_local_files == Some(digest) {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local_files = Some(digest);
        ClipboardReadDecision::Emit
    }

    /// Returns whether a read result hits the current active entry (exact, unlimited in time) or
    /// any ring entry (exact within the TTL / perceptual within the window).
    fn matches_remote_echo(&mut self, read: &ClipboardFingerprintSet, now: Instant) -> bool {
        if let Some(armed) = self.armed.as_mut()
            && armed.matches_and_learn(read, now, true)
        {
            return true;
        }
        self.history
            .iter_mut()
            .rev()
            .any(|record| record.matches_and_learn(read, now, false))
    }

    /// Evaluates a single canonical fingerprint read (old compatible interface).
    pub fn evaluate_read(
        &mut self,
        digest: blake3::Hash,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        self.evaluate_read_set(
            &ClipboardFingerprintSet::from_digest(digest),
            deduplicate_local,
            now,
        )
    }

    /// Evaluates whether a set of multiple fingerprints read should be suppressed or let through:
    /// 1. hitting the current active entry (exact digest unlimited in time / perceptual hash within
    ///    the window) -> loopback;
    /// 2. hitting any ring entry (exact digest within the TTL / perceptual hash within the window)
    ///    -> loopback;
    /// 3. otherwise it is new local content: the active entry is lifted; if local dedup is on and
    ///    it matches the last observation -> unchanged;
    /// 4. everything else is let through and recorded as the latest local observation.
    pub fn evaluate_read_set(
        &mut self,
        read: &ClipboardFingerprintSet,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if read.exact.is_empty() && read.perceptual.is_none() {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        if self.matches_remote_echo(read, now) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }
        self.armed = None;
        if deduplicate_local
            && self
                .last_observed_local
                .as_ref()
                .is_some_and(|last| last.exact_intersects(read))
        {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local = Some(read.clone());
        ClipboardReadDecision::Emit
    }
}
