//! 桌面端组合根冷启动辅助模块：服务委派接管与身份种子选择、外设驱动/宿主能力矩阵初始化、
//! 被控端 `HostRuntimeService` 装配（含 `window_cmd_tx` 透传）及临时验证码定时轮换（`runtime` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::Sender;
use nndesk_application::{
    AppError, FileTransferService, HostSessionOrchestrator, PortForwardService,
    ports::{
        audio::AudioEndpointPort,
        media::DisplayInfo,
        storage::{AppSettings, SecretVault},
        system::{ClipboardPort, HostPowerControlPort, PlatformPermissionPort},
        terminal::PersistentTerminalPort,
    },
};
use nndesk_domain::{DeviceId, PortMappingRule};
use nndesk_infrastructure::{
    DriverHealthReport, EncryptedSecretVault, HostServiceConfigPatch, NNDESK_SERVICE_NAME,
    SystemClipboardPort, SystemVirtualDisplayPort, create_sleep_inhibitor, encode_host_secret_b64,
    probe_driver_health, query_windows_service_status,
};
use nndesk_media::{
    CaptureFactory, has_audio_capture_endpoint, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{
    CustomRelayHint, EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
};
use nndesk_ui::{PeripheralDriverSnapshot, UiExtraPreferences};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use super::{
    PIN_WATCHDOG_INTERVAL, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, VIEWER_IDENTITY_SEED_VAULT_KEY,
    WindowCommand, initialize_lan_advertising,
};
use crate::{
    account_sync::{ACCOUNT_SESSION_VAULT_KEY, decode_stored_account_session_json},
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::PortForwardRuntime,
    service_host_client::{ServiceHostClient, map_ui_auth_mode_to_dto},
    shared_peer::generate_pin_entropy,
    transfer_manager::TransferManager,
};

/// 从本地加密 Vault 加载的被控服务敏感凭据快照与三态补丁；
/// 读取异常时保持 `PatchValue::Unchanged` 并记录告警，绝不折叠为 `Clear` 误抹除服务密钥。
pub struct LoadedVaultServiceSecrets {
    pub unattended_secret: Option<zeroize::Zeroizing<Vec<u8>>>,
    pub unattended_secret_patch: nndesk_infrastructure::PatchValue<String>,
    pub account_session_json: Option<String>,
    pub account_session_patch: nndesk_infrastructure::PatchValue<String>,
}

/// 统一读取本地 Vault 中的无人值守密钥与云端账号会话并映射为精确三态补丁。
///
/// 设计原因（A-07 根治）：`load_secret(...).ok().flatten()` 会把 Vault 临时读取或解密异常
/// 折叠成 `None`，再经 `PatchValue::from_clearable` 变成 `Clear` 抹除系统服务密钥；
/// 必须显式区分 `Ok(None)`（`Clear`）与 `Err`（`Unchanged`）。
/// 账号会话复用 `decode_stored_account_session_json`，因此空值与注销墓碑均只产生明确 `Clear`，解码失败则保留服务现值。
pub async fn load_vault_service_secrets(vault: &dyn SecretVault) -> LoadedVaultServiceSecrets {
    let (unattended_secret, unattended_secret_patch) = match vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
    {
        Ok(Some(raw)) if !raw.is_empty() => {
            let sec = zeroize::Zeroizing::new(raw);
            let patch =
                nndesk_infrastructure::PatchValue::Set(encode_host_secret_b64(sec.as_slice()));
            (Some(sec), patch)
        }
        Ok(_) => (None, nndesk_infrastructure::PatchValue::Clear),
        Err(err) => {
            warn!(
                "Failed to read the unattended key from the encrypted Vault; keeping the service's existing key: {err}"
            );
            (None, nndesk_infrastructure::PatchValue::Unchanged)
        }
    };
    let (account_session_json, account_session_patch) = match vault
        .load_secret(ACCOUNT_SESSION_VAULT_KEY)
        .await
    {
        Ok(Some(raw)) => match decode_stored_account_session_json(&raw) {
            Ok(Some(text)) => (
                Some(text.clone()),
                nndesk_infrastructure::PatchValue::Set(text),
            ),
            Ok(None) => (None, nndesk_infrastructure::PatchValue::Clear),
            Err(err) => {
                warn!(
                    "Failed to decode the encrypted Vault cloud session; keeping the service's existing session: {err}"
                );
                (None, nndesk_infrastructure::PatchValue::Unchanged)
            }
        },
        Ok(None) => (None, nndesk_infrastructure::PatchValue::Clear),
        Err(err) => {
            warn!(
                "Failed to read the encrypted Vault cloud session; keeping the service's existing session: {err}"
            );
            (None, nndesk_infrastructure::PatchValue::Unchanged)
        }
    };
    LoadedVaultServiceSecrets {
        unattended_secret,
        unattended_secret_patch,
        account_session_json,
        account_session_patch,
    }
}

/// 按是否已显式持久化界面偏好、无人值守策略与密钥就绪态推导启动期有效远程协助鉴权模式。
///
/// 设计原因：内嵌冷启动、服务委派冷启动与远程提权补丁构造必须复用同一规则，
/// 避免仅配置过无人值守密码而尚未保存 `ui_preferences.json` 时服务侧退回 `PinOnly`。
pub(crate) fn resolve_startup_assist_auth_mode(
    has_explicit_assist_auth_mode: bool,
    ui_mode: nndesk_ui::AssistAuthMode,
    allow_unattended: bool,
    has_unattended_secret: bool,
) -> nndesk_ui::AssistAuthMode {
    if has_explicit_assist_auth_mode {
        ui_mode
    } else if allow_unattended && has_unattended_secret {
        nndesk_ui::AssistAuthMode::Both
    } else {
        nndesk_ui::AssistAuthMode::PinOnly
    }
}

/// 冷启动阶段探测并按需移交后台系统服务身份所需的只读输入上下文。
pub(super) struct ServiceHostBootstrapArgs<'a> {
    pub(super) runtime_handle: &'a tokio::runtime::Handle,
    pub(super) isolated_env: bool,
    pub(super) vault: &'a EncryptedSecretVault,
    pub(super) host_seed: zeroize::Zeroizing<[u8; 32]>,
    pub(super) settings: &'a AppSettings,
    pub(super) ui_prefs: &'a UiExtraPreferences,
    pub(super) has_explicit_assist_auth_mode: bool,
    pub(super) has_unattended_secret: bool,
    pub(super) unattended_secret_patch: nndesk_infrastructure::PatchValue<String>,
    pub(super) account_session_patch: nndesk_infrastructure::PatchValue<String>,
    pub(super) window_cmd_tx: &'a Sender<WindowCommand>,
}

