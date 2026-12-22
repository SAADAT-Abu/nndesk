//! 无头被控端运行模式分发器：衔接 CLI 选项、Windows SCM 服务、Session 0 监管器、
//! 安全持久化 `--terminal-helper` 守护进程与信号优雅停机。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AppError, AudioEndpointPort, ShutdownDeadline,
    ports::{media::VirtualDisplayPort, storage::SecretVault},
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, InfraError, LocalSealedKeyFileProvider,
    ServiceDispatchHooks, SystemVirtualDisplayPort, WindowsServiceConfig,
    WindowsSessionSupervisorBackend, create_audio_endpoint_port, create_persistent_terminal_port,
    ensure_service_data_dir_acl, find_bundled_vdd_dir, install_or_update_windows_service,
    run_windows_service_dispatcher, setup_bundled_vdd_driver, setup_steam_virtual_audio,
    uninstall_managed_vdd_driver, uninstall_windows_service, virtual_display_state_path,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    cli::{HostCliOptions, HostRunMode, format_usage},
    cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY,
    control_ipc::{
        IDENTITY_ADOPTED_MARKER_FILENAME, default_control_pipe_name, run_host_control_pipe_server,
    },
    headless_host::{
        HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    },
    host_prefs::HostRuntimePrefs,
    supervisor::{Session0Supervisor, SupervisorConfig},
    terminal_ipc::{RemoteTerminalBackend, run_terminal_helper_pipe_server},
    terminal_security::{
        TerminalHelperSpawner, WindowsTerminalHelperSpawner, ensure_current_process_non_system_user,
    },
};

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);

/// RAII 虚拟显示器与默认麦克风联合还原守卫：确保任何提前退出或 panic 展开路径都会强制还原显示与录音端点。
pub struct VirtualDisplayRestoreGuard {
    virtual_display: Arc<dyn VirtualDisplayPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
}

impl VirtualDisplayRestoreGuard {
    /// 绑定需要兜底还原的虚拟显示器端口实例。
    pub fn new(virtual_display: Arc<dyn VirtualDisplayPort>) -> Self {
        Self {
            virtual_display,
            audio_endpoint: None,
        }
    }

    /// 额外绑定需要兜底还原的系统默认麦克风端口。
    pub fn with_audio_endpoint(mut self, audio_endpoint: Arc<dyn AudioEndpointPort>) -> Self {
        self.audio_endpoint = Some(audio_endpoint);
        self
    }
}

impl Drop for VirtualDisplayRestoreGuard {
    fn drop(&mut self) {
        if let Err(err) = self.virtual_display.restore_all() {
            warn!("The exit guard failed to restore the virtual display topology: {err}");
        }
        if let Some(ref ep) = self.audio_endpoint
            && let Err(err) = ep.restore_original_default_mic()
        {
            warn!("The exit guard failed to restore the system default microphone: {err}");
        }
    }
}

