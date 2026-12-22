//! Media and I/O port traits: screen capture, hardware/software video codecs, audio capture and
//! playback, keyboard/mouse injection and multi-slot virtual displays.
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_domain::{
    AudioDeviceBrief, ChromaSubsampling, ColorDepth, CursorCaptureMode, VideoCodecKind,
    VirtualDisplayMode,
};
use nndesk_protocol::{
    CursorBitmap, CursorShapeUpdate, DisplayDescriptor, ReliableInputEvent, VideoFrameHeader,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// Information about a capturable physical or virtual display on this machine (including the real
/// EDID monitor model and system DPI scale percentage).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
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

impl Default for DisplayInfo {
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

impl DisplayInfo {
    /// Returns the effective system DPI scale (prefers `dpi_scale_percent`, falling back to
    /// `scale_percent` or `100` when unset).
    pub fn effective_dpi_scale_percent(&self) -> u16 {
        if self.dpi_scale_percent > 0 {
            self.dpi_scale_percent
        } else if self.scale_percent > 0 {
            self.scale_percent
        } else {
            100
        }
    }

    /// Converts to the protocol layer `DisplayDescriptor` so it can be broadcast directly via
    /// `ControlMessage::DisplayTopology`.
    pub fn to_descriptor(&self) -> DisplayDescriptor {
        let dpi = self.effective_dpi_scale_percent();
        DisplayDescriptor {
            id: self.id,
            name: self.name.clone(),
            model_name: self.model_name.clone(),
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            x: self.x,
            y: self.y,
            is_primary: self.is_primary,
            is_virtual: self.is_virtual,
            scale_percent: if self.scale_percent > 0 {
                self.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }

    /// Restores an application-layer `DisplayInfo` from a protocol-layer `DisplayDescriptor`.
    pub fn from_descriptor(desc: &DisplayDescriptor) -> Self {
        let dpi = desc.effective_dpi_scale_percent();
        Self {
            id: desc.id,
            name: desc.name.clone(),
            model_name: desc.model_name.clone(),
            width: desc.width,
            height: desc.height,
            refresh_hz: desc.refresh_hz,
            x: desc.x,
            y: desc.y,
            is_primary: desc.is_primary,
            is_virtual: desc.is_virtual,
            scale_percent: if desc.scale_percent > 0 {
                desc.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }
}

/// Pixel storage format of captured and decoded frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8,
    Nv12,
    P010,
    Yuv444,
    I420,
}

/// Dirty rectangle of a screen change (for partial update encoding and rendering optimization).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Latest cursor metadata from the capture side, used for the 0ms local hardware cursor overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorInfo {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_update: Option<CursorShapeUpdate>,
}

/// Maps pixel coordinates within a display to `0..=65535`, safely clamping negative values,
/// out-of-range values and zero sizes.
///
/// Uses `extent - 1` as the denominator to match the existing reverse input mapping, with integer
/// rounding to avoid floating-point DPI drift.
pub fn normalize_cursor_coord(coord: i32, extent: u32) -> u16 {
    if extent <= 1 || coord <= 0 {
        return 0;
    }
    let max_coord = extent - 1;
    if coord as u32 >= max_coord {
        return u16::MAX;
    }
    let numerator = coord as u64 * u64::from(u16::MAX) + u64::from(max_coord / 2);
    (numerator / u64::from(max_coord)) as u16
}

/// Zero-copy observation snapshot for the new cursor pipeline; the old `CursorInfo` stays unchanged
/// so existing adapters keep compiling.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorObservation {
    pub x_norm: u16,
    pub y_norm: u16,
    pub visible: bool,
    pub shape_id: u64,
    pub shape: Option<Arc<CursorBitmap>>,
    /// Only records capture-side observations; negotiation state changes must advance the epoch
    /// through `HostCursorCoordinator::commit_capture_mode`.
    pub capture_mode: Option<CursorCaptureMode>,
}

/// Result of capturing one screen frame (the CPU buffer or GPU handle index is carried by the
/// concrete adapter).
#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub data: Vec<u8>,
    pub cursor: Option<CursorInfo>,
}

/// Three explicit results of a non-blocking/short-timeout screen grab; a static picture returns
/// `Unchanged` to enter the low-frequency keepalive state.
#[derive(Clone, Debug)]
pub enum CaptureOutcome {
    Frame(CapturedFrame),
    Unchanged,
    /// DXGI hit an invalidated desktop handle caused by the secure desktop/UAC/resolution switch,
    /// telling the pipeline to rebuild the capturer immediately.
    AccessLost,
}

/// Self-injection marker shared across adapters, so the input hook can also filter window scaling
/// keys.
pub const NNDESK_INJECTED_EXTRA_INFO: usize = 0x4E4E_4453;

/// Video encoder hot reconfiguration parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub bitrate_kbps: u32,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub intra_refresh: bool,
}

/// H.264 encoding profile negotiation hint: switch to `ConstrainedBaseline` when the peer only has
/// limited decoders such as OpenH264 software decoding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum H264ProfileHint {
    #[default]
    High,
    ConstrainedBaseline,
}