/// Windows 生产环境下探测后台系统服务运行态，按需连接命名管道移交 `host_seed` 并选择当前桌面实例的 P2P 端点种子。
///
/// 设计原因、约束与取舍：
/// - 若 `NNDeskHostService` 已处于 `Running | StartPending`，先平滑移交 `host_seed` 与全套配置给服务（老设备 ID 零变化），
///   桌面端改用独立持久化 `viewer_seed` 绑定纯主控端点，彻底杜绝双监听脑裂；
/// - 隔离目录环境（`isolated_env == true`）下始终使用内嵌 `host_seed` 单进程形态，避免污染宿主机全局服务。
pub(super) async fn connect_service_host_and_select_seed(
    args: ServiceHostBootstrapArgs<'_>,
) -> Result<(Option<Arc<ServiceHostClient>>, zeroize::Zeroizing<[u8; 32]>), AppError> {
    let service_host = if cfg!(windows) && !args.isolated_env {
        let service_active = query_windows_service_status(NNDESK_SERVICE_NAME)
            .map(|state| state.is_active_or_starting())
            .unwrap_or(false);
        if service_active {
            let startup_auth_mode = resolve_startup_assist_auth_mode(
                args.has_explicit_assist_auth_mode,
                args.ui_prefs.assist_auth_mode,
                args.settings.access_policy.allow_unattended,
                args.has_unattended_secret,
            );
            let initial_patch = HostServiceConfigPatch {
                device_name: Some(args.settings.device_name.clone()),
                relay_policy: Some(args.settings.relay_policy.clone()),
                access_policy: Some(args.settings.access_policy.clone()),
                enable_lan_discovery: Some(args.settings.enable_lan_discovery),
                assist_auth_mode: Some(map_ui_auth_mode_to_dto(startup_auth_mode)),
                allow_file_transfer: Some(args.ui_prefs.allow_assist_file_transfer),
                allow_same_account: Some(args.ui_prefs.allow_same_account_control),
                unattended_secret_b64: args.unattended_secret_patch,
                account_session_json: args.account_session_patch,
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    args.ui_prefs.preferred_virtual_display_driver.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    args.ui_prefs.preferred_virtual_audio_driver.clone(),
                ),
                hardware_codec_enabled: Some(args.ui_prefs.hardware_codec_enabled),
                keep_virtual_displays_on_disconnect: Some(
                    args.ui_prefs.keep_virtual_displays_on_disconnect,
                ),
                config_revision: None,
            };
            Some(
                ServiceHostClient::connect_and_adopt(
                    args.runtime_handle.clone(),
                    *args.host_seed,
                    args.settings.device_name.clone(),
                    initial_patch,
                    args.window_cmd_tx.clone(),
                )
                .await,
            )
        } else {
            None
        }
    } else {
        None
    };

    let endpoint_seed = if service_host.is_some() {
        load_or_create_viewer_seed(args.vault).await?
    } else {
        args.host_seed
    };
    Ok((service_host, endpoint_seed))
}

