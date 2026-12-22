//! OS and LAN peripheral adapter module: cross-platform persistent clipboard, Wake-on-LAN,
//! multi-slot virtual displays (Windows IddCx / macOS CGVirtualDisplay),
//! three-tier CCD fallback topology restore, real screen-off and the privacy curtain on both sides,
//! a millisecond self-healing watchdog for force-killed processes, virtual microphone routing and a
//! persistent PTY pool.
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

#[cfg(feature = "desktop")]
use nndesk_application::ports::terminal::PersistentTerminalPort;
use nndesk_application::ports::{
    audio::AudioEndpointPort,
    system::{AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort},
};

#[cfg(feature = "desktop")]
pub mod clipboard;
#[cfg(feature = "desktop")]
pub mod clipboard_codec;
#[cfg(feature = "desktop")]
pub mod clipboard_files;
#[cfg(feature = "desktop")]
pub mod clipboard_privacy;
#[cfg(feature = "desktop")]
pub mod clipboard_suppressor;
#[cfg(feature = "desktop")]
pub mod clipboard_worker;
#[cfg(feature = "desktop")]
pub mod linux_power;
#[cfg(feature = "desktop")]
pub mod linux_service;
#[cfg(feature = "desktop")]
pub mod mac_file_promise_drop;
#[cfg(feature = "desktop")]
pub mod mac_pasteboard_promise;
#[cfg(feature = "desktop")]
pub mod mac_power;
#[cfg(feature = "desktop")]
pub mod mac_privacy_curtain;
#[cfg(feature = "desktop")]
pub mod mac_service;
#[cfg(feature = "desktop")]
pub mod mac_virtual_display;
#[cfg(feature = "desktop")]
pub mod mac_window_fit;
#[cfg(feature = "desktop")]
pub mod physical_input_lock;
#[cfg(feature = "desktop")]
pub mod privacy_curtain_artwork;
#[cfg(feature = "desktop")]
pub mod privacy_lifecycle;
#[cfg(feature = "desktop")]
pub mod pty_buffer;
#[cfg(feature = "desktop")]
pub(crate) mod pty_reader;
#[cfg(feature = "desktop")]
pub mod pty_session;
#[cfg(feature = "desktop")]
pub mod state_watchdog;
pub mod unsupported;
#[cfg(feature = "desktop")]
pub mod viewport_ledger;
#[cfg(feature = "desktop")]
pub mod virtual_display;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_ccd;
#[cfg(feature = "desktop")]
pub mod virtual_display_ccd_restore;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_manager;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_state;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_topology;
#[cfg(feature = "desktop")]
pub(crate) mod virtual_display_win;
#[cfg(feature = "desktop")]
pub mod virtual_file_source;
#[cfg(feature = "desktop")]
pub mod win_apps;
#[cfg(feature = "desktop")]
pub mod win_audio_endpoint;
#[cfg(feature = "desktop")]
pub(crate) mod win_audio_state;
#[cfg(feature = "desktop")]
pub(crate) mod win_autostart_sleep;
#[cfg(feature = "desktop")]
pub(crate) mod win_display_ccd_dpi;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_display_ccd_scale;
#[cfg(feature = "desktop")]
pub mod win_display_dpi_state;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_display_dxgi_enum;
#[cfg(feature = "desktop")]
pub mod win_display_mode;
#[cfg(feature = "desktop")]
pub mod win_dpi_awareness;
#[cfg(feature = "desktop")]
pub use win_dpi_awareness::enable_per_monitor_dpi_awareness;
#[cfg(feature = "desktop")]
pub mod mtt_vdd_pool;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_driver_pnp;
#[cfg(feature = "desktop")]
pub mod win_driver_setup;
#[cfg(feature = "desktop")]
pub mod win_drop_target;
#[cfg(feature = "desktop")]
pub mod win_host_ipc;
#[cfg(feature = "desktop")]
pub mod win_idd_driver;
#[cfg(feature = "desktop")]
pub(crate) mod win_idd_ioctl;
#[cfg(feature = "desktop")]
pub mod win_idd_mtt;
#[cfg(feature = "desktop")]
pub mod win_mtt_pnp;
#[cfg(feature = "desktop")]
pub mod win_mtt_settings;
#[cfg(feature = "desktop")]
mod win_mtt_xml;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_policy_config_com;
#[cfg(feature = "desktop")]
pub mod win_power;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_power_audio;
#[cfg(feature = "desktop")]
pub(crate) mod win_power_backend;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_power_win32;
#[cfg(feature = "desktop")]
pub mod win_privacy_curtain;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_privacy_curtain_gui;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_privacy_curtain_render;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_privacy_curtain_wnd;
#[cfg(feature = "desktop")]
pub mod win_service;
#[cfg(feature = "desktop")]
pub mod win_session;
#[cfg(feature = "desktop")]
pub mod win_user_process;
#[cfg(feature = "desktop")]
pub mod win_virtual_file_drop;
#[cfg(feature = "desktop")]
pub mod win_window_discovery;
#[cfg(feature = "desktop")]
pub mod win_window_fit;
pub mod wol;

