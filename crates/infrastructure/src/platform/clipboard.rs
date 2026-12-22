//! Bidirectional clipboard sync adapter (persistent single-thread `arboard` + `>4MiB` large image
//! compression/chunking + `CF_HDROP` file lists + four-layer anti-loopback).
//!
//! Root-cause design points:
//! - **a dedicated long-lived single thread holds the only `arboard::Clipboard` instance** (see
//!   `clipboard_worker`): fixing at the root Linux X11/Wayland
//!   losing content right after writes and cross-thread conflicts;
//! - **four-layer anti-loopback** (see `clipboard_suppressor`): an OS sequence number fast path + a
//!   capacity-32 ring of multiple fingerprints + a pixel perceptual hash +
//!   a 1000ms empty read protection window, immune to ColorSync / GDI+ / Snipaste re-encode
//!   ping-pong;
//! - **privacy exemption** (see `clipboard_privacy`): password manager markers are probed both
//!   before and after reading, and a hit is skipped, never leaked;
//! - **pre-paste sync**: `sync_before_paste` does an O(1) sequence number quick check + an
//!   incremental read with a `<=80ms` micro timeout, never blocking the keypress on timeout.
//!
//! @author kongweiguang

#[path = "clipboard_arboard.rs"]
mod clipboard_arboard;

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub use clipboard_arboard::ArboardClipboardBackend;
use nndesk_application::{
    AppError,
    ports::system::{ClipboardPayload, ClipboardPort},
};
use tokio::task;

use crate::error::InfraError;
pub use crate::platform::{
    clipboard_codec::{
        CLIPBOARD_CONTROL_FRAME_OVERHEAD_BYTES, ClipboardChunkAssembler, ClipboardImageChunk,
        DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES, MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES,
        MAX_CLIPBOARD_PAYLOAD_BYTES, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
        canonical_clipboard_digest, clipboard_payload_fits_control_frame, decode_png_to_rgba,
        encode_rgba_to_png, encode_rgba_to_png_fitting_budget, normalize_clipboard_line_endings,
        normalize_clipboard_payload, split_clipboard_image_chunks,
    },
    clipboard_files::{
        ClipboardBackend, MemoryClipboardBackend, SingleThreadClipboardDriver,
        canonical_file_list_digest, decode_file_uri_list, encode_file_uri_list,
        read_system_clipboard_files, write_system_clipboard_files,
    },
    clipboard_privacy::{
        CLIPBOARD_PRIVACY_MARKER_FORMATS, PRE_PASTE_SYNC_BUDGET, clipboard_changed_since,
        contains_privacy_marker, is_privacy_marker_format, system_clipboard_change_sequence,
        system_clipboard_has_any_format, system_clipboard_privacy_marked,
    },
    clipboard_suppressor::{
        CLIPBOARD_FINGERPRINT_HISTORY_TTL, CLIPBOARD_FINGERPRINT_POOL_CAPACITY,
        CLIPBOARD_LOOP_SUPPRESSION_WINDOW, CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS,
        CLIPBOARD_PERCEPTUAL_MATCH_WINDOW, ClipboardFingerprintSet, ClipboardLoopSuppressor,
        ClipboardReadDecision, PERCEPTUAL_CHANNEL_MASK, PERCEPTUAL_HASH_SIDE,
        clipboard_fingerprints, perceptual_image_hash,
    },
    clipboard_worker::PersistentClipboardWorkerBackend,
    virtual_file_source::{is_own_virtual_clipboard_sequence, record_virtual_clipboard_sequence},
    win_virtual_file_drop::system_clipboard_has_virtual_origin_marker,
};

/// Process-wide clipboard write fence: each clipboard writer holds a unique token, and after it
/// retires its queued but not yet executed blocking writes must give up.
///
/// Design: `arboard` writes run on a `spawn_blocking` thread, and cancelling the async Future
/// cannot interrupt a blocking call already running;
/// only rechecking against a process-wide token fence right before actually touching the OS
/// clipboard guarantees a cancelled session cannot overwrite
/// clipboard content a new session just wrote, without hurting other coexisting active sessions.
static NEXT_CLIPBOARD_WRITE_TOKEN: AtomicU64 = AtomicU64::new(1);
static RETIRED_CLIPBOARD_WRITE_TOKENS: OnceLock<Mutex<VecDeque<u64>>> = OnceLock::new();
/// Cap of the retired token ring: it only needs to cover a few times the current number of
/// concurrent sessions, avoiding unbounded growth.
const RETIRED_WRITE_TOKEN_MEMORY: usize = 256;