/// 冷启动仅探测一次外设驱动健康状态，并复用同一份报告同时构建 UI 快照与 `HostSessionOrchestrator` 平台能力矩阵，
/// 消除重复探测与 `PermissionRestricted` 场景下的冷启动/刷新能力位漂移。
pub(super) async fn probe_drivers_and_apply_host_capabilities(
    ui_prefs: &UiExtraPreferences,
    power_control: &Arc<dyn HostPowerControlPort>,
    permission_checker: &Arc<dyn PlatformPermissionPort>,
    host_orchestrator: &HostSessionOrchestrator,
) -> (PeripheralDriverSnapshot, Option<DriverHealthReport>) {
    let init_pref_display = ui_prefs.preferred_virtual_display_driver.clone();
    let init_pref_audio = ui_prefs.preferred_virtual_audio_driver.clone();
    let (initial_peripheral_drivers, initial_driver_report, media_mic_ok, playback_ok, capture_ok) =
        tokio::task::spawn_blocking(move || {
            let report = probe_driver_health();
            let snapshot = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                init_pref_display.as_deref(),
                init_pref_audio.as_deref(),
            );
            (
                snapshot,
                Some(report),
                has_paired_virtual_mic_endpoint(),
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                PeripheralDriverSnapshot::default(),
                None,
                false,
                false,
                false,
            )
        });

    let mut platform_caps = power_control.capabilities();
    if let Some(ref report) = initial_driver_report {
        crate::ui_bridge::sync_host_capabilities_from_driver_report(
            &mut platform_caps,
            report,
            media_mic_ok,
            playback_ok,
            capture_ok,
        );
    } else {
        platform_caps.supports_system_audio = capture_ok;
        platform_caps.supports_mic_passthrough = media_mic_ok;
        platform_caps.supports_voice_intercom = playback_ok;
    }
    platform_caps.supports_clipboard = true;
    platform_caps.supports_remote_terminal = true;
    if platform_caps.missing_permissions.is_empty() {
        platform_caps.missing_permissions =
            permission_checker.check_permissions().missing_permissions;
    }
    host_orchestrator.set_platform_capabilities(platform_caps);

    (initial_peripheral_drivers, initial_driver_report)
}

/// 组装被控端宿主依赖并按委派状态启动 `HostRuntimeService`（同步注入 `window_cmd_tx` 以支持远程一键提权后无缝重启切入服务托管）。
pub(super) struct HostServiceStartParams {
    pub(super) config_root: std::path::PathBuf,
    pub(super) virtual_display: Arc<SystemVirtualDisplayPort>,
    pub(super) viewport_fit_controller: Arc<nndesk_infrastructure::HostViewportFitController>,
    pub(super) runtime_handle: tokio::runtime::Handle,
    pub(super) loopback_only: bool,
    pub(super) isolated_env: bool,
    pub(super) use_acceptance_capturer: bool,
    pub(super) is_service_delegated: bool,
    pub(super) preferred_virtual_audio: Option<String>,
    pub(super) endpoint: Arc<IrohTransportEndpoint>,
    pub(super) host_orchestrator: Arc<HostSessionOrchestrator>,
    pub(super) file_transfer: Arc<FileTransferService>,
    pub(super) clipboard: Arc<SystemClipboardPort>,
    pub(super) power_control: Arc<dyn HostPowerControlPort>,
    pub(super) audio_endpoint: Arc<dyn AudioEndpointPort>,
    pub(super) terminal_port: Arc<dyn PersistentTerminalPort>,
    pub(super) prefs: Arc<DesktopPrefsManager>,
    pub(super) vault: Arc<EncryptedSecretVault>,
    pub(super) cached_settings: Arc<Mutex<AppSettings>>,
    pub(super) displays: Vec<DisplayInfo>,
    pub(super) allow_file_transfer: Arc<AtomicBool>,
    pub(super) window_cmd_tx: Sender<WindowCommand>,
}

