//! Plane 0 v3 extended capability value types: extension feature bits, remote file offers, mobile
//! window fit parameters, enhanced app catalog,
//! WebRTC signalling types, and the pure `xorshift64` deterministic incompressible padding function
//! for diagnostic speed tests.
//!
//! These types only appear in extension variants appended to the end of `ControlMessage`; once
//! released, their fields likewise must never be added, removed or changed.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{control::ControlMessage, error::ProtocolError};

/// Feature bit: supports the transparent link diagnostic probe `DiagProbeRequest` /
/// `DiagProbeResponse`.
pub const FEAT_DIAG_PROBE: u64 = 1 << 0;
/// Feature bit: supports host copied-file offers `RemoteFilesOffered`.
pub const FEAT_REMOTE_FILE_OFFER: u64 = 1 << 1;
/// Feature bit: supports in-place mobile window fit `MobileViewportFitRequest` /
/// `MobileViewportFitAck`.
pub const FEAT_MOBILE_VIEWPORT_FIT: u64 = 1 << 2;
/// Feature bit: supports the enhanced app catalog `ListAppsCatalogV2` / `AppsCatalogV2`.
pub const FEAT_APPS_CATALOG_V2: u64 = 1 << 3;
/// Feature bit: supports WebRTC P2P upgrade signalling `WebRtcSignal`.
pub const FEAT_WEBRTC_SIGNAL: u64 = 1 << 4;
/// Feature bit: supports bidirectional virtual file/folder tree clipboard offers
/// `ClipboardVirtualFilesOffer` and 8 MiB windowed stream requests `StreamRangeRequest`.
pub const FEAT_BIDIR_VIRTUAL_FILE_TREE: u64 = 1 << 5;
/// Feature bit: both sides can negotiate an out-of-band UDP direct upgrade over the existing
/// control stream.
pub const FEAT_OOB_P2P_UPGRADE: u64 = 1 << 6;
pub const FEAT_STANDALONE_APP: u64 = 1 << 7;
pub const FEAT_APP_ICONS: u64 = 1 << 8;
/// Feature bit: supports a standalone app catalog filtered by the host's single-app launch rules.
pub const FEAT_STANDALONE_APP_CATALOG: u64 = 1 << 9;
/// Feature bit: both sides exchange their current socket NAT observations before committing a
/// coordinated hole-punching plan (Traversal V2).
pub const FEAT_TRAVERSAL_V2: u64 = 1 << 10;
/// Feature bit: standalone apps support soft-pause keepalive and live frame preview; a pause soft
/// hint does not destroy the video stream.
pub const FEAT_STANDALONE_LIVE_PREVIEW: u64 = 1 << 11;
/// Feature bit: system control supports request sequence correlation and returns the applied mode
/// and recovery responsibility.
pub const FEAT_SYSTEM_CONTROL_TRACKED_ACK: u64 = 1 << 12;
/// Standalone app input carries a continuous rebind epoch, so a stale release cannot cross a
/// termination boundary and hit a newly held key.
pub const FEAT_STANDALONE_INPUT_EPOCH: u64 = 1 << 13;
/// Cursor presentation negotiation and per-stream state sync capability; not yet in
/// `KNOWN_FEATURE_BITS`, announced explicitly once the composition root is wired.
pub const FEAT_CURSOR_PRESENTATION: u64 = 1 << 14;
/// All feature bits defined in this version (future bits may only be appended at higher positions).
pub const KNOWN_FEATURE_BITS: u64 = FEAT_DIAG_PROBE
    | FEAT_REMOTE_FILE_OFFER
    | FEAT_MOBILE_VIEWPORT_FIT
    | FEAT_APPS_CATALOG_V2
    | FEAT_WEBRTC_SIGNAL
    | FEAT_BIDIR_VIRTUAL_FILE_TREE
    | FEAT_OOB_P2P_UPGRADE
    | FEAT_STANDALONE_APP
    | FEAT_APP_ICONS
    | FEAT_STANDALONE_APP_CATALOG
    | FEAT_TRAVERSAL_V2
    | FEAT_STANDALONE_LIVE_PREVIEW
    | FEAT_SYSTEM_CONTROL_TRACKED_ACK
    | FEAT_STANDALONE_INPUT_EPOCH;