/// Metadata summary after a frame is encoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedPacketMeta {
    pub is_keyframe: bool,
    pub encode_time_us: u32,
    pub is_hdr10: bool,
    pub is_chroma_444: bool,
}

/// Encoded data packet of a single frame sent to the decoder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

/// Presentable frame output by the decoder.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub decode_time_us: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub data: Vec<u8>,
}

/// Carrier of a real Opus / PCM audio frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioFrame {
    pub seq: u32,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
    pub payload: Vec<u8>,
}

/// Creation spec of a virtual display (extended virtual display slot or exclusive super display).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplaySpec {
    pub slot: u8,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub make_primary: bool,
    pub mode: VirtualDisplayMode,
}

impl Default for VirtualDisplaySpec {
    fn default() -> Self {
        Self {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }
}

impl VirtualDisplaySpec {
    /// Builds an extended virtual display spec for the given slot (`0..3`).
    pub const fn extend(slot: u8, width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot,
            width,
            height,
            refresh_hz,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }

    /// Builds an exclusive super display spec (taking over rendering as the main desktop).
    pub const fn super_screen(width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot: 0,
            width,
            height,
            refresh_hz,
            make_primary: true,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        }
    }
}

/// Restore handle of an active virtual display, carrying the slot and mode so it can be detached
/// individually or the crash watchdog can restore the physical topology exactly.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayHandle {
    pub display_id: u16,
    pub slot: u8,
    pub mode: VirtualDisplayMode,
    pub token: String,
}

impl VirtualDisplayHandle {
    /// Builds a virtual display handle with the default extended slot 0, for lightweight
    /// implementations and test doubles.
    pub fn new(display_id: u16, token: impl Into<String>) -> Self {
        Self {
            display_id,
            slot: 0,
            mode: VirtualDisplayMode::Extend,
            token: token.into(),
        }
    }

    /// Builds a virtual display handle with an explicit slot and mode.
    pub fn with_slot_mode(
        display_id: u16,
        slot: u8,
        mode: VirtualDisplayMode,
        token: impl Into<String>,
    ) -> Self {
        Self {
            display_id,
            slot,
            mode,
            token: token.into(),
        }
    }

    /// Extracts the underlying display device name from the handle's compound token (e.g.
    /// `slot=0;device=\\.\DISPLAY2`).
    ///
    /// Design intent: across Windows DXGI/GDI and macOS topology refreshes, `display_id` is
    /// reordered dynamically with the system's active output list,
    /// and the stable device name token lets the orchestration layer realign the real `display_id`,
    /// preventing false "not found" reports when detaching virtual displays.
    pub fn device_name(&self) -> Option<&str> {
        let trimmed = self.token.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(dev) = trimmed
            .split(';')
            .find_map(|segment| segment.trim().strip_prefix("device=").map(str::trim))
        {
            return (!dev.is_empty()).then_some(dev);
        }
        (!trimmed.starts_with("slot=")).then_some(trimmed)
    }
}