/// 根据 `HostServiceStartParams` 构建 `HostRuntimeDeps` 并启动内嵌或静默被控服务，在非委派生产态绑定文件拖放落点解析器。
pub(super) fn build_and_start_host_service(
    params: HostServiceStartParams,
) -> Arc<HostRuntimeService> {
    let sys_clip = Arc::clone(&params.clipboard);
    if !params.isolated_env {
        nndesk_infrastructure::bind_privacy_virtual_display_port(Some(Arc::clone(
            &params.virtual_display,
        )));
    }
    let clip_port: Option<Arc<dyn ClipboardPort>> = Some(params.clipboard);
    let endpoint_for_adopt = Arc::clone(&params.endpoint);
    let orchestrator_for_adopt = Arc::clone(&params.host_orchestrator);
    let prefs_for_adopt = Arc::clone(&params.prefs);
    let vault_for_adopt = Arc::clone(&params.vault);
    let settings_for_adopt = Arc::clone(&params.cached_settings);
    let allow_ft_for_adopt = Arc::clone(&params.allow_file_transfer);

    // 复用调用方已装配的唯一电源控制适配器，避免临时 `SystemControlAdapter::system()`
    // 覆盖全局 `Ctrl+Alt+P` 紧急退出回调指向被丢弃实例。
    let mut host_deps = HostRuntimeDeps::production_with_power_control(
        params.endpoint,
        params.host_orchestrator,
        params.file_transfer,
        clip_port,
        params.displays.clone(),
        params.prefs.resolve_download_dir(),
        params.power_control,
    );
    host_deps.audio_endpoint = (!params.loopback_only).then_some(params.audio_endpoint);
    host_deps.terminal_port = Some(params.terminal_port);
    host_deps.sleep_inhibitor = (!params.loopback_only).then(create_sleep_inhibitor);
    let prefs_for_dir = params.prefs;
    host_deps.download_dir_resolver = Arc::new(move || prefs_for_dir.resolve_download_dir());
    host_deps.allow_file_transfer = params.allow_file_transfer;
    host_deps.apply_acceptance_capturer_fallback(params.use_acceptance_capturer);
    let tx_for_service = params.window_cmd_tx.clone();
    let tx_host_state = params.window_cmd_tx;
    host_deps.on_sessions_changed = Some(Arc::new(move || {
        let _ = tx_host_state.send(WindowCommand::SyncIncomingHostState);
    }));

    let host_service = if params.is_service_delegated {
        HostRuntimeService::start_inactive(host_deps)
    } else {
        let svc = HostRuntimeService::start(&params.runtime_handle, host_deps);
        svc.set_preferred_virtual_mic(params.preferred_virtual_audio);
        svc
    };
    host_service.set_config_root(params.config_root);
    host_service.set_system_virtual_display(params.virtual_display);
    host_service.set_viewport_fit_controller(params.viewport_fit_controller);
    host_service.set_system_clipboard(sys_clip);
    host_service.set_window_command_sender(tx_for_service);
    host_service.set_service_adopt_patch_builder(Arc::new(move || {
        let endpoint = Arc::clone(&endpoint_for_adopt);
        let orchestrator = Arc::clone(&orchestrator_for_adopt);
        let prefs = Arc::clone(&prefs_for_adopt);
        let vault = Arc::clone(&vault_for_adopt);
        let cached_settings = Arc::clone(&settings_for_adopt);
        let allow_ft = Arc::clone(&allow_ft_for_adopt);
        Box::pin(async move {
            let ui_prefs = prefs.ui_preferences();
            let (enable_lan_discovery, cached_access_policy) = {
                let guard = cached_settings.lock().unwrap_or_else(|p| p.into_inner());
                (guard.enable_lan_discovery, guard.access_policy.clone())
            };
            let loaded_secrets = load_vault_service_secrets(vault.as_ref()).await;
            let startup_auth_mode = resolve_startup_assist_auth_mode(
                prefs.has_explicit_assist_auth_mode(),
                ui_prefs.assist_auth_mode,
                cached_access_policy.allow_unattended,
                loaded_secrets.unattended_secret.is_some(),
            );

            HostServiceConfigPatch {
                device_name: Some(orchestrator.host_name()),
                relay_policy: Some(endpoint.relay_policy()),
                access_policy: Some(cached_access_policy),
                enable_lan_discovery: Some(enable_lan_discovery),
                assist_auth_mode: Some(map_ui_auth_mode_to_dto(startup_auth_mode)),
                allow_file_transfer: Some(allow_ft.load(Ordering::Relaxed)),
                allow_same_account: Some(ui_prefs.allow_same_account_control),
                unattended_secret_b64: loaded_secrets.unattended_secret_patch,
                account_session_json: loaded_secrets.account_session_patch,
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    ui_prefs.preferred_virtual_display_driver.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    ui_prefs.preferred_virtual_audio_driver.clone(),
                ),
                hardware_codec_enabled: Some(ui_prefs.hardware_codec_enabled),
                keep_virtual_displays_on_disconnect: Some(
                    ui_prefs.keep_virtual_displays_on_disconnect,
                ),
                config_revision: None,
            }
        })
    }));

    if !params.isolated_env && !params.is_service_delegated {
        let fallback_displays = params.displays;
        host_service.set_drop_target_resolver(Arc::new(
            move |display_id, x_norm, y_norm, fallback_dir| {
                let live_displays = CaptureFactory::enumerate_displays()
                    .ok()
                    .filter(|list| !list.is_empty())
                    .unwrap_or_else(|| fallback_displays.clone());
                if let Some((screen_x, screen_y)) =
                    nndesk_infrastructure::normalized_drop_to_screen_point(
                        &live_displays,
                        display_id,
                        x_norm,
                        y_norm,
                    )
                {
                    nndesk_infrastructure::resolve_drop_target_dir_at_point(
                        screen_x,
                        screen_y,
                        fallback_dir,
                    )
                } else {
                    nndesk_infrastructure::resolve_system_default_drop_dir(fallback_dir)
                }
            },
        ));
    }
    host_service
}

