//! 无头被控端完整运行组合根（`HeadlessHostRuntime`）。
//!
//! @author kongweiguang

#[path = "headless_host_config.rs"]
mod config;
#[path = "headless_host_sessions.rs"]
mod sessions;

pub use config::{
    CodecProbeOverride, HeadlessHostConfig, detect_host_platform_capabilities,
    resolve_assist_auth_mode,
};
use config::{format_peer_ticket_summary, spawn_maintenance_tasks};
use std::sync::RwLock as StdRwLock;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioEndpointPort, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, SecretVault, SettingsStore},
        system::{HostPowerControlPort, SleepInhibitPort},
        transport::LanDiscovery,
    },
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HostHardwareCodecDto, NodeIdentityStore, OwnerKind,
    SqliteDeviceRepository, SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore,
    UnattendedPasswordStore, create_permission_checker,
};
use nndesk_media::{
    CaptureFactory, HardwareCodecGuardState, InputInjectorFactory, IsolatedCodecProbeOutcome,
    current_guard_state_snapshot, has_audio_capture_endpoint, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint, probe_local_codecs, probe_local_codecs_isolated,
    set_hardware_codec_user_enabled, software_only_codec_probe_report,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
    VideoDisplayBackpressureHub,
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    cloud_sync::HostCloudSyncManager,
    host_file_security::{
        create_headless_power_and_viewport_control, detect_is_system_service_process,
    },
    host_prefs::{HostRuntimePrefs, map_dto_auth_mode},
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn, RunningHostSession, SessionPumpDeps},
    shared_peer::{
        current_device_os, display_infos_to_descriptors, generate_pin_entropy,
        resolve_effective_device_name,
    },
    terminal_ipc::RemoteTerminalBackend,
};

pub(super) const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 无头服务仅在发现开关与外部接入开关同时开启时广播；发现开关同时门控广播，关闭时只停广播并保留被动会话。
pub const fn should_advertise_lan(enable_lan_discovery: bool, allow_incoming: bool) -> bool {
    enable_lan_discovery && allow_incoming
}

/// 冷启动复用 `attach_to_transport` 已建立的被动会话，仅在策略允许时开启广播，禁止广播时不重复建会话。
pub async fn initialize_lan_advertising(
    discovery: &dyn LanDiscovery,
    settings: &AppSettings,
) -> Result<(), AppError> {
    if !should_advertise_lan(
        settings.enable_lan_discovery,
        settings.access_policy.allow_incoming,
    ) {
        return Ok(());
    }
    discovery
        .start_advertising(&settings.device_name, current_device_os())
        .await
}

/// 统一 IPC 热更新的广播动作，并显式返回失败供调用方记录。
pub async fn sync_lan_advertising(
    discovery: &dyn LanDiscovery,
    device_name: &str,
    enable_lan_discovery: bool,
    allow_incoming: bool,
) -> Result<(), AppError> {
    if should_advertise_lan(enable_lan_discovery, allow_incoming) {
        discovery
            .start_advertising(device_name, current_device_os())
            .await
    } else {
        discovery.stop_advertising().await
    }
}

