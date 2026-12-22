//! Value objects for stream quality tiers, codecs, chroma and bit depth, cursor permission modes
//! and end-to-end real-time telemetry snapshots.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// Minimum allowed stream bitrate (256 kbps).
pub const MIN_STREAM_BITRATE_KBPS: u32 = 256;

/// Encoder safety minimum bitrate (64 kbps), shared by very low multi-display budget splitting and
/// every platform's encoder.
///
/// Constraint: with the maximum of 5 displays, `5 * 64 = 320 kbps`, still below the 350 kbps relay
/// emergency keepalive floor,
/// so splitting a low relay budget across a full multi-display topology never exceeds the
/// connection total because of the encoder floor.
pub const MIN_ENCODER_BITRATE_KBPS: u32 = 64;

/// Authoritative multi-display budget allocation consumed by both the encoder and the transport
/// sender.
///
/// One reconfiguration produces exactly one such snapshot: the active and paused lists have no
/// duplicates, and pause reasons cover both insufficient budget and failed reconfiguration,
/// so the encoder and sender never make inconsistent decisions about the same secondary display
/// (one still encoding, the other still queueing).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayBudgetAssignment {
    /// Total connection bitrate budget (kbps) this allocation is based on, not a per-display share.
    pub total_bitrate_kbps: u32,
    /// `display_id` of the real primary display; it is always first in `active_display_ids`.
    pub primary_display_id: u16,
    /// Displays actually allowed to be captured, encoded and sent.
    ///
    /// The first entry is always the real primary display `primary_display_id`; the remaining
    /// active secondaries are sorted by `display_id`,
    /// so the list as a whole need not be numerically sorted, but the part after the primary has a
    /// deterministic order.
    pub active_display_ids: Vec<u16>,
    /// All secondary displays that must pause for insufficient budget or failed reconfiguration,
    /// sorted by `display_id` without duplicates.
    ///
    /// The encoder should stop capturing and encoding these displays and the transport sender
    /// should refuse new frames for them; both must consume this list,
    /// rather than each keeping its own pause set that could drift.
    pub paused_display_ids: Vec<u16>,
    /// Bitrate (kbps) allocated to the real primary display.
    pub primary_bitrate_kbps: u32,
    /// Uniform bitrate (kbps) planned for each active secondary display; 0 when no secondary is
    /// planned to be active.
    /// Secondary displays whose reconfiguration failed also go into `paused_display_ids`, keeping
    /// this share for the next retry.
    pub secondary_bitrate_kbps: u32,
}

/// Multi-display connection budget allocation: the primary is always kept, and at very low budgets
/// only streams that can get the encoder minimum are activated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayBudgetPlan {
    pub primary_bitrate_kbps: u32,
    pub secondary_bitrate_kbps: u32,
    pub primary_fps: u16,
    pub secondary_fps: u16,
    /// Number of secondary displays actually allowed to capture and encode; the rest should pause
    /// so the encoder floor does not exceed the connection total.
    pub active_secondary_count: usize,
}

impl DisplayBudgetPlan {
    /// Returns the total number of streams actually planned to be active (including the primary),
    /// so the send hub and every host runner share one topology view.
    pub fn active_stream_count(&self) -> usize {
        1 + self.active_secondary_count
    }

    /// Returns the `(bitrate_kbps, target_fps)` used by secondary displays; returns `None` when no
    /// secondary is active, and the caller must pause rather than encode a 0-bitrate stream.
    ///
    /// Design trade-off: `Option` expresses pausing explicitly, so 0 kbps is never passed to an
    /// encoder that would raise it back to the 64 kbps floor.
    pub fn secondary_display_budget(&self) -> Option<(u32, u16)> {
        (self.active_secondary_count > 0)
            .then_some((self.secondary_bitrate_kbps, self.secondary_fps))
    }
}