/// 只在 Windows 交互进程提供应用协议，安全桌面和 Session 0 默认拒绝。
pub(super) fn interactive_app_desktop() -> bool {
    crate::host_net_diag::standalone_app_authorized()
}

/// 构造桌面端 Iroh P2P 端点启动配置（服务委派模式下关闭本进程入站监听防双监听脑裂）。
pub(super) fn build_startup_endpoint_config(
    loopback_only: bool,
    endpoint_seed: [u8; 32],
    relay_policy: nndesk_application::ports::transport::RelayPolicy,
    startup_relay_hint: CustomRelayHint,
    is_service_delegated: bool,
) -> EndpointConfig {
    let mut ep_config = if loopback_only {
        EndpointConfig::loopback().with_secret_key(endpoint_seed)
    } else {
        EndpointConfig::default()
            .with_secret_key(endpoint_seed)
            .with_relay_policy(relay_policy)
            .with_custom_relay_hint(startup_relay_hint)
            .with_mdns(false)
            .with_online_timeout(Duration::from_secs(4))
    };
    if is_service_delegated {
        ep_config.accept_incoming = false;
    } else {
        ep_config.accept_standalone_app =
            cfg!(windows) && crate::virtual_clip_bridge::is_interactive_desktop_session();
    }
    ep_config
}

/// 初始化局域网 mDNS 发现：常规启动保留被动发现，仅在策略允许时广播，禁止广播时复用已有被动会话。
pub(super) async fn init_lan_discovery(
    loopback_only: bool,
    settings: &AppSettings,
    is_service_delegated: bool,
    endpoint: &Arc<IrohTransportEndpoint>,
) -> Option<Arc<MdnsLanDiscovery>> {
    if loopback_only {
        return None;
    }
    match MdnsLanDiscovery::attach_to_transport(endpoint, LanDiscoveryConfig::default()).await {
        Ok(mdns) => {
            if let Err(err) =
                initialize_lan_advertising(mdns.as_ref(), settings, is_service_delegated).await
            {
                warn!("Failed to initialize the LAN mDNS broadcast state: {err}");
            }
            Some(mdns)
        }
        Err(err) => {
            warn!("LAN mDNS discovery failed to initialize; continuing in degraded mode: {err}");
            None
        }
    }
}

