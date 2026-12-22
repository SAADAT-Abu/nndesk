//! NNDesk domain layer: pure domain models, explicit state machines, invariants and security rules,
//! with zero runtime/I/O/platform dependencies.
//!
//! @author kongweiguang

pub mod cursor;
pub mod device;
pub mod diagnostics;
pub mod diagnostics_eval;
pub mod diagnostics_local;
pub mod diagnostics_rules;
pub mod error;
pub mod nat_profile;
pub mod pinyin;
pub mod registration;
pub mod security;
pub mod session;
pub mod stream;
pub mod terminal;
pub mod transfer;
pub mod traversal_policy;
pub mod virtual_display_classify;

pub use cursor::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorOverlayPlacement,
    CursorPresentation, CursorRenderDecision, HostCursorResolution, ViewerCursorDecisionInput,
    resolve_host_cursor_capture, resolve_viewer_cursor_decision,
};
pub use device::{
    Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus, EndpointIdentity,
    MAX_QUICK_LAUNCH_APPS, MAX_QUICK_LAUNCH_PRESETS, MacAddress, QuickAppLaunchMode,
    QuickLaunchApp, QuickLaunchPreset, WakeOnLanConfig,
};
pub use diagnostics::{
    LinkDiagReport, LinkPathMode, NatTopologyKind, PeerNetEnvSnapshot, RttStats, compute_rtt_stats,
    throughput_mbps,
};
pub use diagnostics_eval::{
    DiagHealthLevel, LinkDiagnosis, LinkQualityVerdict, LinkRootCause, diagnose_link,
    evaluate_link_quality, ipv6_status_note,
};
pub use diagnostics_local::{
    LocalEnvDiagnosis, LocalEnvStatus, build_local_ai_troubleshoot_prompt, diagnose_local_env,
};
pub use diagnostics_rules::{
    AiPromptRole, DOMESTIC_STUN_HOSTS, NNDESK_DIRECT_PROCESS_NAMES, ProxyDirectTargets,
    ProxyRuleFlavor, build_ai_troubleshoot_prompt, build_fake_ip_filter, build_proxy_direct_rules,
    collect_direct_targets,
};
pub use error::{DomainError, DomainErrorCode};
pub use nat_profile::{
    FilteringBehavior, MAX_OBSERVED_PUBLIC_ADDRS, MappingBehavior, NatProfile, PortAllocation,
};
pub use pinyin::{char_pinyin, matches_app_query, to_pinyin_full, to_pinyin_initials};
pub use registration::{RegistrationError, RegistrationErrorKind};
pub use security::{
    AccessDecision, AccessPolicy, BruteForceGuard, BruteForceRecord,
    GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT, GLOBAL_BASE_LOCKOUT_SECS, GLOBAL_FAILURE_DECAY_SECS,
    GLOBAL_MAX_LOCKOUT_SECS, MAX_TRACKED_PEER_RECORDS, PinRotationPolicy, TemporaryPin,
    TrustRecord,
};
pub use session::{RemoteSession, SessionGeneration, SessionId, SessionPhase, SessionTransition};
pub use stream::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, CursorMode,
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS,
    MIN_STREAM_BITRATE_KBPS, P2pUpgradePhase, PrivacyScreenMode, QualityPreset, StreamProfile,
    TelemetrySnapshot, TransportPathKind, VideoCodecKind, VirtualDisplayMode,
};
pub use terminal::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS, MIN_TERMINAL_COLS,
    MIN_TERMINAL_ROWS, TerminalSessionInfo, validate_terminal_dimensions,
};
pub use transfer::{
    DEFAULT_TRANSFER_CHUNK_SIZE, MAX_TRANSFER_CHUNK_SIZE, PortForwardDirection, PortMappingRule,
    PortProtocol, TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec,
};
pub use traversal_policy::{
    PunchRole, TraversalPlan, TraversalStrategy, plan_traversal, predicted_ports_for_peer,
};
pub use virtual_display_classify::{
    DISPLAY_MONITOR_ACTIVE_FLAG, DxgiRawOutputMeta, GdiMonitorRecord, MS_BASIC_RENDER_DEVICE_ID,
    MS_BASIC_RENDER_VENDOR_ID, VirtualDisplayDriverKind, classify_virtual_driver,
    is_microsoft_basic_render_adapter, select_active_gdi_monitor,
    select_two_pass_dxgi_device_names, should_include_dxgi_adapter_output,
};