/// Splits the connection budget evenly by active stream count; `total == 0` returns 0 meaning
/// unset, and a positive budget returns at least 1 kbps.
///
/// Constraint: when `total >= streams`, `streams * share <= total` holds strictly; when `0 < total
/// < streams`
/// the even integer split is below 1 kbps, so a 1 kbps positive floor is kept to avoid 0 being read
/// as "unset", and the sum may slightly exceed
/// `total`, purely as protection for pathologically small inputs. Multi-display encoder budgets
/// should prefer `plan_display_budgets`.
pub fn display_bitrate_kbps(total: u32, streams: usize) -> u32 {
    if total == 0 {
        return 0;
    }
    let count = u32::try_from(streams.max(1)).unwrap_or(u32::MAX);
    (total / count).max(1)
}

/// Plans bitrate, frame rate and active stream count for primary and secondary displays together,
/// removing encoder/send-pacing mismatches under low multi-display budgets.
///
/// Design trade-offs:
/// - `total_kbps == 0` keeps the "unset" meaning: no existing stream is paused and
///   primary/secondary bitrates are both 0;
/// - a positive budget activates `max_active = (total_kbps / 64).clamp(1, streams)` streams with
///   the primary kept first,
///   the budget is split evenly only across active streams, and paused secondaries are expressed by
///   `secondary_display_budget() == None`;
/// - so `256/5` activates only 4 streams at 64 kbps each, while `100/3` and `50/5` keep only the
///   primary;
/// - the active streams never exceed the total budget, and each gets at least 64 kbps (if the total
///   itself is below 64 kbps, the primary keeps it as is).
pub fn plan_display_budgets(total_kbps: u32, streams: usize, target_fps: u16) -> DisplayBudgetPlan {
    let count = streams.max(1);
    if total_kbps == 0 {
        return DisplayBudgetPlan {
            primary_bitrate_kbps: 0,
            secondary_bitrate_kbps: 0,
            primary_fps: target_fps,
            secondary_fps: target_fps,
            active_secondary_count: count - 1,
        };
    }

    let count_u32 = u32::try_from(count).unwrap_or(u32::MAX);
    let max_active = (total_kbps / MIN_ENCODER_BITRATE_KBPS).clamp(1, count_u32);
    let active_streams = max_active as usize;
    let active_secondary_count = active_streams - 1;
    let per_stream = total_kbps / max_active;
    let secondary_bitrate_kbps = if active_secondary_count == 0 {
        0
    } else {
        per_stream
    };

    DisplayBudgetPlan {
        primary_bitrate_kbps: per_stream,
        secondary_bitrate_kbps,
        primary_fps: target_fps,
        secondary_fps: target_fps,
        active_secondary_count,
    }
}

/// ABR may only freeze when all active displays are static; a secondary moving on its own still
/// needs congestion tracking.
pub fn all_displays_idle(primary: bool, mut others: impl Iterator<Item = bool>) -> bool {
    primary && others.all(|idle| idle)
}

/// Maximum allowed stream bitrate (500 Mbps = 500,000 kbps), matching the control center's `1~500
/// Mbps` custom bitrate slider.
pub const MAX_STREAM_BITRATE_KBPS: u32 = 500_000;
/// Maximum slots for manually attached extended virtual displays on the host (3).
pub const MAX_EXTEND_VIRTUAL_DISPLAYS: usize = 3;
/// Maximum total displays (physical plus extended virtual) allowed on the host (5).
pub const MAX_TOTAL_DISPLAYS: usize = 5;

/// Virtual display attach mode: several extended virtual displays side by side, or an exclusive
/// super display.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayMode {
    /// Attach as an extended secondary display in its own slot (without hiding existing physical
    /// displays or other virtual display slots).
    #[default]
    Extend,
    /// Exclusive "super display" mode: takes over rendering as the main desktop, and restores the
    /// original physical display topology exactly on exit or disconnect.
    SuperScreenExclusive,
}

/// Summary of the host's system audio input/output devices, for the capability handshake and hot
/// device switching in the control center.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AudioDeviceBrief {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual: bool,
}

