//! Plane 0 highest-priority reliable control stream messages and length-prefixed `postcard`
//! encoding (v3 contract).
//!
//! Helper value types moved to `control_types` and extended capability types live in `control_ext`;
//! they are re-exported here so existing paths keep working.
//!
//! **postcard iron rule**: enum variant order is the wire tag, so existing variants and struct
//! fields must never be added, removed or changed;
//! new capabilities may only append variants at the end of `ControlMessage`; an older peer that
//! sees an unknown variant skips that frame in the transport layer.
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, AudioDeviceBrief, DeviceOs, PeerNetEnvSnapshot, PrivacyScreenMode, StreamProfile,
    VirtualDisplayMode,
};
use serde::{Deserialize, Serialize};

pub use crate::control_ext::{
    AppCatalogEntryV2, AppIconPayload, AppLaunchStatus, AppWindowInputEvent, AppWindowPauseReason,
    FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2, FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_CURSOR_PRESENTATION,
    FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE, FEAT_REMOTE_FILE_OFFER,
    FEAT_STANDALONE_APP, FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH,
    FEAT_STANDALONE_LIVE_PREVIEW, FEAT_SYSTEM_CONTROL_TRACKED_ACK, FEAT_TRAVERSAL_V2,
    FEAT_WEBRTC_SIGNAL, KNOWN_FEATURE_BITS, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES,
    MAX_DIAG_PROBE_PAYLOAD_BYTES, MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MobileViewportFitParams, OfferedRemoteFile, P2pUpgradeMessage,
    PeerCapabilitiesExtInfo, PunchMode, RemoteAppWindowCommand, RemoteAppWindowDescriptor,
    RemoteAppWindowKind, RemoteAppWindowState, VirtualClipboardTopItem, VirtualClipboardTreeEntry,
    WebRtcSignalKind, fill_xorshift64_payload, negotiate_virtual_files_offer_for_peer,
    validate_wire_virtual_relative_path, xorshift64_payload,
};
pub use crate::control_types::{
    AuthMethod, AuthProof, ClipboardPayload, CodecCapabilities, CursorShapeUpdate,
    DisplayDescriptor, DisplayModeDescriptor, HandshakeHello, HostPlatformCapabilities, IdrReason,
    InstalledAppDescriptor, RemotePowerAction, StreamNegotiation, SystemControlKind,
};
pub use crate::cursor::{
    CursorBitmap, CursorPresentationUpdate, CursorStateUpdate, CursorStreamScope,
    MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
};
use crate::{error::ProtocolError, input::ReliableInputEvent};