/// 根据解析后的 CLI 参数执行对应的无头被控端运行或运维模式。
pub fn execute_cli(options: HostCliOptions) -> Result<(), AppError> {
    if options.disable_hw_codec {
        nndesk_media::set_hardware_codec_disabled_by_cli(true);
    }
    match options.mode.clone() {
        HostRunMode::ShowHelp => {
            println!("{}", format_usage());
            Ok(())
        }
        HostRunMode::InstallService => {
            let mut config = WindowsServiceConfig::for_current_exe(&options.service_name)?;
            let resolved_root = match options.config_root {
                Some(root) => root,
                None if cfg!(windows) => DataDirLayout::resolve_windows_service_default()?
                    .root()
                    .to_path_buf(),
                None => DataDirLayout::resolve_default()?.root().to_path_buf(),
            };
            config.config_root = Some(resolved_root);
            install_or_update_windows_service(&config)?;
            info!(
                service = %config.service_name,
                config_root = ?config.config_root,
                "The Windows host service was installed and started"
            );
            Ok(())
        }
        HostRunMode::UninstallService => {
            uninstall_windows_service(&options.service_name)?;
            cleanup_service_state_on_uninstall(&options);
            info!(service = %options.service_name, "The Windows host service was uninstalled");
            Ok(())
        }
        HostRunMode::SetupVdd { driver_dir } => {
            let resolved_dir = match driver_dir {
                Some(dir) => dir,
                None => find_bundled_vdd_dir().ok_or_else(|| {
                    AppError::from(InfraError::InvalidInput {
                        field: "driver_dir",
                        reason: "The bundled virtual display driver was not found under drivers\\vdd next to the install directory".to_owned(),
                    })
                })?,
            };
            let summary = setup_bundled_vdd_driver(&resolved_dir)?;
            info!(driver_dir = %resolved_dir.display(), %summary, "Virtual display driver install/repair finished");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::UninstallVdd => {
            let summary = uninstall_managed_vdd_driver()?;
            info!(%summary, "The managed virtual display driver uninstall finished");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::SetupSteamAudio => {
            let summary = setup_steam_virtual_audio()?;
            info!(%summary, "The Steam virtual audio driver enable flow finished");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::RunConsole => run_headless_until_signal(options, None, None, false),
        HostRunMode::RunWorker {
            session_id,
            desktop,
        } => run_headless_until_signal(options, session_id, desktop, true),
        HostRunMode::RunTerminalHelper {
            session_id,
            pipe_name,
            user_sid,
        } => run_terminal_helper_until_signal(&options, session_id, &pipe_name, &user_sid),
        HostRunMode::RunService => run_windows_service_mode(options),
    }
}

/// 卸载服务后尽力清理服务目录的身份移交标记、配置修订号与敏感 Vault 凭据，
/// 防止重新启用/重装服务时旧密码、旧账号短暂复活或旧 `config_revision` 拒绝新装首轮 rev 1 移交（Codex M05 / P1-01）。
///
/// 设计原因：清理失败仅记录警告日志而不阻断卸载返回成功，避免残留权限异常导致用户无法卸载服务。
pub async fn cleanup_service_state_for_layout(layout: &DataDirLayout) {
    let marker_path = layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME);
    match std::fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            warn!(path = %marker_path.display(), "Failed to clear the identity handover marker while uninstalling the service: {err}");
        }
    }
    if HostRuntimePrefs::file_path(layout.root()).is_file() {
        let mut prefs = HostRuntimePrefs::load_from_root(layout.root());
        if prefs.config_revision != 0 {
            prefs.config_revision = 0;
            if let Err(err) = prefs.save_atomic(layout.root()) {
                warn!(
                    "Failed to reset the service config revision while uninstalling the service: {err}"
                );
            }
        }
    }
    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    if let Err(err) = vault
        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
    {
        warn!("Failed to clear the Vault unattended key while uninstalling the service: {err}");
    }
    if let Err(err) = vault.delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY).await {
        warn!(
            "Failed to clear the Vault cloud account session while uninstalling the service: {err}"
        );
    }
}

/// 在同步卸载 CLI 入口创建有界临时运行时并执行服务目录状态清理。
fn cleanup_service_state_on_uninstall(options: &HostCliOptions) {
    let layout = match resolve_layout(options) {
        Ok(layout) => layout,
        Err(err) => {
            warn!(
                "Failed to resolve the service directory while uninstalling the service; skipping state cleanup: {err}"
            );
            return;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!(
                "Failed to initialize the async runtime to clean up state while uninstalling the service: {err}"
            );
            return;
        }
    };
    rt.block_on(cleanup_service_state_for_layout(&layout));
}

/// 解析本次启动应使用的 `DataDirLayout`（服务/Worker/安装卸载模式在 Windows 下默认落于 `%ProgramData%\nnDesk\host`）。
pub fn resolve_layout(options: &HostCliOptions) -> Result<DataDirLayout, AppError> {
    match &options.config_root {
        Some(root) => Ok(DataDirLayout::from_root(root.clone())?),
        None if cfg!(windows)
            && matches!(
                options.mode,
                HostRunMode::RunService
                    | HostRunMode::RunWorker { .. }
                    | HostRunMode::InstallService
                    | HostRunMode::UninstallService
            ) =>
        {
            Ok(DataDirLayout::resolve_windows_service_default()?)
        }
        None => Ok(DataDirLayout::resolve_default()?),
    }
}

