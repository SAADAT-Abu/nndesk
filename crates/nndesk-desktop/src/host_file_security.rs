//! 桌面内嵌被控端单会话文件访问安全边界守卫与活动窗口自适应（`HostViewportFitController`）初始化工厂。
//!
//! 根因设计（#86 P0-6 / P0-7 / P0-8 / P0-9）：
//! - 区分 `TrustedOwner`（同账号免密 `TrustedPeerKey` / 无人值守自控）与 `AssistPin`（临时 6 位协助 PIN）；
//! - 硬性拉黑 NNDesk 自身 `DataDirLayout`（`vault.toml`、`vault.key`、`settings.toml`、`devices.sqlite` 等）
//!   及操作系统敏感目录，兼容隔离集成测试将 `download_dir` 置于 `config_root/downloads` 的布局；
//! - 构造绑定跨进程共享受控账本路径的 `HostViewportFitController`（`OwnerKind::UserWorker`）并在生产冷启动执行残留自愈。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use nndesk_application::{AuthMethod, ports::system::HostPowerControlPort};
use nndesk_infrastructure::{
    DataDirLayout, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
    HostViewportFitController, OwnerKind, collect_default_forbidden_roots,
    create_host_power_control, is_path_within_root, resolve_shared_viewport_ledger_path,
};
use tracing::warn;

/// 将鉴权方式映射为文件系统信任等级（同账号免密与无人值守机主为 `TrustedOwner`，临时协助码为 `AssistPin`）。
pub const fn map_auth_to_file_trust(auth_method: AuthMethod) -> FileSessionTrust {
    match auth_method {
        AuthMethod::TrustedPeerKey | AuthMethod::UnattendedPassword => {
            FileSessionTrust::TrustedOwner
        }
        AuthMethod::TemporaryPin => FileSessionTrust::AssistPin,
    }
}

/// 为单条桌面被控会话构造 `HostFileAccessGuard`（支持动态剪贴板 Offer 白名单与符号链接防逃逸）。
pub fn build_desktop_file_access_guard(
    explicit_config_root: Option<&Path>,
    download_dir: &Path,
    auth_method: AuthMethod,
    allow_assist_file_transfer: bool,
) -> Arc<HostFileAccessGuard> {
    let resolved_root = explicit_config_root
        .map(Path::to_path_buf)
        .or_else(|| {
            DataDirLayout::resolve_default()
                .ok()
                .map(|l| l.root().to_path_buf())
        })
        .unwrap_or_else(|| download_dir.join(".nndesk-protected"));
    let session_trust = map_auth_to_file_trust(auth_method);

    if !is_path_within_root(download_dir, &resolved_root) {
        return Arc::new(HostFileAccessGuard::for_current_host(
            &resolved_root,
            false,
            session_trust,
            allow_assist_file_transfer,
        ));
    }

    let forbidden_roots: Vec<PathBuf> = collect_default_forbidden_roots(&resolved_root)
        .into_iter()
        .filter(|root| {
            !is_path_within_root(root, &resolved_root) || !is_path_within_root(&resolved_root, root)
        })
        .collect();
    Arc::new(
        HostFileAccessGuard::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots: None,
            session_trust,
            allow_assist_file_transfer,
        })
        .with_config_download_exception(&resolved_root, download_dir),
    )
}

/// 构造绑定跨进程共享视口账本路径的桌面端 `HostPowerControlPort` 与 `HostViewportFitController`，
/// 并在非回环生产态立即执行 `ViewportLedger` 冷启动崩溃残留自愈。
pub fn create_desktop_power_and_viewport_control(
    config_root: &Path,
    loopback_only: bool,
) -> (
    Arc<dyn HostPowerControlPort>,
    Arc<HostViewportFitController>,
) {
    let ledger_path = resolve_shared_viewport_ledger_path(Some(config_root)).ok();

    #[cfg(windows)]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            OwnerKind::UserWorker,
            ledger_path,
        ));
        let adapter = nndesk_infrastructure::SystemControlAdapter::system()
            .with_viewport_fit_controller(Arc::clone(&ctrl));
        (Arc::new(adapter), ctrl)
    };

    #[cfg(target_os = "macos")]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            OwnerKind::UserWorker,
            ledger_path,
        ));
        let adapter = nndesk_infrastructure::MacPowerControl::new()
            .with_viewport_fit_controller(Arc::clone(&ctrl))
            .with_privacy_exclusion_synchronizer(
                Arc::new(|window_ids| {
                    nndesk_media::set_global_excluded_windows(window_ids)
                        .map(|_| ())
                        .map_err(|err| nndesk_infrastructure::InfraError::InvalidInput {
                            field: "privacy_exclusion",
                            reason: err.to_string(),
                        })
                }),
                true,
            );
        (Arc::new(adapter), ctrl)
    };

    #[cfg(not(any(windows, target_os = "macos")))]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            OwnerKind::UserWorker,
            ledger_path,
        ));
        (create_host_power_control(), ctrl)
    };

    if !loopback_only {
        nndesk_infrastructure::configure_global_state_watchdog_dir(config_root.to_path_buf());
        if let Err(err) = controller.startup_self_heal() {
            warn!(
                "Startup self-check failed to restore the historical active window viewport adaptation ledger: {err}"
            );
        }
    }
    let _ = create_host_power_control;
    (power, controller)
}