pub const MAX_APP_ICONS: usize = 32;
pub const MAX_APP_ICON_BYTES: usize = 64 * 1024;
pub const MAX_APP_PATH_BYTES: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppIconPayload {
    pub path: String,
    pub png_bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppLaunchStatus {
    Attached,
    StartedAndAttached,
    MultipleCandidates,
    Cancelled,
    Rejected,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowKind {
    Main,
    Secondary,
    ModalDialog,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowState {
    Streaming,
    PausedMinimized,
    PausedBudget,
    PausedBlocked,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppWindowDescriptor {
    pub window_id: u64,
    pub parent_window_id: Option<u64>,
    pub app_id: String,
    pub title: String,
    pub kind: RemoteAppWindowKind,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale_percent: u16,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub stream_slot: Option<u16>,
    pub generation: u64,
    pub state: RemoteAppWindowState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowCommand {
    Focus,
    Restore,
    Resize {
        width: u32,
        height: u32,
        commit: bool,
    },
    RestoreOriginalBounds,
    Detach,
    CloseRemoteHint,
    RequestIdr,
}

/// Coordinates are only normalized within the bound window; relative movement or picking another
/// desktop display is not allowed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowInputEvent {
    Pointer {
        pos: crate::NormalizedCoord,
    },
    Button {
        pos: crate::NormalizedCoord,
        button: crate::MouseButton,
        state: crate::KeyState,
    },
    Wheel {
        pos: crate::NormalizedCoord,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: crate::KeyState,
        modifiers: crate::ModifierFlags,
    },
    Text {
        text: String,
    },
    ReleaseAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowPauseReason {
    Minimized,
    Occluded,
    FocusLost,
    UacOrSecureDesktop,
    Locked,
    BudgetSuspended,
    CaptureError,
}

/// Limits the number of candidate addresses per negotiation, bounding the peer's probe cost.
pub const MAX_P2P_UPGRADE_CANDIDATES: usize = 32;
pub(crate) const MAX_CANDIDATE_BYTES: usize = 96;
/// Limits the termination reason by UTF-8 bytes, so diagnostic text cannot crowd the control
/// stream.
pub const MAX_P2P_UPGRADE_REASON_BYTES: usize = 256;

/// Out-of-band probe method negotiated by both sides; the variant order is part of the wire
/// contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PunchMode {
    #[default]
    ConeDirect,
    LinearStride,
    BirthdaySpray,
}

/// One negotiation round shares a random identifier and the peer certificate fingerprint; readiness
/// is separated from the actual switch so one side cannot switch streams early.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum P2pUpgradeMessage {
    Offer {
        session_nonce: u64,
        nat_kind: nndesk_domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Answer {
        session_nonce: u64,
        nat_kind: nndesk_domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Ready {
        session_nonce: u64,
    },
    DirectSwitchReady {
        session_nonce: u64,
        switch_epoch: u32,
    },
    Abort {
        session_nonce: u64,
        #[serde(deserialize_with = "deserialize_bounded_reason")]
        reason: String,
    },
    /// Cumulatively acknowledges delivered business frames, so a broken path only replays the
    /// unacknowledged tail.
    ControlReceipt {
        session_nonce: u64,
        delivered: u64,
    },
    /// Follows the replay tail on the main path; the receiver skips the prefix that was delivered
    /// but whose acknowledgement is still in flight.
    ResumePrimary {
        session_nonce: u64,
        acknowledged: u64,
    },
    /// Traversal V2: carries fresh NAT observations and direct candidates from this round's actual
    /// hole-punching socket (only sent when both ends declare V2).
    TraversalV2Offer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: nndesk_domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 answer: submits the responder's fresh observations, after which the initiator
    /// computes and sends an explicit plan.
    TraversalV2Answer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: nndesk_domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 plan: fixes roles, strategy and rate/socket budget once both sides'
    /// observations are in.
    TraversalV2Plan {
        session_nonce: u64,
        plan: nndesk_domain::TraversalPlan,
    },
    /// Traversal V2 ready: the responder has prepared its sockets per the plan, and both can start
    /// hole punching together.
    TraversalV2Ready {
        session_nonce: u64,
    },
}

struct BoundedText(std::ops::RangeInclusive<usize>);

impl serde::de::Visitor<'_> for BoundedText {
    type Value = String;

    /// Shared byte range description, keeping decode diagnostics consistent with the actual limits.
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "text whose UTF-8 byte count is within {:?}",
            self.0
        )
    }

    /// postcard provides borrowed slices while other formats may pass temporary text; both are
    /// validated before copying.
    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<String, E> {
        if !self.0.contains(&text.len()) {
            return Err(E::invalid_length(text.len(), &self));
        }
        Ok(text.to_owned())
    }
}

/// The termination reason may be empty and uses the same byte budget as the sender.
fn deserialize_bounded_reason<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    de.deserialize_str(BoundedText(0..=MAX_P2P_UPGRADE_REASON_BYTES))
}

struct CandidateAt(usize);

impl<'de> serde::de::DeserializeSeed<'de> for CandidateAt {
    type Value = String;

    /// A sequence of unknown length may end normally after item 32, but when item 33 appears even
    /// its text is not read.
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<String, D::Error> {
        if self.0 >= MAX_P2P_UPGRADE_CANDIDATES {
            return Err(serde::de::Error::custom(
                "Too many direct connection candidates",
            ));
        }
        de.deserialize_str(BoundedText(1..=MAX_CANDIDATE_BYTES))
    }
}

/// Combines the count hint with per-item checks, so even unknown-length sequences only allocate
/// candidates within the protocol budget.
fn deserialize_bounded_candidates<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<String>, D::Error> {
    struct Candidates;
    impl<'de> serde::de::Visitor<'de> for Candidates {
        type Value = Vec<String>;

        /// Lets non-postcard diagnostic tools also report the failing field.
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("bounded direct connection candidate list")
        }

        /// postcard strings can be borrowed directly; ownership is only taken once both the element
        /// count and byte length are valid.
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let hint = seq.size_hint().unwrap_or(0);
            if hint > MAX_P2P_UPGRADE_CANDIDATES {
                return Err(serde::de::Error::custom(
                    "Too many direct connection candidates",
                ));
            }
            let mut candidates = Vec::with_capacity(hint);
            while let Some(candidate) = seq.next_element_seed(CandidateAt(candidates.len()))? {
                candidates.push(candidate);
            }
            Ok(candidates)
        }
    }
    de.deserialize_seq(Candidates)
}