/// Requests a unique clipboard write token for a single session's write lifecycle.
pub fn acquire_clipboard_write_token() -> u64 {
    NEXT_CLIPBOARD_WRITE_TOKEN.fetch_add(1, Ordering::AcqRel)
}

/// Write token guard: holds a unique token and retires it automatically on Drop.
///
/// Design: when the write task is `abort()`ed no cleanup code runs, and only RAII can retire the
/// token when the Future is dropped,
/// so a queued but not yet executed `spawn_blocking` write gives up before actually touching the OS
/// clipboard.
#[derive(Debug)]
pub struct ClipboardWriteToken(u64);

impl ClipboardWriteToken {
    /// Takes a unique write token.
    pub fn acquire() -> Self {
        Self(acquire_clipboard_write_token())
    }

    /// Returns the token number, for rechecking before a blocking write.
    pub fn id(&self) -> u64 {
        self.0
    }
}

impl Drop for ClipboardWriteToken {
    /// The token is always retired when the task ends or is aborted.
    fn drop(&mut self) {
        retire_clipboard_write_token(self.0);
    }
}

/// Retires the given token: after this, blocking writes of that token queued but not yet written
/// must not touch the OS clipboard.
pub fn retire_clipboard_write_token(token: u64) {
    let retired = RETIRED_CLIPBOARD_WRITE_TOKENS.get_or_init(|| Mutex::new(VecDeque::new()));
    let mut retired = retired.lock().unwrap_or_else(|error| error.into_inner());
    if retired.len() >= RETIRED_WRITE_TOKEN_MEMORY {
        retired.pop_front();
    }
    retired.push_back(token);
}

/// Returns whether a write token is still valid; late blocking writes of a retired token must give
/// up, so they do not overwrite a new session's clipboard.
pub fn clipboard_write_token_is_active(token: u64) -> bool {
    RETIRED_CLIPBOARD_WRITE_TOKENS.get().is_none_or(|retired| {
        !retired
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&token)
    })
}

/// Outbound clipboard dedup generation.
///
/// Design: after the remote writes into the local clipboard (A->B), when the user deliberately
/// copies the original content (A) again locally, if the
/// "last sent digest" suppression were still used, the second A would be judged already synced and
/// never reach the peer. Every time the remote overwrites the local
/// clipboard the generation must advance, and the send side may only suppress when the generation
/// is unchanged and the digest is the same.
#[derive(Clone, Debug, Default)]
pub struct ClipboardOutboundGuard {
    generation: Arc<AtomicU64>,
}

impl ClipboardOutboundGuard {
    /// Creates the outbound dedup guard at the initial generation.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of the current generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Invalidates every historical outbound digest after the local clipboard is overwritten by the
    /// remote.
    pub fn invalidate(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// The decision to skip the "last sent digest" suppression should take the generation into
    /// account, so the second `A` of `A -> B -> A` is always resent.
    pub fn is_duplicate(
        &self,
        last_sent: Option<(u64, blake3::Hash)>,
        digest: blake3::Hash,
    ) -> bool {
        last_sent
            .is_some_and(|(generation, sent)| generation == self.generation() && sent == digest)
    }
}

/// `ClipboardPort` implementation with a multi-fingerprint ring, privacy exemption, an OS sequence
/// number fast path, large image compression and file list sync support.
#[derive(Clone)]
pub struct SystemClipboardPort {
    backend: Arc<dyn ClipboardBackend>,
    guard: Arc<Mutex<ClipboardLoopSuppressor>>,
    last_polled_seq: Arc<Mutex<Option<u64>>>,
    /// Sequence number cursor dedicated to file list polling: separate from the text/image cursor,
    /// skipping in O(1) when the sequence is unchanged with zero `OpenClipboard` lock grabs.
    last_polled_files_seq: Arc<Mutex<Option<u64>>>,
}

impl SystemClipboardPort {
    /// Builds it with the real OS clipboard backend.
    pub fn system() -> Self {
        Self::with_backend(Arc::new(ArboardClipboardBackend::new()))
    }