/// Video codec type, negotiated with hardware acceleration first and generic software decoding as
/// the fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VideoCodecKind {
    H264,
    Hevc,
    Av1,
}

/// Chroma subsampling: `Yuv444` fixes blurry small red/blue text in code and documents, falling
/// back gracefully to `Yuv420` without hardware support.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ChromaSubsampling {
    Yuv420,
    Yuv444,
}

/// Color bit depth: `Bit10` is for HDR10 and high bit-depth content.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ColorDepth {
    Bit8,
    Bit10,
}

/// Host privacy mode: prefers the `WDA_EXCLUDEFROMCAPTURE` full-screen privacy curtain (instantly
/// reversible, no Modern Standby, does not block capture).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PrivacyScreenMode {
    #[default]
    Off,
    /// Lays an anti-capture full-screen privacy curtain over every physical host display: people at
    /// the machine see black while the remote picture stays smooth.
    BlackoutCurtain,
    /// Tries to power off the host's physical displays (some Modern Standby machines or remote
    /// input may wake the screen).
    MonitorPowerOff,
}

/// Cursor interaction mode: matches the control center's "smart mouse / viewer mouse / host mouse"
/// states plus the game relative-lock mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorMode {
    /// Smart mouse: low-latency and normal cursors use the local 0ms overlay, adapting seamlessly
    /// for special system cursors.
    Smart,
    /// Renders with the viewer's local hardware cursor as a 0ms overlay.
    #[default]
    DesktopLocal,
    /// Uses the cursor composited into the host picture.
    RemoteRendered,
    /// Game relative-lock mode: hides and recenters the system cursor and passes raw hardware
    /// deltas `(dx, dy)` through.
    GameRelativeLocked,
}

/// Remote session permission level; `ViewOnly` blocks all remote keyboard and mouse injection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AccessMode {
    FullControl,
    ViewOnly,
}

/// Preset quality tiers, mapped to a recommended frame rate, bitrate cap and chroma mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum QualityPreset {
    UltraHdr,
    OfficeTrueColor,
    Balanced,
    LowLatencyGame,
    Custom,
}

/// Real-time network transport path type, shown truthfully in the top bar signal bars and
/// performance HUD.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransportPathKind {
    #[default]
    Connecting,
    DirectLan,
    DirectWan,
    Relay,
}

/// Remote desktop stream parameters, hot-switchable while running without a reconnect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamProfile {
    pub quality_preset: QualityPreset,
    pub target_fps: u16,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub preferred_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub cursor_mode: CursorMode,
    pub audio_enabled: bool,
    pub clipboard_sync: bool,
}

