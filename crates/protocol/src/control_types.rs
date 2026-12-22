//! Existing helper value types for Plane 0 control messages (auth methods, capability matrix,
//! display topology, cursor, clipboard and system control receipts).
//!
//! Moved verbatim out of `control.rs` to keep file size in check; type definitions, fields and
//! order are identical to before, so the `postcard` wire format is unchanged.
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, DeviceOs, VideoCodecKind,
};
use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

/// Authentication methods supported by remote sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AuthMethod {
    TemporaryPin,
    UnattendedPassword,
    TrustedPeerKey,
}

/// Codec, real Opus audio and audio endpoint capability declaration, used to intersect capabilities
/// at connect time and arbitrate the 4:4:4 / HDR10 exclusion.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecCapabilities {
    pub supported_codecs: Vec<VideoCodecKind>,
    pub supports_yuv444: bool,
    pub supports_hdr10: bool,
    /// Declares whether the hardware codec has the mutual exclusion between "true color 4:4:4" and
    /// "10-bit HDR10" (common on NVENC/AMF/QSV).
    pub yuv444_hdr_mutually_exclusive: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u16,
    pub supports_virtual_display: bool,
    pub supports_opus_audio: bool,
    /// v3 real RFC 6716 Opus compressed audio capability flag (cleanly separate from legacy raw
    /// PCM16; real Opus is only enabled when both ends are `true`).
    pub supports_true_opus: bool,
    /// Set to `true` when the peer only has limited decoders such as OpenH264 software decoding,
    /// telling the encoder to fall back to Constrained Baseline.
    pub prefers_constrained_baseline: bool,
    /// List of playback output devices available on the host.
    pub audio_output_devices: Vec<AudioDeviceBrief>,
    /// List of microphone/virtual sound card input devices available on the host.
    pub audio_input_devices: Vec<AudioDeviceBrief>,
}

impl CodecCapabilities {
    /// Returns the generic baseline capabilities (H.264/HEVC 4:2:0 8-bit 1080p60 + real Opus), used
    /// for default builds and test baselines.
    pub fn baseline() -> Self {
        Self {
            supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            supports_yuv444: false,
            supports_hdr10: false,
            yuv444_hdr_mutually_exclusive: true,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            supports_virtual_display: false,
            supports_opus_audio: true,
            supports_true_opus: true,
            prefers_constrained_baseline: false,
            audio_output_devices: Vec::new(),
            audio_input_devices: Vec::new(),
        }
    }
}

impl Default for CodecCapabilities {
    fn default() -> Self {
        Self::baseline()
    }
}

/// Host OS platform capabilities and missing permissions, letting the viewer drive the toolbar and
/// permission prompts from real capabilities.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostPlatformCapabilities {
    pub supports_privacy_screen: bool,
    pub supports_lock_input: bool,
    pub supports_host_mute: bool,
    pub supports_virtual_display: bool,
    pub supports_ctrl_alt_del: bool,
    pub supports_system_audio: bool,
    pub supports_clipboard: bool,
    /// Only means the host has a usable paired virtual microphone render and capture endpoint,
    /// supporting virtual microphone passthrough injection (not physical speaker playback).
    #[serde(default)]
    pub supports_mic_passthrough: bool,
    /// Means the host has a usable speaker playback endpoint, supporting voice intercom through the
    /// host's speakers.
    #[serde(default)]
    pub supports_voice_intercom: bool,
    #[serde(default)]
    pub supports_display_mode_switch: bool,
    #[serde(default)]
    pub supports_display_scale_switch: bool,
    #[serde(default)]
    pub supports_quick_launch: bool,
    #[serde(default)]
    pub supports_remote_terminal: bool,
    pub missing_permissions: Vec<String>,
}

/// Description of an optional resolution and refresh rate supported by a remote display.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct DisplayModeDescriptor {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
}

/// Description of an installed desktop app the host can quick-launch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InstalledAppDescriptor {
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub icon_key: Option<String>,
}

/// Client handshake first packet, carrying the protocol version, device info, capability matrix and
/// desired control mode.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandshakeHello {
    pub protocol_version: u16,
    pub client_name: String,
    pub os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub requested_mode: AccessMode,
}

/// Authentication proof the client submits against the server's random `nonce`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuthProof {
    pub method: AuthMethod,
    pub proof_bytes: Vec<u8>,
    pub client_nonce: [u8; 16],
}

/// Final stream parameters both sides agreed on (with a readable list of reasons for hardware
/// exclusion or capability downgrades).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamNegotiation {
    pub selected_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub initial_bitrate_kbps: u32,
    pub display_id: u16,
    pub audio_enabled: bool,
    pub true_opus_enabled: bool,
    /// If the requested 4:4:4 / HDR10 / high refresh was adjusted for hardware exclusion or peer
    /// limits, a clear explanation is recorded here for a UI toast.
    pub adjustment_reasons: Vec<String>,
}