/// Maximum entries in one virtual file tree offer, so an abnormal tree cannot blow past the 4 MiB
/// control frame.
pub const MAX_VIRTUAL_FILE_TREE_ENTRIES: usize = 32_768;

/// One-way speed-test padding cap for diagnostic probes (512 KiB), far below the 4 MiB control
/// frame cap so it does not crowd Plane 0.
pub const MAX_DIAG_PROBE_PAYLOAD_BYTES: usize = 512 * 1024;

/// Description of one remote file in the host clipboard that the viewer can pull on demand.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct OfferedRemoteFile {
    /// File name only (no directories); the viewer must still sanitize it against path traversal
    /// before writing to disk.
    pub file_name: String,
    /// Absolute path on the host, echoed back as-is when the viewer pulls it via Plane 3
    /// `FileTransferFrame::DownloadRequest`.
    pub remote_path: String,
    pub size_bytes: u64,
}

/// Top-level entry summary in a bidirectional virtual file clipboard offer (used for status pill
/// text and building macOS `NSPasteboardItem` slots).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTopItem {
    /// Top-level file or folder name after single-level sanitization (no path separators at all).
    pub name: String,
    /// `true` means a top-level folder, `false` a top-level regular file.
    pub is_dir: bool,
}

/// Node of the bidirectional virtual file clipboard tree (directories in pre-order, safe sanitized
/// relative paths always separated by `/`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTreeEntry {
    /// Safe path relative to the copied root (`/` separated; a leading `/`, `\`, `..`, drive letter
    /// or NUL is never allowed).
    pub relative_path: String,
    /// Local source path on the sender (echoed back as-is for regular files when the receiver
    /// issues `StreamRangeRequest` / `DownloadRequest`).
    pub remote_path: String,
    /// `true` means a folder (including empty directories), `false` a regular file.
    pub is_dir: bool,
    /// Declared byte size of a regular file; always `0` for directories.
    pub size_bytes: u64,
    /// Last modification time (Unix epoch seconds, `None` when unknown).
    pub modified_unix_secs: Option<u64>,
}

