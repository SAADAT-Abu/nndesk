//! NNDesk wire protocol layer (v3): zero-allocation video frame header, low-latency datagrams,
//! reliable control frames and high-throughput bulk stream contracts.
//!
//! Must never contain any I/O, async runtime or UI dependency.
//!
//! @author kongweiguang

pub mod auth;
pub mod bulk;
pub mod control;
pub mod control_ext;
pub mod control_types;
pub mod cursor;
pub mod datagram;
pub mod error;
pub mod frame;
pub mod hid;
pub mod input;
pub mod webrtc_chunk;

pub use auth::compute_auth_proof_digest;
pub use bulk::{
    BulkChannelKind, BulkFrame, DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES, FileBrowserFrame,
    FileTransferFrame, MAX_BULK_FRAME_BYTES, PortForwardFrame, RemoteFsEntry, RemoteFsEntryKind,
    RemoteTerminalFrame, decode_bulk_frame, encode_bulk_frame, try_decode_bulk_frame,
};
pub use control::{
    AppCatalogEntryV2, AppIconPayload, AppLaunchStatus, AppWindowInputEvent, AppWindowPauseReason,
    AuthMethod, AuthProof, ClipboardPayload, CodecCapabilities, ControlMessage, CursorBitmap,
    CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
    DisplayDescriptor, DisplayModeDescriptor, FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2,
    FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_CURSOR_PRESENTATION, FEAT_DIAG_PROBE,
    FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE, FEAT_REMOTE_FILE_OFFER, FEAT_STANDALONE_APP,
    FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH, FEAT_STANDALONE_LIVE_PREVIEW,
    FEAT_SYSTEM_CONTROL_TRACKED_ACK, FEAT_TRAVERSAL_V2, FEAT_WEBRTC_SIGNAL, HandshakeHello,
    HostPlatformCapabilities, IdrReason, InstalledAppDescriptor, KNOWN_FEATURE_BITS,
    MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES, MAX_CONTROL_FRAME_BYTES,
    MAX_CONTROL_MESSAGE_DISCRIMINANT, MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
    MAX_DIAG_PROBE_PAYLOAD_BYTES, MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MobileViewportFitParams, OfferedRemoteFile, P2pUpgradeMessage,
    PeerCapabilitiesExtInfo, PunchMode, RemoteAppWindowCommand, RemoteAppWindowDescriptor,
    RemoteAppWindowKind, RemoteAppWindowState, RemotePowerAction, StreamNegotiation,
    SystemControlKind, VirtualClipboardTopItem, VirtualClipboardTreeEntry, WebRtcSignalKind,
    decode_control_frame, encode_control_frame, fill_xorshift64_payload,
    negotiate_virtual_files_offer_for_peer, try_decode_control_frame,
    try_decode_control_frame_tolerant, validate_wire_virtual_relative_path, xorshift64_payload,
};
pub use datagram::DatagramPacket;
pub use error::ProtocolError;
pub use frame::{
    APP_PROTOCOL_ALPN, FrameFlags, MAX_DATAGRAM_BYTES, MAX_VIDEO_PAYLOAD_BYTES, PROTOCOL_ALPN,
    PROTOCOL_VERSION, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec,
    compute_frame_delay_ms,
};
pub use hid::{
    MacKeyMapping, MacKeyboardLayout, MacModifierTarget, ModifierMappingPolicy, WinScancode,
};
pub use input::{KeyState, ModifierFlags, MouseButton, NormalizedCoord, ReliableInputEvent};
pub use nndesk_domain::{
    AudioDeviceBrief, CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation,
    LinkDiagReport, MAX_PERSISTENT_TERMINAL_SESSIONS, NatTopologyKind, PeerNetEnvSnapshot,
    TerminalSessionInfo, VirtualDisplayMode,
};
pub use webrtc_chunk::{
    WEBRTC_BULK_MUX_PREFIX_SIZE, WEBRTC_CHUNK_HEADER_SIZE, WEBRTC_DC_BULK, WEBRTC_DC_CTRL,
    WEBRTC_DC_MEDIA, WEBRTC_MAX_CHUNK_BYTES, WEBRTC_MAX_CHUNK_PAYLOAD,
    WEBRTC_MAX_CHUNKS_PER_MESSAGE, WEBRTC_MAX_MESSAGE_BYTES, WebRtcChannelKind, WebRtcChunkHeader,
    WebRtcReassembler, decode_webrtc_bulk_mux, encode_webrtc_bulk_mux, split_webrtc_message,
};