/// Size cap for a single Plane 0 control frame (4 MiB): enough for large clipboard images and
/// cursor images while preventing OOM.
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// 0-based `postcard` discriminant of the last known `ControlMessage` variant.
/// Bump it every time a new variant is appended, so `try_decode_control_frame_tolerant` can tell
/// "unknown newer variant" apart from "corrupt payload inside a known variant".
pub const MAX_CONTROL_MESSAGE_DISCRIMINANT: u32 = 75;
const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 0 reliable control message enum, encoded as a 4-byte big-endian length prefix +
/// `postcard`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello(HandshakeHello),
    AuthChallenge {
        nonce: [u8; 32],
        methods: Vec<AuthMethod>,
    },
    AuthResponse(AuthProof),
    AuthResult {
        accepted: bool,
        reason: Option<String>,
        granted_mode: AccessMode,
    },
    NegotiateStream(StreamNegotiation),
    UpdateProfile(StreamProfile),
    RequestIdr {
        display_id: u16,
        reason: IdrReason,
    },
    DisplayTopology(Vec<DisplayDescriptor>),
    SwitchDisplay {
        display_id: u16,
    },
    RequestVirtualDisplay {
        width: u32,
        height: u32,
        refresh_hz: u16,
        make_primary: bool,
    },
    /// Attaches or updates a virtual display by slot (up to 3 extended virtual displays and 5
    /// physical + virtual total, or exclusive super display mode).
    AttachVirtualDisplay {
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
        mode: VirtualDisplayMode,
    },
    /// Detaches and destroys the virtual display with the given `display_id`, without affecting
    /// other attached virtual displays or the primary.
    DetachVirtualDisplay {
        display_id: u16,
    },
    RestoreDisplays,
    /// Multi-display windows over one connection: subscribe to a separate video stream for an extra
    /// display within the same session.
    SubscribeDisplay {
        display_id: u16,
        profile: StreamProfile,
    },
    /// Unsubscribes a display's video stream when its split-out window closes, without
    /// disconnecting the main session or triggering auto-lock.
    UnsubscribeDisplay {
        display_id: u16,
    },
    CursorShape(CursorShapeUpdate),
    InputReliable(ReliableInputEvent),
    ClipboardUpdate(ClipboardPayload),
    PrivacyScreen {
        enabled: bool,
    },
    LockRemoteInput {
        locked: bool,
    },
    PowerAction(RemotePowerAction),
    SessionClosing {
        reason: String,
    },
    Ping {
        seq: u64,
        client_ts_us: u64,
    },
    Pong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
    },
    MuteHostAudio {
        muted: bool,
    },
    HostInfo {
        host_os: DeviceOs,
        host_name: String,
        capabilities: HostPlatformCapabilities,
    },
    SystemControlAck {
        action: SystemControlKind,
        accepted: bool,
        detail: Option<String>,
    },
    SetPrivacyMode {
        mode: PrivacyScreenMode,
    },
    SetRestoreHostAudio {
        restore_on_disconnect: bool,
    },
    /// Toggles passthrough injection of the viewer's local microphone into the host's paired
    /// virtual sound card (refused without one, never downgraded to speakers).
    SetMicPassthrough {
        enabled: bool,
    },
    SetHardwareCodec {
        enabled: bool,
    },
    ListDisplayModes {
        display_id: u16,
    },
    DisplayModesList {
        display_id: u16,
        modes: Vec<DisplayModeDescriptor>,
    },
    SetDisplayMode {
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    SetDisplayScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// Adjusts the system DPI scale of a remote display (100% / 125% / 150% / 175% / 200%).
    SetDisplayDpiScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// Forces an encrypted secure relay connection (Relay) for this remote session only, to ease
    /// packet loss and stutter on weak cross-network links.
    SetForceRelay {
        enabled: bool,
    },
    /// Hot-switches the output device the host loops back for system audio capture (`None` follows
    /// the system default playback device).
    SelectAudioOutputDevice {
        device_id: Option<String>,
    },
    /// Hot-switches the input/virtual sound card device on the host that receives the injected
    /// viewer microphone (`None` auto-selects the default virtual mic).
    SelectAudioInputDevice {
        device_id: Option<String>,
    },
    /// Notification that the host's audio output/input device hot-plug list changed.
    AudioDevicesUpdated {
        output_devices: Vec<AudioDeviceBrief>,
        input_devices: Vec<AudioDeviceBrief>,
    },
    ListInstalledApps,
    InstalledAppsList {
        apps: Vec<InstalledAppDescriptor>,
    },
    LaunchRemoteApp {
        name: String,
        executable_path: String,
        args: Vec<String>,
    },
    /// Toggles the explicit voice intercom channel in which the viewer speaks live through the
    /// host's speakers (mutually exclusive with `SetMicPassthrough`).
    SetVoiceIntercom {
        enabled: bool,
    },
    /// Asks the host to install or enable the elevated system service to lift UIPI / secure desktop
    /// keyboard and mouse input blocking
    /// (the receipt uses the structured `SystemControlKind::EnableHostService` or
    /// `SystemControlKind::HostServiceTakeover`).
    RequestInputElevation,
    // ===== v3 extension variants (append only after this point; the sender must first confirm the
    // peer's `feature_bits` declare support) =====
    /// Extended capability handshake: each side sends once after `NegotiateStream`, declaring
    /// feature bits, real hardware encoding state and capture backend.
    PeerCapabilitiesExt {
        feature_bits: u64,
        hw_encode: bool,
        capture_backend: String,
    },
    /// Transparent link diagnostic probe request: the viewer sends a send timestamp, the expected
    /// echo size and uplink speed-test padding.
    DiagProbeRequest {
        probe_id: u64,
        client_send_us: u64,
        echo_bytes: u32,
        uplink_payload: Vec<u8>,
    },
    /// Transparent link diagnostic probe response: echoes the timestamp with a snapshot of the
    /// host's network/capture environment and downlink speed-test padding.
    DiagProbeResponse {
        probe_id: u64,
        client_send_us: u64,
        host_env: PeerNetEnvSnapshot,
        downlink_payload: Vec<u8>,
    },
    /// The host copied files: the viewer can mount virtual files for local paste/drag-out (content
    /// pulled on demand over Plane 3).
    RemoteFilesOffered {
        offer_id: u64,
        files: Vec<OfferedRemoteFile>,
    },
    /// Mobile asks the host to fit its foreground window to the phone canvas in place (or
    /// `force_restore_all` restores every window at once).
    MobileViewportFitRequest {
        enabled: bool,
        canvas_width_pt: u32,
        canvas_height_pt: u32,
        device_pixel_ratio_x100: u16,
        is_tablet: bool,
        font_zoom_delta: i8,
        force_restore_all: bool,
    },
    /// Host window fit receipt (`user_overridden` means someone at the host dragged it manually and
    /// geometry control was handed back).
    MobileViewportFitAck {
        active: bool,
        user_overridden: bool,
        detail: Option<String>,
    },
    /// Requests the host's enhanced app catalog (with English names, running state and window
    /// titles, for pinyin/initials search).
    ListAppsCatalogV2,
    /// The host's enhanced app catalog response.
    AppsCatalogV2 {
        apps: Vec<AppCatalogEntryV2>,
    },
    /// WebRTC P2P upgrade signalling (SDP / ICE candidates / upgrade ready / fall back to relay);
    /// the browser is always the offerer.
    WebRtcSignal {
        kind: WebRtcSignalKind,
        payload: String,
        mid: Option<String>,
        mline_index: Option<u16>,
    },
    /// Bidirectional virtual file and folder tree clipboard offer (symmetric C<->H; `withdrawn =
    /// true` or an empty list withdraws the remote virtual file mount).
    ClipboardVirtualFilesOffer {
        offer_id: u64,
        withdrawn: bool,
        top_items: Vec<VirtualClipboardTopItem>,
        entries: Vec<VirtualClipboardTreeEntry>,
        total_file_count: Option<u32>,
        total_bytes: Option<u64>,
    },
    /// Out-of-band P2P upgrade signalling may only be sent to peers that declared the matching
    /// capability bit.
    P2pUpgradeSignal(P2pUpgradeMessage),
    SessionReconnectClaim {
        logical_session_id: uuid::Uuid,
        session_generation: u64,
    },
    GetAppIcons {
        paths: Vec<String>,
    },
    AppIconsResponse {
        icons: Vec<AppIconPayload>,
    },
    AppLaunchOrAttach {
        request_id: u64,
        app_id: String,
        executable_path: String,
        args: Vec<String>,
        target_window_id: Option<u64>,
    },
    AppLaunchResult {
        request_id: u64,
        status: AppLaunchStatus,
        windows: Vec<RemoteAppWindowDescriptor>,
        message: Option<String>,
    },
    AppWindowCatalogUpdate {
        windows: Vec<RemoteAppWindowDescriptor>,
    },
    AppWindowStreamBound {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        width: u32,
        height: u32,
        dpi_scale_percent: u16,
    },
    AppWindowCommand {
        window_id: u64,
        generation: u64,
        command: RemoteAppWindowCommand,
    },
    AppWindowInput {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        event: AppWindowInputEvent,
    },
    AppWindowPauseNotice {
        window_id: u64,
        generation: u64,
        reason: AppWindowPauseReason,
    },
    AppCancelLaunch {
        request_id: u64,
    },
    AppReattach {
        request_id: u64,
        app_id: String,
        executable_path: String,
    },
    ListStandaloneApps {
        request_id: u64,
    },
    StandaloneApps {
        request_id: u64,
        apps: Vec<AppCatalogEntryV2>,
        error: Option<String>,
    },
    /// Privacy screen mode request with an operation sequence number (only sent to newer peers that
    /// declare `FEAT_SYSTEM_CONTROL_TRACKED_ACK`).
    TrackedSetPrivacyMode {
        mode: PrivacyScreenMode,
        request_seq: u64,
    },
    /// Physical keyboard/mouse lock request with an operation sequence number (only sent to newer
    /// peers that declare `FEAT_SYSTEM_CONTROL_TRACKED_ACK`).
    TrackedLockRemoteInput {
        locked: bool,
        request_seq: u64,
    },
    /// Sequenced system control receipt: returns the mode actually applied, the real state of the
    /// physical input lock and the recovery responsibility, for the viewer to reconcile.
    SystemControlAckTracked {
        action: SystemControlKind,
        request_seq: u64,
        accepted: bool,
        effective_privacy_mode: PrivacyScreenMode,
        input_locked: bool,
        recovery_pending: bool,
        detail: Option<String>,
    },
    /// Standalone app input with a continuous input epoch; only used after both sides negotiate
    /// `FEAT_STANDALONE_INPUT_EPOCH`.
    AppWindowInputEpoch {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        input_epoch: u64,
        event: AppWindowInputEvent,
    },
    /// Cursor capture/presentation migration notice (discriminant 74), only sent to peers declaring
    /// the new capability.
    CursorPresentationChanged(CursorPresentationUpdate),
    /// Per-stream cursor position, visibility and shape state (discriminant 75).
    CursorState(CursorStateUpdate),
}

