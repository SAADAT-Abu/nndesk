//! NNDesk application layer: every outbound port trait, the shared async task executor, bounded
//! shutdown deadlines, a pure Rust terminal grid and core use case orchestrators.
//!
//! This layer must never depend on concrete network/media/storage/UI adapters, so `nndesk-ui`,
//! `nndesk-desktop` and `nndesk-host` cooperate against contracts.
//!
//! @author kongweiguang

pub mod cursor;
pub mod directory;
pub mod error;
pub mod executor;
pub mod host;
pub mod ports;
pub mod security_command;
pub mod tools;
pub mod viewer;
pub mod window_foreground;

pub use cursor::{
    CommittedCursorPresentation, ConfirmedCursorPresentationIdentity, HostCursorCoordinator,
    ViewerCursorCoordinator, ViewerDecisionContext,
};
pub use directory::{DeviceDirectoryService, ShareTicket};
pub use error::{
    AppError, format_host_media_start_failure, is_graphics_capture_unsupported_reason,
    is_windows_access_denied_reason, strip_redundant_media_error_prefix,
};
pub use executor::{ApplicationTaskExecutor, ShutdownDeadline, TaskHandle, TokioTaskExecutor};
pub use host::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AssistAuthMode, ColorFormatArbitration, CommittedHostMediaProfile,
    DefaultHostAuthVerifier, EffectiveStreamConstraint, HostAuthVerifier,
    HostMediaProfileTransaction, HostSessionConfig, HostSessionOrchestrator, HostSessionRecord,
    SessionTopologySyncState, SessionVirtualDisplaySlots, apply_software_codec_clamp,
    negotiate_stream_for_display, negotiate_stream_parameters, resolve_color_and_hdr_exclusivity,
    resolve_h264_profile_hint,
};
pub use nndesk_domain::{
    AiPromptRole, AudioDeviceBrief, CursorBackendCapabilities, CursorCaptureMode,
    CursorFallbackReason, CursorMode, CursorOverlayPlacement, CursorPresentation,
    CursorRenderDecision, DOMESTIC_STUN_HOSTS, DiagHealthLevel, HostCursorResolution,
    LinkDiagReport, LinkDiagnosis, LinkPathMode, LinkQualityVerdict, LinkRootCause,
    LocalEnvDiagnosis, LocalEnvStatus, MAX_EXTEND_VIRTUAL_DISPLAYS,
    MAX_PERSISTENT_TERMINAL_SESSIONS, MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS,
    NNDESK_DIRECT_PROCESS_NAMES, NatTopologyKind, P2pUpgradePhase, PeerNetEnvSnapshot,
    ProxyDirectTargets, ProxyRuleFlavor, RttStats, TerminalSessionInfo, ViewerCursorDecisionInput,
    VirtualDisplayMode, build_ai_troubleshoot_prompt, build_fake_ip_filter,
    build_local_ai_troubleshoot_prompt, build_proxy_direct_rules, char_pinyin,
    collect_direct_targets, compute_rtt_stats, diagnose_link, diagnose_local_env,
    evaluate_link_quality, ipv6_status_note, matches_app_query, resolve_host_cursor_capture,
    resolve_viewer_cursor_decision, throughput_mbps, to_pinyin_full, to_pinyin_initials,
};
pub use nndesk_protocol::{
    AppCatalogEntryV2, AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload,
    CodecCapabilities, ControlMessage, CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate,
    CursorStateUpdate, CursorStreamScope, DisplayDescriptor, DisplayModeDescriptor,
    FEAT_APPS_CATALOG_V2, FEAT_CURSOR_PRESENTATION, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT,
    FEAT_REMOTE_FILE_OFFER, FEAT_WEBRTC_SIGNAL, FileBrowserFrame, HostPlatformCapabilities,
    IdrReason, InstalledAppDescriptor, KNOWN_FEATURE_BITS, KeyState, MAX_DIAG_PROBE_PAYLOAD_BYTES,
    MacKeyMapping, MacKeyboardLayout, MacModifierTarget, MobileViewportFitParams, ModifierFlags,
    ModifierMappingPolicy, MouseButton, NormalizedCoord, OfferedRemoteFile, PROTOCOL_VERSION,
    PeerCapabilitiesExtInfo, ReliableInputEvent, RemoteFsEntry, RemoteFsEntryKind,
    RemotePowerAction, RemoteTerminalFrame, StreamNegotiation, SystemControlKind,
    WEBRTC_BULK_MUX_PREFIX_SIZE, WEBRTC_CHUNK_HEADER_SIZE, WEBRTC_DC_BULK, WEBRTC_DC_CTRL,
    WEBRTC_DC_MEDIA, WEBRTC_MAX_CHUNK_BYTES, WEBRTC_MAX_CHUNK_PAYLOAD, WEBRTC_MAX_MESSAGE_BYTES,
    WebRtcChannelKind, WebRtcChunkHeader, WebRtcReassembler, WebRtcSignalKind, WinScancode,
    compute_auth_proof_digest, compute_frame_delay_ms, decode_webrtc_bulk_mux,
    encode_webrtc_bulk_mux, fill_xorshift64_payload, hid, split_webrtc_message, xorshift64_payload,
};
pub use ports::{
    audio::AudioEndpointPort,
    media::{CursorObservation, normalize_cursor_coord},
    storage::{
        clean_peer_display_name, clean_peer_display_name_for_os, default_device_display_name,
        is_placeholder_device_name,
    },
    system::MobileViewportFitOutcome,
    terminal::{PersistentTerminalPort, TerminalOutputChunk},
    update::{UpdatePhase, UpdateStatusSnapshot, normalize_version_tag},
    window_capture::*,
};
pub use security_command::{
    SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandCredential,
    SecurityCommandOutcome, SecurityCommandTicket, SecurityCompensationCallback,
    SecurityCompensationOutcome, active_security_command_count, clear_security_resource_ownership,
    compensate_privacy_mode_to_prior_mode, compensate_security_command_if_revoked,
    compensate_security_command_if_revoked_with_ticket, ensure_platform_security_effect_allowed,
    record_platform_security_effect_outcome, register_security_command,
    revoke_security_commands_for_owner, run_security_command, run_security_command_with_cancel,
    security_resource_has_owner, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
};
pub use tools::{
    ClipboardDelivery, DEFAULT_SCROLLBACK_LINES, FileTransferService, PortForwardService,
    SendBytesOptions, TerminalCell, TerminalCellFlags, TerminalColor, TerminalCursor,
    TerminalScreenGrid, clipboard_payload_len, deliver_clipboard_control,
};
pub use viewer::{
    OLD_TRANSPORT_MICRO_TIMEOUT, ViewerConnectRequest, ViewerSessionOrchestrator,
    ViewerSessionSnapshot,
};
pub use window_foreground::{
    ForegroundFacts, WindowRelationFacts, WindowRelationRole, classify_window_relation,
    is_owned_effective_foreground, is_transient_popup, relation_allows_parent_input,
};