#[cfg(feature = "desktop")]
pub use clipboard::*;
#[cfg(feature = "desktop")]
pub use linux_power::{
    AlsaMuteBaseline, DualLayerInhibitStatus, LinuxAudioBackend, LinuxAudioBaseline,
    LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor, SessionInhibitProvider,
    linux_host_capabilities, parse_amixer_mute_baseline, parse_pactl_muted_output,
    parse_wpctl_inspect_id, parse_wpctl_muted_output, sanitize_linux_inhibit_reason,
};
#[cfg(feature = "desktop")]
pub use linux_service::{
    LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_IMPORT_ENV_COMMAND,
    LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart, LinuxDisplayEnvDiagnostic,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionChecker,
    LinuxPermissionProbeSnapshot, diagnose_linux_systemd_user_env, escape_desktop_exec_arg,
    escape_systemd_exec_arg, evaluate_linux_permissions, render_systemd_user_unit,
    render_xdg_autostart_desktop, systemd_user_unit_path, xdg_autostart_desktop_path,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_file_promise_drop::is_ns_file_promise_provider_available;
#[cfg(feature = "desktop")]
pub use mac_file_promise_drop::{
    MacFilePromiseSession, MacFilePromiseSpec, PromisedFileWriteReport,
    build_mac_file_promise_specs, infer_macos_uti, write_promised_file,
    write_promised_file_to_path, write_promised_file_with_cancel,
};
#[cfg(feature = "desktop")]
pub use mac_pasteboard_promise::{
    MAC_PASTEBOARD_FILE_URL_UTI, MAC_PASTEBOARD_ORIGIN_UTI, MAC_PASTEBOARD_TRANSIENT_UTI,
    MacPasteboardPromiseManager, MacPasteboardTreeEntry, read_mac_pasteboard_local_files,
};
#[cfg(feature = "desktop")]
pub use mac_power::{
    HostMuteProbe, HostMuteSupportMode, MAC_ASSERTION_TYPE_DISPLAY_SLEEP,
    MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacAudioBaseline, MacAudioTransactionStatus, MacChannelValue,
    MacPowerControl, MacSleepInhibitor, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    list_mac_installed_apps_v2, mac_host_capabilities, mac_privacy_command_revoked,
    parse_stream_configuration_channel_count, probe_default_output_mute_support,
    restore_mac_audio_baseline, restore_mac_audio_transaction, sanitize_mac_assertion_reason,
    should_reprobe_mac_default_after_set_failure,
};
#[cfg(feature = "desktop")]
pub use mac_privacy_curtain::*;
#[cfg(feature = "desktop")]
pub use mac_service::{
    MAC_LAUNCH_AGENT_FILENAME, MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL,
    MAC_SETTINGS_AUDIO_CAPTURE_URL, MAC_SETTINGS_AUDIO_URL, MAC_SETTINGS_PRIVACY_ROOT_URL,
    MAC_SETTINGS_SCREEN_CAPTURE_URL, MacAutoStart, MacPermissionChecker, TccPromptState,
    TccPromptTracker, escape_plist_xml, launch_agent_plist_path, mac_permission_settings_url,
    render_launch_agent_plist,
};
#[cfg(feature = "desktop")]
pub use mac_virtual_display::*;
#[cfg(feature = "desktop")]
pub use mac_window_fit::{
    MAC_AX_MESSAGING_TIMEOUT_SECS, MacWindowFitBackend, decode_mac_window_id, encode_mac_window_id,
};
#[cfg(feature = "desktop")]
pub use mtt_vdd_pool::*;
#[cfg(feature = "desktop")]
pub use physical_input_lock::{
    PhysicalInputLockLedger, PhysicalInputLockService, PhysicalInputOs, SystemBlockInputOs,
    global_physical_input_lock, global_physical_input_lock_ledger,
    install_global_physical_input_executor, retry_global_physical_input_unlock,
};
#[cfg(feature = "desktop")]
pub use privacy_curtain_artwork::*;
#[cfg(feature = "desktop")]
pub use privacy_lifecycle::{
    PRIVACY_TRANSITION_TIMEOUT, PrivacyCompletionDecision, PrivacyLifecycleController,
    PrivacyLifecyclePhase, PrivacyResource, PrivacyResourceLedger, PrivacyStatePushCallback,
    PrivacyStatePushRegistration, PrivacyTransitionToken, notify_privacy_state_push_callbacks,
    register_privacy_state_push_callback, unregister_privacy_state_push_callback,
};
#[cfg(feature = "desktop")]
pub use pty_buffer::{
    ConhostFilterOutcome, ConhostHandshakeFilter, PTY_REATTACH_REDRAW_DELAY,
    PTY_REPLAY_RING_CAPACITY_BYTES, PtyReplayRingBuffer, ResolvedShellSpec, Utf8ChunkAccumulator,
    decorate_shell_program, resolve_shell_spec,
};
#[cfg(feature = "desktop")]
pub use pty_session::{PersistentPtyManager, PtyTeardownObserver, PtyTeardownPhase};
#[cfg(feature = "desktop")]
pub use state_watchdog::*;
pub use unsupported::UnsupportedHostPlatformAdapter;
#[cfg(feature = "desktop")]
pub use viewport_ledger::*;
#[cfg(feature = "desktop")]
pub use virtual_display::*;
#[cfg(feature = "desktop")]
pub use virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS,
    SequentialVirtualFileStream, VirtualFileChunkSource, VirtualFileDescriptor, VirtualFileError,
    VirtualSeekOrigin, VirtualStreamState, sanitize_virtual_file_name,
    validate_virtual_file_descriptors,
};
#[cfg(feature = "desktop")]
pub use win_apps::*;
#[cfg(feature = "desktop")]
pub use win_audio_endpoint::*;
#[cfg(feature = "desktop")]
pub use win_display_mode::{
    COMMON_WINDOWS_DPI_SCALES, DISPLAY_DPI_MEMORY_FILENAME, DisplayRestoreTracker,
    PHYSICAL_DPI_STATE_FILENAME, PHYSICAL_DPI_STATE_SCHEMA_VERSION,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, PersistedPhysicalDpiEntry, PersistedPhysicalDpiState,
    PhysicalDpiRecoveryStore, PhysicalDpiRestoreReport, ResolutionDpiMemory,
    WINDOWS_DPI_SCALE_TABLE, ccd_relative_to_dpi_percent, compute_relative_dpi_scale,
    display_dpi_memory_path, filter_and_sort_display_modes, get_windows_display_scale,
    list_windows_display_modes, physical_display_dpi_state_path, recommended_dpi_for_resolution,
    recover_physical_display_dpi_on_startup, requires_virtual_display_fallback,
    resolve_default_physical_dpi_state_path, restore_windows_display_settings,
    select_closest_physical_mode, set_windows_display_mode, set_windows_display_scale,
};
#[cfg(feature = "desktop")]
pub use win_driver_setup::*;
#[cfg(feature = "desktop")]
pub use win_drop_target::{
    normalized_drop_to_screen_point, resolve_drop_target_dir_at_point,
    resolve_system_default_drop_dir,
};
#[cfg(feature = "desktop")]
pub use win_host_ipc::{
    HOST_CONTROL_PIPE_NAME, HOST_CONTROL_PIPE_SDDL, HostAssistAuthModeDto, HostHardwareCodecDto,
    HostHardwareCodecModeDto, HostIncomingControllerDto, HostServiceAdoptPayload,
    HostServiceConfigPatch, HostServiceRequest, HostServiceResponse, HostServiceSnapshot,
    MAX_HOST_CONTROL_IPC_FRAME_BYTES, PatchValue, decode_host_ipc_frame, decode_host_secret_b64,
    encode_host_ipc_frame, encode_host_secret_b64, endpoint_id_from_ed25519_seed,
    read_host_ipc_frame, send_host_control_request, write_host_ipc_frame,
};
#[cfg(all(feature = "desktop", windows))]
pub use win_host_ipc::{
    create_host_control_pipe_server, verify_host_control_pipe_client,
    verify_host_control_pipe_server,
};
#[cfg(feature = "desktop")]
pub use win_idd_driver::*;
#[cfg(feature = "desktop")]
pub use win_idd_mtt::*;
#[cfg(feature = "desktop")]
pub use win_mtt_pnp::*;
#[cfg(feature = "desktop")]
pub use win_mtt_settings::*;
#[cfg(feature = "desktop")]
pub use win_power::*;
#[cfg(feature = "desktop")]
pub use win_privacy_curtain::*;
#[cfg(all(feature = "desktop", windows))]
pub use win_privacy_curtain_render::{curtain_layout_for_test, render_blackout_curtain_to_bgra};
#[cfg(feature = "desktop")]
pub use win_service::*;
#[cfg(feature = "desktop")]
pub use win_session::*;
#[cfg(feature = "desktop")]
pub use win_user_process::*;
#[cfg(feature = "desktop")]
pub use win_virtual_file_drop::{
    DragOutCompleteCallback, VirtualFileClipboardSession, VirtualFileDragHandle,
    VirtualFileDragOutcome, begin_virtual_file_drag_out, current_os_thread_id,
    encode_file_descriptor_utf16, map_virtual_file_error_to_hresult_code,
    place_virtual_files_on_clipboard, spawn_virtual_file_drag_out,
    spawn_virtual_file_drag_with_runner, unix_secs_to_win32_filetime,
};
#[cfg(all(feature = "desktop", windows))]
pub use win_virtual_file_drop::{create_virtual_file_data_object, create_virtual_file_stream};
#[cfg(feature = "desktop")]
pub use win_window_discovery::WinWindowDiscoveryAdapter;
#[cfg(feature = "desktop")]
pub use win_window_fit::{WindowsWindowFitBackend, rect_from_ltrb, validate_hwnd_id};
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};