/// Reason for asking the remote to encode an IDR keyframe immediately, to help diagnose packet loss
/// and display-switch recovery latency.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum IdrReason {
    InitialSync,
    PacketLoss,
    DisplaySwitch,
    ManualRefresh,
    DecoderReset,
}

/// Remote physical or virtual display topology (with the real EDID monitor model and system DPI
/// scale percentage).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    pub id: u16,
    pub name: String,
    #[serde(default)]
    pub model_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub scale_percent: u16,
    #[serde(default)]
    pub dpi_scale_percent: u16,
}

impl Default for DisplayDescriptor {
    fn default() -> Self {
        Self {
            id: 0,
            name: "Display 1".to_owned(),
            model_name: None,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }
    }
}

impl DisplayDescriptor {
    /// Returns the effective system DPI scale percentage (prefers `dpi_scale_percent`, falling back
    /// to `scale_percent` or `100`).
    pub fn effective_dpi_scale_percent(&self) -> u16 {
        if self.dpi_scale_percent > 0 {
            self.dpi_scale_percent
        } else if self.scale_percent > 0 {
            self.scale_percent
        } else {
            100
        }
    }
}

/// Remote hardware cursor shape and hotspot delta sync payload, for local 0ms cursor overlay
/// rendering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorShapeUpdate {
    pub shape_id: u64,
    pub visible: bool,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Vec<u8>,
}

impl CursorShapeUpdate {
    /// Validates legacy cursor size, hotspot and RGBA32 byte count, while keeping legal empty hide
    /// updates.
    ///
    /// A non-zero size must be fully validated even when hidden so the shape can be cached; a
    /// zero-size hide update must not carry stray pixels.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.width > crate::cursor::MAX_CURSOR_DIMENSION
            || self.height > crate::cursor::MAX_CURSOR_DIMENSION
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "The cursor edge exceeds the limit {}: {}x{}",
                    crate::cursor::MAX_CURSOR_DIMENSION,
                    self.width,
                    self.height
                ),
            });
        }
        if self.width > 0 || self.height > 0 {
            if self.hotspot_x >= self.width || self.hotspot_y >= self.height {
                return Err(ProtocolError::InvalidPayload {
                    reason: "The cursor hotspot is outside the bitmap bounds".to_owned(),
                });
            }
            let expected = usize::from(self.width)
                .checked_mul(usize::from(self.height))
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| ProtocolError::InvalidPayload {
                    reason: "Cursor size calculation overflowed".to_owned(),
                })?;
            if self.rgba_pixels.len() != expected {
                return Err(ProtocolError::InvalidPayload {
                    reason: format!(
                        "Cursor RGBA pixel length mismatch: expected {expected}, actual {}",
                        self.rgba_pixels.len()
                    ),
                });
            }
        } else if !self.visible && !self.rgba_pixels.is_empty() {
            return Err(ProtocolError::InvalidPayload {
                reason: "A zero-size hidden cursor must not carry pixels".to_owned(),
            });
        }
        Ok(())
    }
}

/// Bidirectional clipboard sync content.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

/// Remote system power and secure key combination actions.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemotePowerAction {
    LockScreen,
    SignOut,
    Restart,
    Shutdown,
    SendCtrlAltDel,
}

/// System control command categories, used by `ControlMessage::SystemControlAck` to report the
/// result of each operation precisely.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum SystemControlKind {
    PrivacyScreen,
    LockRemoteInput,
    MuteHostAudio,
    VirtualDisplay,
    AttachVirtualDisplay,
    DetachVirtualDisplay,
    RestoreDisplays,
    SubscribeDisplay,
    UnsubscribeDisplay,
    PowerAction(RemotePowerAction),
    MicPassthrough,
    DisplayMode,
    DisplayScale,
    ForceRelay,
    SelectAudioOutputDevice,
    SelectAudioInputDevice,
    ColorFormatMutualExclusion,
    LaunchApp,
    HardwareCodec,
    /// Toggles voice intercom through the host's physical/default speakers (mutually exclusive with
    /// virtual microphone passthrough).
    VoiceIntercom,
    /// Passive notification that host keyboard/mouse injection hit system UIPI elevation blocking
    /// (`accepted == false`) or recovered (`accepted == true`).
    InputElevationRequired,
    /// Explicit execution receipt for a request to enable the host's elevated system service
    /// (`ControlMessage::RequestInputElevation`).
    EnableHostService,
    /// Explicit notice that the host's elevated system service is ready and the old non-service
    /// desktop process is about to exit and hand over (the viewer then reconnects automatically
    /// without disruption).
    HostServiceTakeover,
}