    /// Builds it with an injected custom backend.
    pub fn with_backend(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self {
            backend,
            guard: Arc::new(Mutex::new(ClipboardLoopSuppressor::default())),
            last_polled_seq: Arc::new(Mutex::new(None)),
            last_polled_files_seq: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns the underlying OS clipboard monotonic change sequence number (non-blocking, zero
    /// allocation), for each session to maintain its own cursor.
    pub fn change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// Peeks read-only and without side effects at the underlying system clipboard's current change
    /// sequence number (neither modifying `last_polled_seq` nor touching the anti-loopback lock),
    /// so the UI thread can decide whether the clipboard changed without competing for the cursor
    /// with the background clipboard poll pump.
    pub fn peek_change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// Read-only query of the system clipboard change sequence number most recently recorded by the
    /// background poll pump (no write side effects).
    pub fn peek_last_polled_sequence(&self) -> Option<u64> {
        self.last_polled_seq.lock().ok().and_then(|last| *last)
    }

    /// Registers an external virtual file clipboard write (such as Windows `OleSetClipboard` or
    /// macOS `PasteboardPromise`):
    /// records its own sequence number and advances both the text and file poll cursors, **never
    /// clearing the capacity-32 anti-loopback history fingerprint pool**.
    pub fn note_external_clipboard_write(&self, seq: Option<u64>) {
        let effective = seq.or_else(|| self.backend.change_sequence());
        if let Some(s) = effective {
            record_virtual_clipboard_sequence(s);
            if let Ok(mut guard) = self.lock_guard() {
                guard.record_virtual_offer_sequence(s);
            }
        }
        self.mark_polled(effective);
        self.mark_files_polled(effective);
    }

    /// Non-blocking quick check of whether the system clipboard changed since `last_seen`; returns
    /// `None` when the platform does not support sequence numbers.
    pub fn changed_since(&self, last_seen: Option<u64>) -> Option<bool> {
        clipboard_changed_since(self.backend.change_sequence(), last_seen)
    }

    /// Pre-sync before the controller's `Ctrl+V`/`Cmd+V`: if the sequence number is unchanged it
    /// returns `Ok(None)` directly; otherwise it does one non-incremental read within `budget`
    /// (80ms recommended),
    /// giving up with `Ok(None)` on timeout so the caller lets the keypress through immediately,
    /// never stalling input.
    ///
    /// Design: the local dedup state of `poll_changed()` must not be reused here. When the
    /// background 250ms poll has already observed the same new clipboard through `read()`,
    /// incremental dedup would wrongly judge the pre-sync as "unchanged" and return nothing; if the
    /// background task only sends afterwards,
    /// it lands after the keypress, or after a timeout the caller wrongly records it as synced.
    /// Using a full read that does not consume the shared sequence cursor
    /// gets the current content even under concurrent polling, and a read dropped on timeout does
    /// not pollute later polls.
    pub async fn sync_before_paste(
        &self,
        last_seen: Option<u64>,
        budget: Duration,
    ) -> Result<Option<ClipboardPayload>, AppError> {
        if self.changed_since(last_seen) == Some(false) {
            return Ok(None);
        }
        let port = self.clone();
        let read = task::spawn_blocking(move || port.read_inner(false));
        match tokio::time::timeout(budget, read).await {
            Ok(joined) => joined
                .map_err(|err| {
                    AppError::from(InfraError::TaskJoin {
                        reason: format!("Reading the clipboard before paste: {err}"),
                    })
                })?
                .map_err(AppError::from),
            Err(_elapsed) => Ok(None),
        }
    }

    /// Incremental read for timed polling: when the sequence number has not changed since the last
    /// poll/write it returns `Ok(None)` in O(1),
    /// avoiding waking `spawn_blocking`, `arboard` and PNG coding repeatedly on the 250ms period.
    pub async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        if let Some(seq) = self.backend.change_sequence()
            && self
                .last_polled_seq
                .lock()
                .ok()
                .is_some_and(|last| *last == Some(seq))
        {
            return Ok(None);
        }
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(true))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Polling clipboard changes: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// Reads the local file list in the clipboard (separate sequence number fast path + skipping
    /// virtual file source markers + privacy exemption + anti-loopback + separate file slot dedup).
    ///
    /// Design: the file channel and the text/image channel each keep their own sequence cursor and
    /// dedup slot, so alternating calls within the same poll period to
    /// `poll_changed_files()` / `poll_changed()` / `read()` do not erase each other's observation
    /// state; the system clipboard lock is not touched when the sequence is unchanged.
    /// The sequence is reread under the lock and confirmed to be the same generation after reading,
    /// preventing concurrent cursor regression or a generation change mid-read; without sequence
    /// numbers it keeps deduplicating by content.
    /// On read failure (such as another process temporarily holding the clipboard) the cursor is
    /// not advanced, so the next beat retries automatically.
    pub fn poll_changed_files(&self) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let mut cursor = self
            .last_polled_files_seq
            .lock()
            .ok()
            .and_then(|last| *last);
        let files = self.poll_changed_files_since(&mut cursor)?;
        if let Ok(mut last) = self.last_polled_files_seq.lock() {
            *last = cursor;
        }
        Ok(files)
    }

    /// Incremental file list read for a single consumer: each caller holds its own cursor, so when
    /// Desktop and RemoteApp poll the same
    /// `SystemClipboardPort` concurrently they do not swallow each other's Explorer file copies.
    ///
    /// Design constraint: a single shared file cursor would let the session that arrives first
    /// consume the sequence number, and the other session would never see this copy,
    /// while they each maintain their own virtual clipboard mounts, so cursors must be isolated per
    /// consumer.
    pub fn poll_changed_files_since(
        &self,
        cursor: &mut Option<u64>,
    ) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let cur_seq = self.backend.change_sequence();
        if let Some(seq) = cur_seq
            && *cursor == Some(seq)
        {
            return Ok(None);
        }
        let mut state = self.lock_guard()?;
        let cur_seq = self.backend.change_sequence();
        let previous_seq = *cursor;
        if cur_seq.is_some() && cur_seq == previous_seq {
            return Ok(None);
        }
        if self.backend.is_virtual_clipboard_origin()
            || cur_seq.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(cur_seq)
        {
            if self.backend.change_sequence() != cur_seq {
                return Ok(None);
            }
            state.on_non_payload_format();
            *cursor = cur_seq;
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            if self.backend.change_sequence() == cur_seq {
                *cursor = cur_seq;
            }
            return Ok(None);
        }
        let now = Instant::now();
        let files = self.backend.read_files_raw()?;
        if self.backend.is_privacy_marked()
            || self.backend.is_virtual_clipboard_origin()
            || self.backend.change_sequence() != cur_seq
        {
            return Ok(None);
        }
        *cursor = cur_seq;
        if files.is_empty() {
            state.on_file_list_absent();
            return Ok(None);
        }
        let digest = canonical_file_list_digest(&files)?;
        if cur_seq.is_some() && previous_seq.is_some() && cur_seq != previous_seq {
            state.on_file_list_absent();
        }
        // A sequence number exists and the generation really changed since this consumer's cursor
        // -> it must be a new generation copy, and must not be swallowed by the shared dedup slot.
        let sequence_changed = cur_seq.is_some() && cur_seq != previous_seq;
        match state.evaluate_file_list_read_since(digest, sequence_changed, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(files)),
        }
    }