fn run_terminal_helper_until_signal(
    options: &HostCliOptions,
    session_id: u32,
    pipe_name: &str,
    expected_user_sid: &str,
) -> Result<(), AppError> {
    // 纵深防御：在创建任何 PTY 前二次校验当前进程令牌绝非 SYSTEM 且与预期登录用户 SID 完全一致！
    let verified_sid = ensure_current_process_non_system_user(Some(expected_user_sid))?;
    let _layout = resolve_layout(options)?;
    let rt = build_tokio_runtime()?;
    let port = create_persistent_terminal_port();

    rt.block_on(async move {
        let cancel = CancellationToken::new();
        let server_cancel = cancel.child_token();
        let port_for_srv = Arc::clone(&port);
        let pipe = pipe_name.to_owned();
        let sid_str = verified_sid.clone();
        info!(session_id, %pipe, "The persistent --terminal-helper passed the non-SYSTEM token check and is ready");

        let srv_task = tokio::spawn(async move {
            run_terminal_helper_pipe_server(&pipe, &sid_str, port_for_srv, server_cancel).await
        });

        wait_for_shutdown_signal().await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
        let _ = port.kill_all_sessions();
        Ok(())
    })
}

fn run_headless_until_signal(
    options: HostCliOptions,
    worker_session_id: Option<u32>,
    worker_desktop: Option<String>,
    is_service_worker: bool,
) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let rt = build_tokio_runtime()?;
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    if !options.loopback_only {
        let recovery = if is_service_worker && cfg!(windows) {
            sys_vdisp.service_worker_startup_self_heal()
        } else {
            sys_vdisp.startup_self_heal()
        };
        if let Err(err) = recovery {
            warn!(
                "The headless host failed to restore the previous virtual display state in the startup self-check: {err}"
            );
        }
    }
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    if !options.loopback_only {
        let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    }
    let _restore_guard = VirtualDisplayRestoreGuard::new(Arc::clone(&virtual_display))
        .with_audio_endpoint(Arc::clone(&audio_endpoint));

    let terminal_backend = if let Some(ref explicit_pipe) = options.terminal_pipe {
        RemoteTerminalBackend::NamedPipe {
            pipe_name: explicit_pipe.clone(),
        }
    } else if is_service_worker {
        match worker_session_id {
            Some(sid) => RemoteTerminalBackend::ManifestDir {
                root: layout.root().to_path_buf(),
                session_id: sid,
            },
            None => RemoteTerminalBackend::Disabled {
                reason: "The Worker is missing the target session ID; the remote terminal request was rejected".to_owned(),
            },
        }
    } else if ensure_current_process_non_system_user(None).is_ok() {
        RemoteTerminalBackend::Local(create_persistent_terminal_port())
    } else {
        RemoteTerminalBackend::Disabled {
            reason: "This host runs under a privileged system account; creating a local terminal directly is strictly forbidden".to_owned(),
        }
    };

    rt.block_on(async move {
        if let Some(sid) = worker_session_id {
            info!(
                session_id = sid,
                desktop = worker_desktop.as_deref().unwrap_or("winsta0\\default"),
                "Interactive user session Worker process started"
            );
        }
        let mut cfg = HeadlessHostConfig::production(layout.clone(), options.loopback_only);
        if options.disable_hw_codec {
            cfg.prefer_hardware_encoder = false;
            cfg.prefer_vram_zero_copy = false;
        }
        if is_service_worker {
            // 系统服务 Worker 运行在 `LocalSystem` 令牌下，强制使用受目录 ACL 保护的本地密钥文件，
            // 彻底规避每用户 Windows Credential Manager 不可读写导致的 `VaultKeyMismatch`。
            cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            )));
        }
        cfg.virtual_display = Some(Arc::clone(&virtual_display));
        cfg.system_virtual_display = Some(Arc::clone(&sys_vdisp));
        cfg.audio_endpoint = (!options.loopback_only).then(|| Arc::clone(&audio_endpoint));
        cfg.terminal_backend = terminal_backend;
        cfg.follow_input_desktop = is_service_worker;
        let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;

        let restart_trigger = CancellationToken::new();
        let control_cancel = CancellationToken::new();
        let control_task = if is_service_worker && !options.loopback_only {
            let host_for_ipc = Arc::clone(&host);
            let restart_for_ipc = restart_trigger.clone();
            let cancel_for_ipc = control_cancel.clone();
            Some(tokio::spawn(async move {
                if let Err(err) = run_host_control_pipe_server(
                    default_control_pipe_name(),
                    host_for_ipc,
                    restart_for_ipc,
                    true,
                    cancel_for_ipc,
                )
                .await
                {
                    warn!("The system service control plane named pipe exited abnormally: {err}");
                }
            }))
        } else {
            None
        };

        tokio::select! {
            _ = wait_for_shutdown_signal() => {
                info!("Received a shutdown signal; gracefully reclaiming the headless host within the ShutdownDeadline");
            }
            _ = restart_trigger.cancelled() => {
                info!("The control plane requested an identity switch restart; exiting gracefully and waiting for the Session 0 supervisor to start a new instance seamlessly");
            }
        }
        control_cancel.cancel();
        if let Some(task) = control_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        host.shutdown(ShutdownDeadline::from_timeout(DEFAULT_SHUTDOWN_TIMEOUT))
            .await
    })
}