/// Screen capture port (implemented by DXGI Desktop Duplication / ScreenCaptureKit / PipeWire / X11
/// and others).
pub trait ScreenCapturer: Send {
    /// Enumerates every physical and virtual display on the host.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError>;

    /// Switches the target capture display; the next frame after a hot switch should trigger an IDR
    /// sync.
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError>;

    /// Grabs the next frame non-blocking or with a short timeout; returns
    /// `Ok(CaptureOutcome::Unchanged)` when the picture has not changed.
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError>;

    /// Pulls the latest cursor shape update cached during `Unchanged` cycles where only the cursor
    /// changed.
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }

    /// Returns the backend short label the capturer is actually using (e.g. `"DXGI"` / `"GDI"` /
    /// `"SCK"`), for honest reporting in diagnostics and telemetry.
    fn backend_label(&self) -> Option<&'static str> {
        None
    }

    /// Returns the capturer's actual cursor mode; older adapters default conservatively to
    /// `Excluded` with no reliable metadata.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// Attempts to hot-switch the cursor capture mode and returns the real value; older adapters
    /// refuse the change by default without erroring.
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(self.cursor_capture_mode())
    }
}

/// Video encoder strategy port (implemented by Windows MF MFT / native NVENC / VideoToolbox /
/// OpenH264 and others).
pub trait VideoEncoder: Send {
    /// Returns the video standard of the encoder.
    fn kind(&self) -> VideoCodecKind;

    /// Returns whether the encoder currently runs on the GPU hardware acceleration path.
    fn is_hardware(&self) -> bool;

    /// Hot-updates resolution, frame rate, bitrate or chroma config, without interrupting the
    /// existing session where possible.
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError>;

    /// Dynamically hints the H.264 profile constraint from the peer's decoding capabilities.
    fn set_h264_profile_hint(&mut self, _hint: H264ProfileHint) {}

    /// Returns the encoding config the backend actually negotiated; `None` means the planned
    /// candidate config is kept.
    /// Design: hardware encoders may silently downgrade 4:4:4/10-bit to NV12, so upper layers must
    /// go by the real negotiated values.
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        None
    }

    /// Marks the next frame to force an IDR keyframe with VPS/SPS/PPS, for packet loss recovery or
    /// display switch sync.
    fn request_keyframe(&mut self);

    /// Encodes one captured frame into the caller's reusable `out` buffer, returning timing and
    /// keyframe metadata.
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError>;
}

/// Video decoder strategy port (D3D11VA / VideoToolbox / VA-API / OpenH264 software fallback).
pub trait VideoDecoder: Send {
    /// Returns the video standard the decoder supports.
    fn kind(&self) -> VideoCodecKind;

    /// Returns whether the decoder currently runs on the hardware acceleration path.
    fn is_hardware(&self) -> bool;

    /// Decodes a single video frame; may return `Ok(None)` if the reference frames for this input
    /// are not yet complete.
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError>;

    /// Decodes a single video frame, preferring to reuse the caller's `dst_bgra` frame buffer so
    /// the hardware decode hot path does not heap-allocate an 8-33 MiB BGRA buffer per frame;
    /// when returning `Ok(Some(frame))`, the implementation should move ownership of the reused
    /// buffer into `frame.data`; the default falls back to calling `decode`.
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        let _ = dst_bgra;
        self.decode(packet)
    }

    /// Clears the decoder's internal reference frame buffer, so a new IDR is accepted immediately
    /// after a display switch or reconnect.
    fn flush(&mut self);

    /// Consumes one urgent IDR keyframe recovery signal reported internally by the underlying
    /// decoder.
    fn take_idr_request(&mut self) -> bool {
        false
    }
}

/// Host system audio capture port (WASAPI Loopback and others; with no output device it must never
/// silently fall back to capturing the physical microphone).
pub trait AudioCapturer: Send {
    /// Returns the sample rate (typically 48000 Hz).
    fn sample_rate(&self) -> u32;