    /// Writes the clipboard file path list synced from the remote into the system clipboard,
    /// registering the anti-loopback fingerprint and advancing the file poll cursor.
    pub fn write_files(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        let digest = canonical_file_list_digest(paths)?;
        let mut state = self.lock_guard()?;
        self.backend.write_files_raw(paths)?;
        state.record_remote_file_write(digest, Instant::now());
        self.mark_files_polled(self.backend.change_sequence());
        Ok(())
    }

    /// Returns the canonical `blake3` digest of the most recent remote write currently in effect.
    pub fn last_suppressed_digest(&self) -> Result<Option<blake3::Hash>, InfraError> {
        Ok(self.lock_guard()?.last_suppressed_digest())
    }

    /// Takes the anti-loopback state lock; on poisoning it reports an error explicitly instead of
    /// recovering silently, so loopback is not allowed through in an inconsistent state.
    fn lock_guard(&self) -> Result<MutexGuard<'_, ClipboardLoopSuppressor>, InfraError> {
        self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "The clipboard anti-loop state lock is poisoned".to_owned(),
        })
    }

    /// Records the OS sequence number cursor consumed this round.
    fn mark_polled(&self, seq: Option<u64>) {
        if let Some(seq) = seq
            && let Ok(mut last) = self.last_polled_seq.lock()
        {
            *last = Some(seq);
        }
    }

    /// Records the OS sequence number cursor the file list channel consumed this round (independent
    /// of the text/image cursor).
    fn mark_files_polled(&self, seq: Option<u64>) {
        if let Some(seq) = seq
            && let Ok(mut last) = self.last_polled_files_seq.lock()
        {
            *last = Some(seq);
        }
    }

    /// Read core: sequence number fast path -> privacy probe -> read -> second privacy probe
    /// (squeezing the race) -> multi-fingerprint anti-loopback decision.
    fn read_inner(&self, deduplicate_local: bool) -> Result<Option<ClipboardPayload>, InfraError> {
        let mut state = self.lock_guard()?;
        let seq_before = if deduplicate_local {
            let seq = self.backend.change_sequence();
            if let Some(current) = seq
                && self
                    .last_polled_seq
                    .lock()
                    .ok()
                    .is_some_and(|last| *last == Some(current))
            {
                return Ok(None);
            }
            seq
        } else {
            None
        };
        if self.backend.is_virtual_clipboard_origin()
            || seq_before.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(seq_before)
        {
            state.on_non_payload_format();
            self.mark_polled(seq_before);
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            self.mark_polled(seq_before);
            return Ok(None);
        }
        let now = Instant::now();
        let Some(raw_payload) = self.backend.read_raw()? else {
            if self.backend.has_non_empty_non_payload_format() {
                state.on_non_payload_format();
            } else {
                state.on_empty_read(now);
            }
            self.mark_polled(seq_before);
            return Ok(None);
        };
        // If a password manager happens to write secret content between the read and the first
        // probe, the second probe catches it; better to drop once than to leak.
        if self.backend.is_virtual_clipboard_origin()
            || seq_before.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(seq_before)
        {
            state.on_non_payload_format();
            self.mark_polled(seq_before);
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            self.mark_polled(seq_before);
            return Ok(None);
        }
        let payload = normalize_clipboard_payload(raw_payload);
        let fingerprints = clipboard_fingerprints(&payload)?;
        self.mark_polled(seq_before);
        match state.evaluate_read_set(&fingerprints, deduplicate_local, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(payload)),
        }
    }

    /// Write core: validates and computes the multiple fingerprints first (a corrupt PNG is caught
    /// before writing), and after a successful write registers it in the ring and advances the
    /// sequence cursor.
    fn write_inner(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let normalized = normalize_clipboard_payload(payload.clone());
        let fingerprints = clipboard_fingerprints(&normalized)?;
        let mut state = self.lock_guard()?;
        self.backend.write_raw(&normalized)?;
        state.record_remote_write_set(fingerprints, Instant::now());
        self.mark_polled(self.backend.change_sequence());
        Ok(())
    }

    /// Writes under the given write token fence: the token is rechecked right before touching the
    /// OS clipboard, and late blocking writes of a retired session give up directly.
    ///
    /// Returning `false` means this write was skipped because the session retired, letting the
    /// caller tell "superseded" apart from a write failure.
    pub async fn write_fenced(
        &self,
        payload: &ClipboardPayload,
        token: u64,
    ) -> Result<bool, AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || {
            if !clipboard_write_token_is_active(token) {
                return Ok(false);
            }
            port.write_inner(&payload).map(|()| true)
        })
        .await
        .map_err(|err| {
            AppError::from(InfraError::TaskJoin {
                reason: format!("Writing the system clipboard: {err}"),
            })
        })?
        .map_err(AppError::from)
    }
}

#[async_trait::async_trait]
impl ClipboardPort for SystemClipboardPort {
    /// Non-blocking query of the current system clipboard change sequence number.
    fn change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// Runs one full anti-loopback/privacy exempt system clipboard read asynchronously.
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(false))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Reading the system clipboard: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// Runs one incremental clipboard read for timed polling asynchronously.
    async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        Self::poll_changed(self).await
    }

    /// Asynchronously writes the remote clipboard payload into the local system clipboard and
    /// registers it in the anti-loopback multi-fingerprint pool.
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || port.write_inner(&payload))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Writing the system clipboard: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// Write with the write token fence enabled: blocking writes of a retired session do not
    /// overwrite a new session's clipboard.
    async fn write_fenced(&self, payload: &ClipboardPayload, token: u64) -> Result<bool, AppError> {
        Self::write_fenced(self, payload, token).await
    }
}