fn run_windows_service_mode(options: HostCliOptions) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    if !options.loopback_only {
        let _ = ensure_service_data_dir_acl(layout.root());
    }
    let exe_path = std::env::current_exe().map_err(|err| {
        AppError::from(InfraError::storage_io(
            "Get the service executable path",
            err,
        ))
    })?;
    let mut base_worker_args = vec![
        "--config-root".to_owned(),
        layout.root().to_string_lossy().into_owned(),
    ];
    if options.loopback_only {
        base_worker_args.push("--loopback-only".to_owned());
    }
    if options.disable_hw_codec {
        base_worker_args.push("--disable-hw-codec".to_owned());
    }

    let backend = Arc::new(WindowsSessionSupervisorBackend::new(
        exe_path.clone(),
        base_worker_args,
    ));
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    if !options.loopback_only
        && let Err(err) = sys_vdisp.startup_self_heal()
    {
        warn!(
            "The headless host failed to restore the previous virtual display state in the startup self-check: {err}"
        );
    }
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    let helper_spawner: Arc<dyn TerminalHelperSpawner> = Arc::new(
        WindowsTerminalHelperSpawner::new(exe_path, layout.root().to_path_buf()),
    );

    let supervisor = Arc::new(
        Session0Supervisor::new(
            backend,
            Arc::clone(&virtual_display),
            SupervisorConfig::default(),
        )
        .with_audio_endpoint(Arc::clone(&audio_endpoint))
        .with_terminal_helper(helper_spawner, layout.root().to_path_buf()),
    );

    let stop_cancel = CancellationToken::new();
    let stop_trigger = stop_cancel.clone();
    let wake_handle = supervisor.wake_handle();
    let supervisor_for_body = Arc::clone(&supervisor);
    let vdisp_for_body = Arc::clone(&virtual_display);
    let audio_for_body = Arc::clone(&audio_endpoint);

    let hooks = ServiceDispatchHooks {
        on_stop: Arc::new(move || {
            stop_trigger.cancel();
        }),
        on_session_change: Arc::new(move |event_type| {
            info!(
                event_type,
                "SCM reported a console session change; waking the Session 0 supervisor immediately"
            );
            wake_handle.notify_one();
        }),
        run_body: Box::new(move || {
            let _restore_guard =
                VirtualDisplayRestoreGuard::new(vdisp_for_body).with_audio_endpoint(audio_for_body);
            let rt = build_tokio_runtime().map_err(|err| InfraError::InvalidInput {
                field: "tokio_runtime",
                reason: err.to_string(),
            })?;
            rt.block_on(async move { supervisor_for_body.run(stop_cancel).await })
                .map_err(|err| InfraError::InvalidInput {
                    field: "session0_supervisor",
                    reason: err.to_string(),
                })
        }),
    };

    run_windows_service_dispatcher(&options.service_name, hooks).map_err(|err| {
        error!("The Windows SCM service failed: {err}");
        AppError::from(err)
    })
}

fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-host")
        .build()
        .map_err(|err| AppError::Internal(format!("Failed to initialize the Tokio runtime: {err}")))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