/// Validates that a wire-level virtual clipboard relative path meets the zero-traversal safety
/// contract (shared by encoding and decoding).
///
/// Design: intercepts `..`, backslashes, leading/trailing `/`, drive `:` and control characters
/// right at the protocol codec entry,
/// guaranteeing at the source that no decoded `VirtualClipboardTreeEntry` has path components that
/// escape the paste target directory.
pub fn validate_wire_virtual_relative_path(relative_path: &str) -> Result<(), ProtocolError> {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\\')
        || relative_path.contains('\0')
    {
        return Err(ProtocolError::InvalidPayload {
            reason: format!("Invalid virtual file tree relative path format: {relative_path}"),
        });
    }
    for segment in relative_path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains(':')
            || segment.chars().any(|ch| (ch as u32) < 0x20 || ch == '\x7f')
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "The virtual file tree relative path contains a forbidden segment: {relative_path}"
                ),
            });
        }
    }
    Ok(())
}

/// Negotiates the virtual file tree offer by peer capability, or downgrades it to a
/// `ControlMessage` the peer can decode safely.
///
/// Trade-offs and compatibility contract:
/// - when the peer declares `FEAT_BIDIR_VIRTUAL_FILE_TREE`: produce a `ClipboardVirtualFilesOffer`
///   directly, supporting folders, empty directories and empty-list withdrawal;
/// - when the peer lacks that bit but supports the older `FEAT_REMOTE_FILE_OFFER` (older
///   viewer/mobile) and the direction is `host_to_viewer = true`:
///   only **top-level regular files** (`!is_dir` and `relative_path` never containing `/` or `\`)
///   are downgraded to `RemoteFilesOffered`,
///   so older peers never receive an unknown enum variant or a `file_name` with path separators;
///   returns `None` when there are only folders or no safe downgrade exists.
pub fn negotiate_virtual_files_offer_for_peer(
    peer_caps: &PeerCapabilitiesExtInfo,
    host_to_viewer: bool,
    offer_id: u64,
    withdrawn: bool,
    top_items: Vec<VirtualClipboardTopItem>,
    entries: Vec<VirtualClipboardTreeEntry>,
    stats: (Option<u32>, Option<u64>),
) -> Option<ControlMessage> {
    if peer_caps.supports(FEAT_BIDIR_VIRTUAL_FILE_TREE) {
        let is_withdrawn = withdrawn || (top_items.is_empty() && entries.is_empty());
        return Some(ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn: is_withdrawn,
            top_items: if is_withdrawn { Vec::new() } else { top_items },
            entries: if is_withdrawn { Vec::new() } else { entries },
            total_file_count: if is_withdrawn { None } else { stats.0 },
            total_bytes: if is_withdrawn { None } else { stats.1 },
        });
    }

    if host_to_viewer && peer_caps.supports(FEAT_REMOTE_FILE_OFFER) {
        if withdrawn || entries.is_empty() {
            return Some(ControlMessage::RemoteFilesOffered {
                offer_id,
                files: Vec::new(),
            });
        }
        let legacy_files: Vec<OfferedRemoteFile> = entries
            .into_iter()
            .filter(|entry| {
                !entry.is_dir
                    && !entry.relative_path.is_empty()
                    && !entry.relative_path.contains('/')
                    && !entry.relative_path.contains('\\')
                    && entry.relative_path != "."
                    && entry.relative_path != ".."
                    && !entry.relative_path.contains(':')
            })
            .map(|entry| OfferedRemoteFile {
                file_name: entry.relative_path,
                remote_path: entry.remote_path,
                size_bytes: entry.size_bytes,
            })
            .collect();
        if legacy_files.is_empty() {
            return None;
        }
        return Some(ControlMessage::RemoteFilesOffered {
            offer_id,
            files: legacy_files,
        });
    }

    None
}

/// Enhanced app catalog entry (V2): adds English name, running state and visible window titles to
/// `InstalledAppDescriptor`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AppCatalogEntryV2 {
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

/// WebRTC P2P upgrade signalling types.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum WebRtcSignalKind {
    /// SDP Offer (browser/viewer -> host); `payload` is the full SDP.
    Offer,
    /// SDP Answer (host -> viewer); `payload` is the full SDP.
    Answer,
    /// Trickle ICE candidate; `payload` is the `candidate:...` line and `mid` / `mline_index`
    /// identify its media section.
    IceCandidate,
    /// ICE candidate gathering finished.
    EndOfCandidates,
    /// All three DataChannels are open and media can switch to the P2P channel (`payload` may carry
    /// a path description).
    UpgradeReady,
    /// ICE failed or disconnected; fall back to the iroh-relay QUIC four planes (`payload` is the
    /// reason).
    FallbackRelay,
}

