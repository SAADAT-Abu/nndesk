//! 无头被控端与系统服务单会话文件访问安全边界守卫（`HostFileAccessGuard`）与跨进程视口账本控制器工厂。
//!
//! 根因设计（#86 P0-6 / P0-7 / P0-8 / P0-9）：
//! - 严格区分 `TrustedOwner`（同账号免密 `TrustedPeerKey` / 无人值守密码）与 `AssistPin`（临时 6 位协助 PIN）；
//! - Windows `LocalSystem` 服务模式下强制收敛至活跃交互登录用户轮廓白名单，硬性拉黑 NNDesk `DataDirLayout`
//!   （`vault.toml`、`vault.key`、`settings.toml`、`devices.sqlite` 等）与系统敏感目录；
//! - 兼容隔离回环测试将 `download_dir` 置于临时 `config_root/downloads` 的目录布局，同时零妥协拦截根内敏感密钥与配置文件；
//! - 构造绑定跨进程共享账本路径的 `HostViewportFitController`（`HostService` 或 `UserWorker`），冷启动立即自愈残留窗口与交接状态。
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

/// 检测当前进程是否运行于 Windows `LocalSystem` 等系统特权服务令牌下。
pub fn detect_is_system_service_process() -> bool {
    cfg!(windows) && crate::terminal_security::ensure_current_process_non_system_user(None).is_err()
}

/// 将鉴权方式映射为文件系统信任等级（同账号免密与无人值守机主为 `TrustedOwner`，临时协助码为 `AssistPin`）。
pub const fn map_auth_to_file_trust(auth_method: AuthMethod) -> FileSessionTrust {
    match auth_method {
        AuthMethod::TrustedPeerKey | AuthMethod::UnattendedPassword => {
            FileSessionTrust::TrustedOwner
        }
        AuthMethod::TemporaryPin => FileSessionTrust::AssistPin,
    }
}

/// 为单条无头/服务被控会话构造 `HostFileAccessGuard`（支持剪贴板 Offer 显式单文件白名单与符号链接防逃逸）。
pub fn build_headless_file_access_guard(
    explicit_config_root: Option<&Path>,
    download_dir: &Path,
    is_system_service: bool,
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
            is_system_service,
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
    let allowed_roots = if cfg!(windows) && is_system_service {
        let mut allowed = vec![download_dir.to_path_buf()];
        let mut has_user = false;
        if let Some(dirs) = nndesk_infrastructure::resolve_active_console_user_known_dirs()
            && let Some(profile) = dirs.profile
        {
            allowed.push(profile);
            has_user = true;
        }
        if has_user && let Some(public_dir) = std::env::var_os("PUBLIC").map(PathBuf::from) {
            allowed.push(public_dir);
        }
        Some(allowed)
    } else {
        None
    };
    Arc::new(
        HostFileAccessGuard::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots,
            session_trust,
            allow_assist_file_transfer,
        })
        .with_config_download_exception(&resolved_root, download_dir),
    )
}

/// 构造绑定跨进程共享视口账本路径的无头/系统服务 `HostPowerControlPort` 与 `HostViewportFitController`，
/// 并在非回环生产态立即执行 `ViewportLedger` 冷启动自愈（平滑接手桌面端 `handoff_pending` 账本或恢复崩溃残留窗口）。
pub fn create_headless_power_and_viewport_control(
    config_root: &Path,
    owner_kind: OwnerKind,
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
            owner_kind,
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
            owner_kind,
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
            owner_kind,
            ledger_path,
        ));
        (create_host_power_control(), ctrl)
    };

    if !loopback_only {
        nndesk_infrastructure::configure_global_state_watchdog_dir(config_root.to_path_buf());
        if let Err(err) = controller.startup_self_heal() {
            warn!("无头被控端启动自检恢复活动窗口视口自适应账本失败：{err}");
        }
    }
    let _ = create_host_power_control;
    (power, controller)
}