/// 冷启动初始化完成的文件传输服务、节流进度追踪器及恢复后的端口映射状态集合。
pub(super) struct TransferAndPortForwardServices {
    pub(super) file_transfer: Arc<FileTransferService>,
    pub(super) transfer_manager: Arc<TransferManager>,
    pub(super) port_forward: Arc<PortForwardService>,
    pub(super) pf_owners: HashMap<Uuid, DeviceId>,
    pub(super) port_forward_runtime: Arc<PortForwardRuntime>,
}

/// 初始化带 80ms 进度节流通知的文件传输管理器，并恢复持久化的端口映射规则与归属表。
pub(super) fn init_transfer_and_port_forward(
    prefs: &DesktopPrefsManager,
    window_cmd_tx: &Sender<WindowCommand>,
) -> TransferAndPortForwardServices {
    let file_transfer = Arc::new(FileTransferService::new());
    let transfer_manager = TransferManager::new(Arc::clone(&file_transfer));
    {
        let tx_transfer = window_cmd_tx.clone();
        let last_notified = Mutex::new(Instant::now() - Duration::from_millis(200));
        transfer_manager.set_on_progress_change(Arc::new(move || {
            let mut guard = last_notified.lock().unwrap_or_else(|p| p.into_inner());
            if guard.elapsed() >= Duration::from_millis(80) {
                *guard = Instant::now();
                let _ = tx_transfer.send(WindowCommand::RefreshTransferSnapshots);
            }
        }));
    }

    let port_forward = Arc::new(PortForwardService::new());
    let mut pf_owners = HashMap::new();
    for persisted in prefs.persisted_port_forward_rules() {
        if let Some(dev_id) = persisted.device_id {
            pf_owners.insert(persisted.rule.id, dev_id);
        }
        let restored = PortMappingRule {
            enabled: false,
            ..persisted.rule
        };
        if let Err(err) = port_forward.upsert_rule(restored) {
            warn!("Failed to restore a persisted port forwarding rule; skipped: {err}");
        }
    }
    TransferAndPortForwardServices {
        file_transfer,
        transfer_manager,
        port_forward,
        pf_owners,
        port_forward_runtime: Arc::new(PortForwardRuntime::new()),
    }
}

/// 在内嵌被控模式下启动受 `CancellationToken` 约束的 10 秒临时验证码过期巡检协程。
pub(super) fn spawn_temporary_pin_watchdog(
    runtime_handle: &tokio::runtime::Handle,
    host_orchestrator: Arc<HostSessionOrchestrator>,
    current_pin: Arc<Mutex<String>>,
    cancel: CancellationToken,
) {
    runtime_handle.spawn(async move {
        let mut interval = tokio::time::interval(PIN_WATCHDOG_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Ok(entropy) = generate_pin_entropy()
                        && let Ok(pin) = host_orchestrator.ensure_fresh_temporary_pin(entropy, Utc::now())
                    {
                        *current_pin.lock().unwrap_or_else(|p| p.into_inner()) =
                            pin.code().to_owned();
                    }
                }
            }
        }
    });
}

/// 加载或创建桌面端在系统服务委派模式下专用的 32 字节纯主控 Ed25519 种子（独立于被控端 `host_seed`）。
async fn load_or_create_viewer_seed(
    vault: &EncryptedSecretVault,
) -> Result<zeroize::Zeroizing<[u8; 32]>, AppError> {
    if let Ok(Some(raw)) = vault.load_secret(VIEWER_IDENTITY_SEED_VAULT_KEY).await
        && let Ok(existing) = <[u8; 32]>::try_from(raw.as_slice())
    {
        return Ok(zeroize::Zeroizing::new(existing));
    }
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut_slice()).map_err(|err| {
        AppError::Internal(format!(
            "Failed to generate the desktop controller random identity seed: {err}"
        ))
    })?;
    vault
        .store_secret(VIEWER_IDENTITY_SEED_VAULT_KEY, seed.as_slice())
        .await?;
    Ok(seed)
}