/// Extended capability handshake content (the value object form of
/// `ControlMessage::PeerCapabilitiesExt`, convenient to store in session state).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PeerCapabilitiesExtInfo {
    pub feature_bits: u64,
    pub hw_encode: bool,
    pub capture_backend: String,
}

impl PeerCapabilitiesExtInfo {
    /// Returns whether the peer declares support for a feature bit (`0` means a base capability and
    /// is always `true`).
    pub fn supports(&self, feature_bit: u64) -> bool {
        feature_bit == 0 || self.feature_bits & feature_bit == feature_bit
    }

    /// Extracts extended capabilities from a control message; variants other than
    /// `PeerCapabilitiesExt` return `None`.
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => Some(Self {
                feature_bits: *feature_bits,
                hw_encode: *hw_encode,
                capture_backend: capture_backend.clone(),
            }),
            _ => None,
        }
    }

    /// Converts to the `ControlMessage::PeerCapabilitiesExt` to send.
    pub fn to_message(&self) -> ControlMessage {
        ControlMessage::PeerCapabilitiesExt {
            feature_bits: self.feature_bits,
            hw_encode: self.hw_encode,
            capture_backend: self.capture_backend.clone(),
        }
    }
}

/// Mobile in-place window fit request parameters (the value object form of
/// `ControlMessage::MobileViewportFitRequest`, for passing through port traits).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MobileViewportFitParams {
    pub enabled: bool,
    pub canvas_width_pt: u32,
    pub canvas_height_pt: u32,
    pub device_pixel_ratio_x100: u16,
    pub is_tablet: bool,
    pub font_zoom_delta: i8,
    pub force_restore_all: bool,
}

impl MobileViewportFitParams {
    /// Extracts window fit parameters from a control message; variants other than
    /// `MobileViewportFitRequest` return `None`.
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::MobileViewportFitRequest {
                enabled,
                canvas_width_pt,
                canvas_height_pt,
                device_pixel_ratio_x100,
                is_tablet,
                font_zoom_delta,
                force_restore_all,
            } => Some(Self {
                enabled: *enabled,
                canvas_width_pt: *canvas_width_pt,
                canvas_height_pt: *canvas_height_pt,
                device_pixel_ratio_x100: *device_pixel_ratio_x100,
                is_tablet: *is_tablet,
                font_zoom_delta: *font_zoom_delta,
                force_restore_all: *force_restore_all,
            }),
            _ => None,
        }
    }

    /// Converts to the `ControlMessage::MobileViewportFitRequest` to send.
    pub fn to_message(self) -> ControlMessage {
        ControlMessage::MobileViewportFitRequest {
            enabled: self.enabled,
            canvas_width_pt: self.canvas_width_pt,
            canvas_height_pt: self.canvas_height_pt,
            device_pixel_ratio_x100: self.device_pixel_ratio_x100,
            is_tablet: self.is_tablet,
            font_zoom_delta: self.font_zoom_delta,
            force_restore_all: self.force_restore_all,
        }
    }

    /// Computes the canvas pixel size (pt × DPR), treating a DPR of 0 as 1.0 and saturating against
    /// overflow.
    pub fn canvas_pixels(&self) -> (u32, u32) {
        let ratio = if self.device_pixel_ratio_x100 == 0 {
            100
        } else {
            u64::from(self.device_pixel_ratio_x100)
        };
        let scale = |pt: u32| u32::try_from(u64::from(pt) * ratio / 100).unwrap_or(u32::MAX);
        (scale(self.canvas_width_pt), scale(self.canvas_height_pt))
    }
}

/// Generates `len` bytes (saturated at 512 KiB) of deterministic `xorshift64` pseudo-random
/// padding.
///
/// Design: speed-test padding must be incompressible (so transparent compression on relay/proxy
/// links cannot inflate the result) and
/// reproducible on both sides from the same `seed` for verification; a `seed` of 0 is replaced with
/// a fixed non-zero constant (xorshift's zero is a fixed point).
pub fn xorshift64_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0_u8; len.min(MAX_DIAG_PROBE_PAYLOAD_BYTES)];
    fill_xorshift64_payload(seed, &mut buf);
    buf
}

/// Fills a buffer in place from the `xorshift64` sequence (little-endian bytes of the state every 8
/// bytes), returning the final state for continuation.
pub fn fill_xorshift64_payload(seed: u64, buf: &mut [u8]) -> u64 {
    let mut state = if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    };
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    state
}