impl StreamProfile {
    /// Returns the default balanced profile (60fps, HEVC 4:2:0 8-bit, up to 45 Mbps),
    /// leaving ample clarity headroom for 1440p/4K LAN direct connections, while public/relay links
    /// are still tightened automatically by ABR.
    pub fn balanced() -> Self {
        Self {
            quality_preset: QualityPreset::Balanced,
            target_fps: 60,
            min_bitrate_kbps: 2_000,
            max_bitrate_kbps: 45_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// Returns the ultra-clear office true-color profile (60fps, HEVC 4:4:4), removing chroma blur
    /// on small text in code editors and documents.
    pub fn office_true_color() -> Self {
        Self {
            quality_preset: QualityPreset::OfficeTrueColor,
            target_fps: 60,
            min_bitrate_kbps: 4_000,
            max_bitrate_kbps: 50_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// Returns the high-refresh gaming low-latency profile (144fps, game relative mouse lock, high
    /// bitrate cap).
    pub fn high_refresh_game() -> Self {
        Self {
            quality_preset: QualityPreset::LowLatencyGame,
            target_fps: 144,
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 120_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::GameRelativeLocked,
            audio_enabled: true,
            clipboard_sync: false,
        }
    }

    /// Returns the original-quality 10-bit HDR profile, enabling the P010 / HDR10 pipeline on
    /// supported GPUs.
    pub fn ultra_hdr() -> Self {
        Self {
            quality_preset: QualityPreset::UltraHdr,
            target_fps: 120,
            min_bitrate_kbps: 10_000,
            max_bitrate_kbps: 150_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// Validates frame rate and bitrate ranges, so illegal parameters never reach the hardware
    /// encoder and fail its initialization.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.target_fps == 0 || self.target_fps > 240 {
            return Err(DomainError::invalid_argument(
                "target_fps",
                "The target frame rate must be between 1 and 240 Hz",
            ));
        }
        if self.min_bitrate_kbps < MIN_STREAM_BITRATE_KBPS {
            return Err(DomainError::invalid_argument(
                "min_bitrate_kbps",
                "The minimum bitrate cannot be lower than 256 kbps",
            ));
        }
        if self.max_bitrate_kbps < self.min_bitrate_kbps {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "The maximum bitrate cannot be lower than the minimum bitrate",
            ));
        }
        if self.max_bitrate_kbps > MAX_STREAM_BITRATE_KBPS {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "The maximum bitrate cannot exceed 500000 kbps (500 Mbps)",
            ));
        }
        Ok(())
    }
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self::balanced()
    }
}

/// Background P2P direct upgrade phase, independent of the path currently carrying media, for the
/// HUD and the manual retry entry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum P2pUpgradePhase {
    #[default]
    Unavailable,
    Idle,
    Probing,
    UpgradedDirect,
    Cooldown,
}

/// End-to-end real-time telemetry snapshot, directly driving the session top bar signal bars,
/// network details popover and performance HUD.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub e2e_est_ms: u32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodecKind>,
    pub hw_accelerated: bool,
    pub chroma: Option<ChromaSubsampling>,
    /// Effective bit depth (from decoded frames or the corrected negotiation; derived from the
    /// negotiation when older snapshots lack it).
    #[serde(default)]
    pub color_depth: Option<ColorDepth>,
    /// IP address of the peer (host) or relay hostname on the current active transport path (from
    /// the real active QUIC path).
    #[serde(default)]
    pub remote_addr: Option<String>,
    /// Local (viewer) egress IP matching the current transport path domain (LAN / WAN), from the
    /// addresses measured by the local Iroh endpoint.
    #[serde(default)]
    pub local_addr: Option<String>,
    /// Measured local (viewer) uplink send bitrate (kbps, from QUIC path stats), for two-way
    /// bandwidth in the HUD and diagnostics.
    #[serde(default)]
    pub tx_bitrate_kbps: u32,
    /// First-order difference jitter of adjacent RTT samples (ms), driving the top bar signal bars
    /// and link diagnostics jitter verdict.
    #[serde(default)]
    pub jitter_ms: u32,
    /// Whether the host uses hardware encoding (from `PeerCapabilitiesExt`; `None` when an older
    /// peer does not report it, and the UI must not guess).
    #[serde(default)]
    pub host_hw_encode: Option<bool>,
    /// Host screen capture backend (e.g. `DXGI` / `WGC` / `SCK` / `PipeWire`; `None` when an older
    /// peer does not report it).
    #[serde(default)]
    pub capture_backend: Option<String>,
    #[serde(default)]
    pub p2p_upgrade_phase: P2pUpgradePhase,
    /// Only records this sample's redacted path and upgrade state; kept empty when an older
    /// snapshot lacks it.
    #[serde(default)]
    pub p2p_diagnostics: String,
}

impl TelemetrySnapshot {
    /// Computes the end-to-end per-frame codec time (`ms frm.` = remote encode ms + local decode
    /// ms), masking abnormal negative values.
    pub fn frame_delay_ms(&self) -> f32 {
        let total = self.encode_ms.max(0.0) + self.decode_ms.max(0.0);
        if total.is_finite() { total } else { 0.0 }
    }
}