/// Builds the unified host power and security control port adapter per the current target OS and
/// feature gates.
pub fn create_host_power_control() -> Arc<dyn HostPowerControlPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(SystemControlAdapter::system())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPowerControl::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPowerControl::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// Builds the unified start-at-login config port adapter per the current target OS and feature
/// gates.
pub fn create_auto_start() -> Arc<dyn AutoStartPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxAutoStart::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// Builds the unified sleep/screen-off inhibition port adapter per the current target OS and
/// feature gates.
pub fn create_sleep_inhibitor() -> Arc<dyn SleepInhibitPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxSleepInhibitor::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// Builds the unified platform system permission probe port adapter per the current target OS and
/// feature gates.
pub fn create_permission_checker() -> Arc<dyn PlatformPermissionPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPermissionChecker::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// Builds the desktop system audio endpoint routing adapter bound to crash-safe persistence in
/// `audio_endpoint_state.json`.
pub fn create_audio_endpoint_port(config_root: &Path) -> Arc<dyn AudioEndpointPort> {
    #[cfg(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    ))]
    {
        Arc::new(WindowsAudioEndpointManager::new(audio_endpoint_state_path(
            config_root,
        )))
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        let _ = config_root;
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// Builds the named persistent terminal session pool adapter based on `portable-pty`.
#[cfg(feature = "desktop")]
pub fn create_persistent_terminal_port() -> Arc<dyn PersistentTerminalPort> {
    Arc::new(PersistentPtyManager::new())
}