    /// Returns the channel count (typically 2).
    fn channels(&self) -> u8;

    /// Grabs the next audio frame, returning `Ok(None)` when it times out with no data.
    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError>;

    /// Enumerates the selectable system output loopback devices (an empty list by default).
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// Hot-switches the target capture device (`None` means the system default output device).
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// Viewer low-latency audio playback port (real Opus decoding + adaptive JitterBuffer + cpal
/// playback).
pub trait AudioPlayer: Send {
    /// Submits one audio frame for playback.
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError>;

    /// Toggles local mute without destroying the audio device.
    fn set_muted(&mut self, muted: bool);

    /// Sets the playback volume (`0.0..=1.0`).
    fn set_volume(&mut self, volume: f32);

    /// Enumerates the audio output devices available locally.
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// Hot-switches the local playback output device (`None` means the system default output
    /// device).
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// Host keyboard/mouse event injection port (SendInput scan codes + Unicode + raw relative mouse).
pub trait InputInjector: Send {
    /// Injects key, click, wheel, Unicode or release-all-modifiers events delivered on the reliable
    /// channel.
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError>;

    /// Injects normalized absolute mouse movement in desktop mode.
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError>;

    /// Injects unaccelerated relative deltas in game mouse lock mode.
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError>;

    /// Hot-updates the host display topology (resyncing the coordinate mapping baseline after a
    /// display switch, DPI change, virtual display activation or physical restore).
    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}

    /// Consumes and resets the "topology needs resync" flag the input injector raised during
    /// position verification (default `false`).
    fn take_topology_resync_requested(&mut self) -> bool {
        false
    }

    /// Forcibly releases every modifier that might be stuck (Shift/Ctrl/Alt/Win).
    fn release_all_modifiers(&mut self) -> Result<(), AppError>;

    /// Binds the unique session ownership identifier of a desktop connection, so the shared input
    /// coordinator can tell concurrent desktop and standalone app connections apart.
    fn set_input_owner_session(&mut self, _session_id: nndesk_domain::SessionId, _generation: u64) {
    }
}

/// Lifecycle management port for multi-slot virtual displays (extended virtual displays and super
/// display).
pub trait VirtualDisplayPort: Send + Sync {
    /// Creates or updates a virtual display slot at the client's request.
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError>;

    /// Attaches or hot-updates the given virtual display by slot (delegates to `create_or_activate`
    /// by default).
    fn attach_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.create_or_activate(spec)
    }

    /// Detaches and restores a single virtual display slot handle (delegates to
    /// `restore_physical_topology` by default).
    fn detach_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restore_physical_topology(handle)
    }

    /// Fallback detach of orphaned/pre-existing virtual displays not registered in the current
    /// session's slot table (such as a driver default display or one left by an external tool).
    ///
    /// Constraint: only call after confirming the target `display_id` belongs to no other active
    /// session and the current topology really has a matching virtual display;
    /// returns `AppError::NotFound` by default to stay backward compatible with lightweight test
    /// doubles.
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        _device_name: &str,
    ) -> Result<(), AppError> {
        Err(AppError::NotFound(format!(
            "Active virtual display #{display_id} not found"
        )))
    }

    /// Restores the given virtual display handle and the original physical primary display
    /// topology.
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError>;

    /// Emergency restore of every virtual display NNDesk created, so an abnormal disconnect cannot
    /// leave the user's physical display black.
    fn restore_all(&self) -> Result<(), AppError>;

    /// Takes the old-to-new device name mapping produced by underlying PnP restarts since the last
    /// call (empty by default, for lightweight doubles).
    ///
    /// Design: after a real virtual display driver restarts, `\\.\DISPLAY#` is reordered as a
    /// whole, so the orchestrator must sync stored handle tokens
    /// before the next topology alignment; otherwise old names would mismatch the new topology or
    /// leave handles stuck on invalid names.
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}