/// 生产级无头被控端运行实例。
pub struct HeadlessHostRuntime {
    pub(crate) layout: DataDirLayout,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) identity_store: NodeIdentityStore,
    pub(crate) password_store: UnattendedPasswordStore,
    pub(crate) virtual_display: Arc<dyn VirtualDisplayPort>,
    pub(crate) system_virtual_display: Option<Arc<SystemVirtualDisplayPort>>,
    pub(super) headless_display: crate::headless_display_guard::HeadlessDisplayGuard,
    pub(super) video_backpressure_hub: Arc<VideoDisplayBackpressureHub>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub(super) sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    pub(super) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    pub(crate) lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) cloud_sync: Option<Arc<HostCloudSyncManager>>,
    pub(crate) loopback_only: bool,
    pub(crate) allow_file_transfer: Arc<AtomicBool>,
    pub(crate) prefer_hardware_encoder: Arc<AtomicBool>,
    /// 硬编偏好单调代次；探测仅在捕获代次仍当前时允许发布任何运行态。
    pub(crate) codec_pref_generation: AtomicU64,
    /// 启动配置原始硬件编码偏好（不随运行期临时回退变化，供重测时防止误启用）。
    pub(crate) configured_prefer_hardware_encoder: bool,
    /// 最近一次权威探测/热切换发布的硬件编解码状态缓存，供 `GetSnapshot` 0ms 非阻塞克隆。
    pub(crate) hardware_codec_status: Arc<StdRwLock<HostHardwareCodecDto>>,
    /// 串行化控制面配置事务（`validate_request -> 持久化/运行时应用 -> confirm_applied`），
    /// 故意与 `codec_mutation_lock` 分离，避免 15s 后台硬编探测阻塞 2s 超时的配置同步。
    pub(crate) config_tx_lock: Arc<AsyncMutex<()>>,
    /// 串行化全部配置/运行时偏好写入与硬件编解码重测，避免并发修改互相覆盖状态、偏好快照或临时文件。
    pub(crate) codec_mutation_lock: Arc<AsyncMutex<()>>,
    /// 记录当前已派发但尚未释放 `codec_mutation_lock` 的后台硬编探测数量，配合条件唤醒消除控制面微竞态。
    pub(crate) codec_probe_inflight: AtomicU64,
    pub(crate) codec_probe_settled: tokio::sync::Notify,
    pub(crate) codec_probe_override: Option<CodecProbeOverride>,
    pub(crate) preferred_virtual_mic: Arc<StdRwLock<Option<String>>>,
    pub(crate) runtime_prefs: std::sync::Mutex<HostRuntimePrefs>,
    pump_deps: SessionPumpDeps,
    pub(crate) initial_pin: String,
    pub(crate) unattended_secret_loaded: bool,
    pub(super) cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    pub(crate) active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    /// 已接纳但仍在握手或首帧验证启动阶段的连接处理任务队列；停机时先收束再清空会话。
    pub(super) accepted_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    pub(super) shutdown_completed: AtomicBool,
}

/// 在无头宿主组合根启动前安装共享 `WinSendInputWorker` 作为物理输入锁执行器。
#[cfg(windows)]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    let worker = nndesk_media::shared_win_sendinput_worker();
    nndesk_infrastructure::install_global_physical_input_executor(worker).map_err(AppError::from)
}

#[cfg(not(windows))]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    Ok(())
}

impl HeadlessHostRuntime {
    /// 完整初始化并启动无头被控端服务。
    pub async fn start(
        runtime: &tokio::runtime::Handle,
        config: HeadlessHostConfig,
    ) -> Result<Arc<Self>, AppError> {
        ensure_physical_input_executor_installed()?;
        let device_repo = Arc::new(SqliteDeviceRepository::open(
            config.layout.devices_db_path(),
        )?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&config.layout));
        let mut settings: AppSettings = settings_store.load().await?;
        let effective_name = resolve_effective_device_name(&settings.device_name);
        if settings.revision > 0 && settings.device_name != effective_name {
            let expected_rev = settings.revision;
            settings.device_name = effective_name.clone();
            if let Ok(saved) = settings_store
                .save_if_revision_matches(&settings, expected_rev)
                .await
            {
                settings = saved;
            }
        } else {
            settings.device_name = effective_name;
        }

        let vault = match config.master_key_provider {
            Some(provider) => Arc::new(EncryptedSecretVault::new(
                config.layout.vault_path(),
                provider,
            )),
            None => Arc::new(EncryptedSecretVault::with_keyring_and_fallback(
                &config.layout,
            )),
        };
        let vault_port: Arc<dyn SecretVault> = vault.clone();
        let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
        let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
        let seed = identity_store.load_or_create_seed().await?;