impl ControlMessage {
    /// Returns the extension feature bit this message depends on (`0` for base messages), so the
    /// sender can gate on the peer's `feature_bits`
    /// and avoid sending older peers extension variants they cannot decode.
    pub fn required_feature_bit(&self) -> u64 {
        match self {
            Self::DiagProbeRequest { .. } | Self::DiagProbeResponse { .. } => FEAT_DIAG_PROBE,
            Self::RemoteFilesOffered { .. } => FEAT_REMOTE_FILE_OFFER,
            Self::MobileViewportFitRequest { .. } | Self::MobileViewportFitAck { .. } => {
                FEAT_MOBILE_VIEWPORT_FIT
            }
            Self::ListAppsCatalogV2 | Self::AppsCatalogV2 { .. } => FEAT_APPS_CATALOG_V2,
            Self::WebRtcSignal { .. } => FEAT_WEBRTC_SIGNAL,
            Self::ClipboardVirtualFilesOffer { .. } => FEAT_BIDIR_VIRTUAL_FILE_TREE,
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer { .. }
                | P2pUpgradeMessage::TraversalV2Answer { .. }
                | P2pUpgradeMessage::TraversalV2Plan { .. }
                | P2pUpgradeMessage::TraversalV2Ready { .. },
            ) => FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2,
            Self::P2pUpgradeSignal(_) => FEAT_OOB_P2P_UPGRADE,
            Self::GetAppIcons { .. } | Self::AppIconsResponse { .. } => FEAT_APP_ICONS,
            Self::ListStandaloneApps { .. } | Self::StandaloneApps { .. } => {
                FEAT_STANDALONE_APP_CATALOG
            }
            Self::SessionReconnectClaim { .. }
            | Self::AppLaunchOrAttach { .. }
            | Self::AppLaunchResult { .. }
            | Self::AppWindowCatalogUpdate { .. }
            | Self::AppWindowStreamBound { .. }
            | Self::AppWindowCommand { .. }
            | Self::AppWindowInput { .. }
            | Self::AppWindowPauseNotice { .. }
            | Self::AppCancelLaunch { .. }
            | Self::AppReattach { .. } => FEAT_STANDALONE_APP,
            Self::TrackedSetPrivacyMode { .. }
            | Self::TrackedLockRemoteInput { .. }
            | Self::SystemControlAckTracked { .. } => FEAT_SYSTEM_CONTROL_TRACKED_ACK,
            Self::AppWindowInputEpoch { .. } => FEAT_STANDALONE_INPUT_EPOCH,
            Self::CursorPresentationChanged(_) | Self::CursorState(_) => FEAT_CURSOR_PRESENTATION,
            _ => 0,
        }
    }

    /// Payload budget shared by encoding and decoding, bounding single images and batch sizes to
    /// prevent catalog request amplification.
    fn validate_extension_limits(&self) -> Result<(), ProtocolError> {
        let check = |actual: usize, max: usize| {
            if actual > max {
                Err(ProtocolError::PayloadTooLarge { max, actual })
            } else {
                Ok(())
            }
        };
        match self {
            Self::GetAppIcons { paths } => {
                check(paths.len(), MAX_APP_ICONS)?;
                paths
                    .iter()
                    .try_for_each(|path| check(path.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppIconsResponse { icons } => {
                check(icons.len(), MAX_APP_ICONS)?;
                for icon in icons {
                    check(icon.path.len(), MAX_APP_PATH_BYTES)?;
                    check(icon.png_bytes.len(), MAX_APP_ICON_BYTES)?;
                }
                Ok(())
            }
            Self::AppReattach {
                app_id,
                executable_path,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)
            }
            Self::AppLaunchOrAttach {
                app_id,
                executable_path,
                args,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)?;
                check(args.len(), 128)?;
                args.iter()
                    .try_for_each(|arg| check(arg.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppLaunchResult { windows, .. } | Self::AppWindowCatalogUpdate { windows } => {
                check(windows.len(), 256)
            }
            Self::AppWindowInput {
                event: AppWindowInputEvent::Text { text },
                ..
            }
            | Self::AppWindowInputEpoch {
                event: AppWindowInputEvent::Text { text },
                ..
            } => check(text.len(), 64 * 1024),
            Self::DiagProbeRequest {
                echo_bytes,
                uplink_payload,
                ..
            } => {
                check(uplink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES)?;
                check(*echo_bytes as usize, MAX_DIAG_PROBE_PAYLOAD_BYTES)
            }
            Self::DiagProbeResponse {
                downlink_payload, ..
            } => check(downlink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES),
            Self::ClipboardVirtualFilesOffer {
                top_items, entries, ..
            } => {
                check(top_items.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                check(entries.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                for top in top_items {
                    validate_wire_virtual_relative_path(&top.name)?;
                    if top.name.contains('/') {
                        return Err(ProtocolError::InvalidPayload {
                            reason: format!(
                                "Top-level virtual clipboard entry names must not contain slashes: {}",
                                top.name
                            ),
                        });
                    }
                }
                for entry in entries {
                    validate_wire_virtual_relative_path(&entry.relative_path)?;
                }
                Ok(())
            }
            Self::CursorShape(cursor) => cursor.validate(),
            Self::CursorState(cursor) => cursor
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload { reason }),
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::Offer {
                    direct_candidates, ..
                }
                | P2pUpgradeMessage::Answer {
                    direct_candidates, ..
                },
            ) => {
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "The direct connection candidate address is empty".to_owned(),
                        });
                    }
                    check(candidate.len(), crate::control_ext::MAX_CANDIDATE_BYTES)?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::Abort { reason, .. }) => {
                check(reason.len(), MAX_P2P_UPGRADE_REASON_BYTES)
            }
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer {
                    profile,
                    direct_candidates,
                    ..
                }
                | P2pUpgradeMessage::TraversalV2Answer {
                    profile,
                    direct_candidates,
                    ..
                },
            ) => {
                if profile.observed_public_addrs.len() > nndesk_domain::MAX_OBSERVED_PUBLIC_ADDRS {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "Too many NAT observed addresses".to_owned(),
                    });
                }
                for addr in &profile.observed_public_addrs {
                    if addr.port() == 0
                        || addr.ip().is_unspecified()
                        || addr.ip().is_multicast()
                        || addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
                    {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "Invalid NAT observed address".to_owned(),
                        });
                    }
                }
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "The direct connection candidate address is empty".to_owned(),
                        });
                    }
                    check(candidate.len(), crate::control_ext::MAX_CANDIDATE_BYTES)?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV2Plan { plan, .. }) => plan
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload {
                    reason: reason.to_owned(),
                }),
            _ => Ok(()),
        }
    }
}

/// Encodes a `ControlMessage` as a wire frame with a 4-byte big-endian length prefix, enforcing the
/// size cap.
pub fn encode_control_frame(message: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    message.validate_extension_limits()?;
    let payload =
        postcard::to_allocvec(message).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Decodes a `ControlMessage` from a complete single-frame byte slice, rejecting truncation and
/// trailing bytes.
pub fn decode_control_frame(bytes: &[u8]) -> Result<ControlMessage, ProtocolError> {
    match try_decode_control_frame(bytes)? {
        Some((message, consumed)) if consumed == bytes.len() => Ok(message),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "The control frame has extra trailing bytes: consumed {consumed}, total length {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: expected_frame_len(bytes),
            actual: bytes.len(),
        }),
    }
}

/// Non-destructive decode attempt for streaming buffers: a partial frame returns `Ok(None)`, a
/// complete one returns `Ok(Some((msg, consumed)))`.
pub fn try_decode_control_frame(
    bytes: &[u8],
) -> Result<Option<(ControlMessage, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let message: ControlMessage = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    message.validate_extension_limits()?;
    Ok(Some((message, total)))
}

/// Tolerant streaming decode for mixed old and new versions: same as `try_decode_control_frame`,
/// but when a complete frame holds
/// an enum tag this side does not know (a variant the newer peer appended at the end; `postcard`
/// reports `DeserializeBadEnum`),
/// it returns `Ok(Some((None, consumed)))` so the caller skips exactly `consumed` bytes and logs a
/// warning, never dropping the whole session.
///
/// Constraint: an oversized length prefix and codec errors other than truncation are still returned
/// as `Err`, so genuinely corrupt data is never swallowed as an unknown variant.
pub fn try_decode_control_frame_tolerant(
    bytes: &[u8],
) -> Result<Option<(Option<ControlMessage>, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let payload = &bytes[LENGTH_PREFIX_BYTES..total];
    match postcard::from_bytes::<ControlMessage>(payload) {
        Ok(message) => {
            message.validate_extension_limits()?;
            Ok(Some((Some(message), total)))
        }
        // Note: the `Visitor::visit_u64` that `serde_derive` generates for enums calls
        // `de::Error::invalid_value` on an out-of-range discriminant, which `postcard` 1.x maps to
        // `SerdeDeCustom` rather than `DeserializeBadEnum`;
        // so a leading LEB128 discriminant `> MAX_CONTROL_MESSAGE_DISCRIMINANT` must also be
        // checked to let unknown newer variants through while rejecting corrupt payloads of known
        // ones.
        Err(postcard::Error::DeserializeBadEnum | postcard::Error::SerdeDeCustom)
            if peek_postcard_varint_u32(payload)
                .is_some_and(|tag| tag > MAX_CONTROL_MESSAGE_DISCRIMINANT) =>
        {
            Ok(Some((None, total)))
        }
        Err(err) => Err(ProtocolError::Codec(err.to_string())),
    }
}

/// Reads the LEB128 `u32` enum discriminant at the start of a `postcard` payload without allocating
/// (at most 5 bytes).
fn peek_postcard_varint_u32(payload: &[u8]) -> Option<u32> {
    let mut out = 0_u32;
    for (i, &byte) in payload.iter().take(5).enumerate() {
        let low = u32::from(byte & 0x7F);
        if i == 4 && (byte & 0xF0) != 0 {
            return None;
        }
        out |= low << (7 * i);
        if (byte & 0x80) == 0 {
            return Some(out);
        }
    }
    None
}

/// Computes the full frame length indicated by the length prefix, so error messages report the
/// exact expected value.
fn expected_frame_len(bytes: &[u8]) -> usize {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        LENGTH_PREFIX_BYTES
    } else {
        let len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
        LENGTH_PREFIX_BYTES.saturating_add(len)
    }
}