        let persisted_prefs = HostRuntimePrefs::load_from_root(config.layout.root());
        let has_virtual_display = config.virtual_display.is_some()
            || config.system_virtual_display.is_some()
            || cfg!(any(target_os = "windows", target_os = "macos"));
        let (virtual_display, system_virtual_display): (
            Arc<dyn VirtualDisplayPort>,
            Option<Arc<SystemVirtualDisplayPort>>,
        ) = match (config.virtual_display, config.system_virtual_display) {
            (Some(vdisp), maybe_sys) => (vdisp, maybe_sys),
            (None, Some(sys_vdisp)) => {
                let trait_vdisp: Arc<dyn VirtualDisplayPort> = sys_vdisp.clone();
                (trait_vdisp, Some(sys_vdisp))
            }
            (None, None) => {
                let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(
                    nndesk_infrastructure::virtual_display_state_path(config.layout.root()),
                ));
                if !config.loopback_only
                    && let Err(err) = sys_vdisp.startup_self_heal()
                {
                    warn!(
                        "The headless host failed to restore the previous virtual display state in the startup self-check: {err}"
                    );
                }
                let trait_vdisp: Arc<dyn VirtualDisplayPort> = sys_vdisp.clone();
                (trait_vdisp, Some(sys_vdisp))
            }
        };
        if let Some(ref sys_vdisp) = system_virtual_display {
            sys_vdisp.set_preferred_driver(persisted_prefs.preferred_virtual_display.clone());
        }
        if !config.loopback_only {
            nndesk_infrastructure::configure_global_state_watchdog_dir(
                config.layout.root().to_path_buf(),
            );
            if let Some(ref sys_vdisp) = system_virtual_display {
                nndesk_infrastructure::bind_privacy_virtual_display_port(Some(Arc::clone(
                    sys_vdisp,
                )));
            }
        }
        let clipboard: Option<Arc<SystemClipboardPort>> = Some(
            config
                .clipboard
                .unwrap_or_else(|| Arc::new(SystemClipboardPort::system())),
        );
        let is_system_service = config.follow_input_desktop || detect_is_system_service_process();
        let owner_kind = if is_system_service {
            OwnerKind::HostService
        } else {
            OwnerKind::UserWorker
        };
        let (system_control, viewport_fit): (
            Arc<dyn HostPowerControlPort>,
            Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
        ) = match config.power_control_override {
            Some(port) => (port, None),
            None => match config.system_control {
                Some(adapter) => {
                    #[cfg(windows)]
                    {
                        let ledger_path =
                            nndesk_infrastructure::resolve_shared_viewport_ledger_path(Some(
                                config.layout.root(),
                            ))
                            .ok();
                        let ctrl =
                            Arc::new(nndesk_infrastructure::HostViewportFitController::for_owner(
                                owner_kind,
                                ledger_path,
                            ));
                        if !config.loopback_only {
                            let _ = ctrl.startup_self_heal();
                        }
                        (
                            Arc::new(adapter.with_viewport_fit_controller(Arc::clone(&ctrl))),
                            Some(ctrl),
                        )
                    }
                    #[cfg(not(windows))]
                    {
                        (Arc::new(adapter), None)
                    }
                }
                None => {
                    let (power, ctrl) = create_headless_power_and_viewport_control(
                        config.layout.root(),
                        owner_kind,
                        config.loopback_only,
                    );
                    (power, Some(ctrl))
                }
            },
        };

        let hardware_codec_user_enabled = persisted_prefs.hardware_codec_enabled;
        let configured_prefer_hw = config.prefer_hardware_encoder;
        let effective_hw_pref = configured_prefer_hw && hardware_codec_user_enabled;
        let codec_outcome: IsolatedCodecProbeOutcome = if !config.loopback_only {
            set_hardware_codec_user_enabled(hardware_codec_user_enabled);
            let root = config.layout.root().to_path_buf();
            tokio::task::spawn_blocking(move || probe_local_codecs_isolated(Some(&root), false))
                .await
                .map_err(|err| {
                    AppError::Internal(format!("Isolated background probing of this computer's codec capabilities failed: {err}"))
                })?
        } else if !effective_hw_pref {
            let guard_state = if !hardware_codec_user_enabled {
                HardwareCodecGuardState::DisabledByUser
            } else if !configured_prefer_hw {
                HardwareCodecGuardState::DisabledByPolicy
            } else {
                HardwareCodecGuardState::DisabledByCli
            };
            IsolatedCodecProbeOutcome {
                report: software_only_codec_probe_report(),
                guard_state,
                freshly_tripped_fault: false,
            }
        } else {
            let report = probe_local_codecs();
            let guard_state = if report.has_hardware_encoder() || report.has_hardware_decoder() {
                HardwareCodecGuardState::Active {
                    hw_encoder: report.has_hardware_encoder(),
                    hw_decoder: report.has_hardware_decoder(),
                }
            } else {
                match current_guard_state_snapshot() {
                    state @ (HardwareCodecGuardState::TrippedByDriverFault(_)
                    | HardwareCodecGuardState::ProbeUnavailable { .. }
                    | HardwareCodecGuardState::DisabledByEnv
                    | HardwareCodecGuardState::DisabledByCli
                    | HardwareCodecGuardState::DisabledByPolicy
                    | HardwareCodecGuardState::DisabledByUser) => state,
                    _ => HardwareCodecGuardState::SoftwareOnlyNoHardware,
                }
            };
            IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            }
        };
        let codec_report = codec_outcome.report.clone();
        let resolved_prefer_hw = effective_hw_pref
            && (codec_report.has_hardware_encoder() || config.encoder_override.is_some());
        let displays_override = config.displays_override.clone();
        let displays: Vec<DisplayInfo> = match config.displays_override {
            Some(overridden) => overridden,
            None => CaptureFactory::enumerate_displays().unwrap_or_default(),
        };
        let display_descriptors = display_infos_to_descriptors(&displays);

        let startup_relay_hint = if config.loopback_only {
            nndesk_transport::CustomRelayHint::default()
        } else {
            let saved_session_raw = vault
                .load_secret(crate::cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
                .ok()
                .flatten();
            crate::cloud_sync::extract_startup_custom_relay_hint(
                saved_session_raw.as_deref(),
                &settings.relay_policy,
            )
        };

        let mut ep_config = if config.loopback_only {
            EndpointConfig::loopback().with_secret_key(*seed)
        } else {
            EndpointConfig::default()
                .with_secret_key(*seed)
                .with_relay_policy(settings.relay_policy.clone())
                .with_custom_relay_hint(startup_relay_hint)
                .with_mdns(false)
                // 系统服务控制面管道需在 ~1s 内就绪供桌面端接管，中继在后台持续异步重连，不在此长时间阻塞。
                .with_online_timeout(Duration::from_secs(1))
        };
        ep_config.accept_standalone_app =
            cfg!(windows) && crate::session_vclip_bridge::is_windows_interactive_desktop_session();
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = if !config.loopback_only {
            match MdnsLanDiscovery::attach_to_transport(&endpoint, LanDiscoveryConfig::default())
                .await
            {
                Ok(mdns) => {
                    if let Err(err) = initialize_lan_advertising(mdns.as_ref(), &settings).await {
                        warn!("Headless host mDNS broadcast initialization failed: {err}");
                    }
                    Some(mdns)
                }
                Err(err) => {
                    warn!(
                        "Headless host mDNS discovery initialization failed; continuing in degraded mode: {err}"
                    );
                    None
                }
            }
        } else {
            None
        };

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let orchestrator = Arc::new(
            HostSessionOrchestrator::new(
                settings.access_policy.clone(),
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                Some(Arc::clone(&virtual_display)),
            )?
            .with_interactive_desktop(crate::host_net_diag::standalone_app_authorized)
            .with_clock(Arc::new(Utc::now)),
        );

        let unattended_secret_loaded = match vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
        {
            Ok(Some(raw_secret)) if !raw_secret.is_empty() => {
                orchestrator.set_unattended_secret(Some(raw_secret));
                true
            }
            Ok(_) => false,
            Err(err) => {
                warn!(
                    "Failed to load the unattended challenge key from the encrypted Vault: {err}"
                );
                false
            }
        };

        let effective_auth_mode = resolve_assist_auth_mode(
            config
                .assist_auth_mode
                .or_else(|| persisted_prefs.assist_auth_mode.map(map_dto_auth_mode)),
            settings.access_policy.allow_unattended,
            unattended_secret_loaded,
        );
        orchestrator.set_assist_auth_mode(effective_auth_mode);
        orchestrator.set_keep_virtual_displays_on_disconnect(
            persisted_prefs.keep_virtual_displays_on_disconnect,
        );

        let terminal_enabled = !matches!(
            config.terminal_backend,
            RemoteTerminalBackend::Disabled { .. }
        );
        let platform_capabilities = config.platform_capabilities_override.unwrap_or_else(|| {
            let mut caps = system_control.capabilities();
            caps.supports_virtual_display = caps.supports_virtual_display && has_virtual_display;
            caps.supports_system_audio =
                config.enable_audio_capture && has_audio_capture_endpoint();
            caps.supports_clipboard = clipboard.is_some();
            caps.supports_mic_passthrough = has_paired_virtual_mic_endpoint();
            caps.supports_voice_intercom = has_audio_playback_endpoint();
            caps.supports_remote_terminal = terminal_enabled;
            if caps.missing_permissions.is_empty() {
                caps.missing_permissions = create_permission_checker()
                    .check_permissions()
                    .missing_permissions;
            }
            caps
        });
        orchestrator.set_platform_capabilities(platform_capabilities);

        let initial_pin = orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?
            .code()
            .to_owned();

        let file_transfer = Arc::new(FileTransferService::new());
        let capturer_factory: CapturerFactoryFn = config.capturer_factory.unwrap_or_else(|| {
            Arc::new(|display_id, pool| {
                CaptureFactory::create(Some(display_id), pool).map(|(_, cap)| cap)
            })
        });
        let injector_factory: InjectorFactoryFn = config
            .injector_factory
            .unwrap_or_else(|| Arc::new(InputInjectorFactory::create));

        let preferred_virtual_mic = Arc::new(StdRwLock::new(
            persisted_prefs.preferred_virtual_audio.clone(),
        ));
        let effective_allow_file_transfer =
            config.allow_file_transfer && persisted_prefs.allow_file_transfer;
        let pump_deps = SessionPumpDeps {
            config_root: Some(config.layout.root().to_path_buf()),
            is_system_service,
            viewport_fit,
            orchestrator: Arc::clone(&orchestrator),
            file_transfer,
            clipboard,
            system_control: Arc::clone(&system_control),
            audio_endpoint: config.audio_endpoint.clone(),
            preferred_virtual_mic: Arc::clone(&preferred_virtual_mic),
            terminal_backend: config.terminal_backend,
            default_profile: settings.default_profile.clone(),
            displays: displays.clone(),
            displays_override,
            download_dir: config.layout.root().join("downloads"),
            allow_file_transfer: effective_allow_file_transfer,
            prefer_hardware_encoder: resolved_prefer_hw,
            // 保留原始配置偏好；入站会话构建 effective_deps 时再与运行期 hw_enabled 动态叠加，
            // 避免启动期临时软件回退永久锁死同进程后续重测恢复的显存零拷贝能力。
            prefer_vram_zero_copy: config.prefer_vram_zero_copy,
            enable_audio_capture: config.enable_audio_capture,
            capturer_factory,
            injector_factory,
            encoder_override: config.encoder_override.clone(),
        };

        let cloud_sync = match HostCloudSyncManager::new(
            runtime.clone(),
            Arc::clone(&vault),
            Arc::clone(&endpoint),
            Arc::clone(&orchestrator),
            settings.access_policy.clone(),
            persisted_prefs.allow_same_account,
            settings.device_name.clone(),
        ) {
            Ok(mgr) => Some(mgr),
            Err(err) => {
                warn!(
                    "Failed to initialize the headless host cloud sync manager; degrading to LAN/ticket-only mode: {err}"
                );
                None
            }
        };

        let allow_file_transfer = Arc::new(AtomicBool::new(effective_allow_file_transfer));
        let prefer_hardware_encoder = Arc::new(AtomicBool::new(resolved_prefer_hw));
        let initial_hardware_codec = crate::control_ipc::codec::host_hardware_codec_dto(
            &codec_outcome.guard_state,
            hardware_codec_user_enabled,
            configured_prefer_hw,
            codec_outcome.freshly_tripped_fault,
        );
        let host = Arc::new(Self {
            layout: config.layout,
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            virtual_display,
            headless_display: crate::headless_display_guard::HeadlessDisplayGuard::new(
                system_virtual_display.clone(),
            ),
            video_backpressure_hub: VideoDisplayBackpressureHub::new(),
            system_virtual_display,
            audio_endpoint: config.audio_endpoint,
            sleep_inhibitor: config.sleep_inhibitor,
            system_control,
            endpoint,
            lan_discovery,
            orchestrator,
            cloud_sync: cloud_sync.clone(),
            loopback_only: config.loopback_only,
            allow_file_transfer,
            prefer_hardware_encoder,
            codec_pref_generation: AtomicU64::new(0),
            configured_prefer_hardware_encoder: configured_prefer_hw,
            hardware_codec_status: Arc::new(StdRwLock::new(initial_hardware_codec)),
            config_tx_lock: Arc::new(AsyncMutex::new(())),
            codec_mutation_lock: Arc::new(AsyncMutex::new(())),
            codec_probe_inflight: AtomicU64::new(0),
            codec_probe_settled: tokio::sync::Notify::new(),
            codec_probe_override: config.codec_probe_override.clone(),
            preferred_virtual_mic,
            runtime_prefs: std::sync::Mutex::new(persisted_prefs),
            pump_deps,
            initial_pin,
            unattended_secret_loaded,
            cancel: CancellationToken::new(),
            accept_task: AsyncMutex::new(None),
            active_sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            accepted_tasks: std::sync::Mutex::new(Vec::new()),
            shutdown_completed: AtomicBool::new(false),
        });
        // 统一启动发布路径：保证首份快照与后续热切换共享同一事实源（含准入快照、能力声明与 DTO 缓存）。
        crate::control_ipc::codec::publish_hardware_codec_outcome(&host, codec_outcome);

        if !config.loopback_only
            && let Some(mgr) = cloud_sync
        {
            runtime.spawn(async move {
                mgr.restore_saved_session().await;
            });
        }

        let host_for_loop = Arc::clone(&host);
        let accept_handle = runtime.spawn(async move {
            host_for_loop.run_accept_loop().await;
        });
        *host.accept_task.lock().await = Some(accept_handle);
        spawn_maintenance_tasks(runtime, &host, config.follow_input_desktop);

        let ticket_summary = format_peer_ticket_summary(&host.endpoint);
        info!(
            endpoint_id = %host.local_endpoint_id().short_label(),
            ticket_summary = %ticket_summary,
            assist_auth_mode = ?effective_auth_mode,
            displays = displays.len(),
            hw_encoder = codec_report.has_hardware_encoder(),
            root = %host.layout.root().display(),
            "The NNDesk headless host is ready and listening for inbound connections"
        );
        Ok(host)
    }

    /// 读取主机当前原始硬编准入标记，不与全局护盾返回值混淆，供诊断和并发回归使用。
    pub fn prefer_hardware_encoder(&self) -> bool {
        self.prefer_hardware_encoder
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 等待当前编解码变更及发布完成；不持有锁返回，适用诊断与确定性并发测试。
    pub async fn wait_for_codec_mutation_idle(&self) {
        let _guard = self.codec_mutation_lock.lock().await;
    }

    /// 返回启动配置中的原始硬件编码偏好（用于重测时约束显式关闭硬编的主机）。
    pub fn configured_prefer_hardware_encoder(&self) -> bool {
        self.configured_prefer_hardware_encoder
    }

    /// 返回启动配置中的原始显存零拷贝偏好（不因运行期硬件回退而丢失）。
    pub fn configured_prefer_vram_zero_copy(&self) -> bool {
        self.pump_deps.prefer_vram_zero_copy
    }

    /// 判断是否配置了测试/诊断用编码器候选覆盖（用于保持既有权能判定兼容）。
    pub(crate) fn has_encoder_override(&self) -> bool {
        self.pump_deps.encoder_override.is_some()
    }

    /// 计算下一条入站会话实际生效的硬件编码偏好：运行期探测结果再叠加全局护盾门控。
    pub fn effective_session_prefer_hardware_encoder(&self) -> bool {
        self.prefer_hardware_encoder
            .load(std::sync::atomic::Ordering::Relaxed)
            && nndesk_media::is_hardware_codec_allowed()
    }

    /// 计算下一条入站会话实际生效的显存零拷贝偏好：动态叠加运行期硬件编码可用态。
    pub fn effective_session_prefer_vram_zero_copy(&self) -> bool {
        self.pump_deps.prefer_vram_zero_copy && self.effective_session_prefer_hardware_encoder()
    }
}
