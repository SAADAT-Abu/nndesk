//! NNDesk 桌面端唯一组合根库模块：对外暴露 `DesktopRuntime`、`HostRuntimeService`、
//! `LiveViewerSession` 与桌面主启动入口 `run()`，兼顾可执行程序与真实 E2E 环回集成测试。
//!
//! @author kongweiguang

pub mod acceptance_capturer;
pub mod account_sync;
mod app_catalog;
pub mod desktop_prefs;
pub mod device_hygiene;
pub mod file_browser_client;
pub mod host_bulk;
pub mod host_control;
pub mod host_control_os;
pub mod host_ext_handlers;
pub mod host_file_security;
pub mod host_file_transfer_io;
pub mod host_fs_browser;
pub mod host_net_diag;
pub mod host_pumps;
pub mod host_service;
pub mod link_diagnostics_bridge;
#[cfg(target_os = "macos")]
mod mac_window_ops;
pub mod port_forward_runtime;
pub mod runtime;
pub mod server_client;
pub mod service_host_client;
pub mod session_bridge;
pub mod shared_peer;
pub mod single_instance;
mod standalone_viewer;
pub mod terminal_client;
pub mod transfer_manager;
pub mod tray;
pub mod ui_bridge;
pub mod update_manager;
pub mod viewer_clock_sync;
pub mod viewer_force_relay;
pub mod viewer_pumps;
pub mod viewer_session;
pub mod viewer_virtual_files;
pub mod viewer_wire_seq;
pub mod virtual_clip_bridge;
pub mod win_cursor_lock;
pub mod win_key_hook;
pub mod win_taskbar_identity;
pub mod win_window_icon;
pub mod win_window_ops;
pub mod windowing;

use std::time::Duration;

use nndesk_application::ShutdownDeadline;
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::TransportEndpoint;
use single_instance::{SingleInstanceGuard, SingleInstanceOutcome};
use tracing::{error, info, warn};

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

/// 初始化结构化日志、校验单实例锁并唤醒已有实例、持有 Windows 安装器检测互斥体、
/// 启动 Tokio 与六层组合根、运行原生 GPUI 窗口并在退出时执行有界优雅回收。
pub fn run() {
    init_tracing();

    let layout = match DataDirLayout::resolve_default() {
        Ok(layout) => layout,
        Err(err) => {
            eprintln!("NNDesk cannot resolve the data directory: {err}");
            std::process::exit(1);
        }
    };

    // 在拉起 Tokio、打开 SQLite 与绑定 Iroh 之前最先执行单实例裁决：
    // 若同数据目录已有实例在运行，直接交接前台激活权并唤醒已有主控制台后安静退出，彻底杜绝双进程抢占。
    let single_instance = match SingleInstanceGuard::acquire_or_activate(layout.root()) {
        Ok(SingleInstanceOutcome::Primary(guard)) => guard,
        Ok(SingleInstanceOutcome::ActivatedExisting { primary_pid }) => {
            info!(
                primary_pid,
                "An nnDesk instance is already running; woke its main console window and this duplicate process exits"
            );
            return;
        }
        Ok(SingleInstanceOutcome::AlreadyRunningUnreachable) => {
            warn!(
                "An nnDesk instance holds the single instance lock but did not respond to the wake-up; gave up starting again to avoid config and connection conflicts"
            );
            return;
        }
        Err(err) => {
            warn!(
                "Failed to initialize single instance protection; continuing to start in degraded mode: {err}"
            );
            // 仅在极端文件系统异常时降级继续，避免阻断用户正常启动。
            return run_without_single_instance(layout);
        }
    };

    if !run_as_primary(layout, Some(single_instance)) {
        std::process::exit(1);
    }
}

/// 极端异常回退路径：当无法在数据目录创建单实例 IPC 文件时仍允许主程序运行。
fn run_without_single_instance(layout: DataDirLayout) {
    if !run_as_primary(layout, None) {
        std::process::exit(1);
    }
}

/// 作为唯一主实例执行组合根启动、原生 GPUI 事件循环与有界优雅退出回收（返回 `false` 表示启动失败）。
fn run_as_primary(layout: DataDirLayout, single_instance: Option<SingleInstanceGuard>) -> bool {
    let _installer_mutex_guard =
        nndesk_infrastructure::updater::acquire_windows_installer_app_mutex();

    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("NNDesk cannot initialize the Tokio async runtime: {err}");
            return false;
        }
    };

    // 将组合根异步初始化与退出统一放到 Tokio 工作线程执行，确保主线程始终保持干净 COM 状态供 GPUI STA 初始化。
    let rt_handle = tokio_rt.handle().clone();
    let desktop_runtime = match tokio_rt.block_on(
        tokio_rt
            .spawn(async move { runtime::DesktopRuntime::start(rt_handle, layout, false).await }),
    ) {
        Ok(Ok(rt)) => rt,
        Ok(Err(err)) => {
            error!("The NNDesk desktop composition root failed to start: {err}");
            eprintln!("The NNDesk desktop composition root failed to start: {err}");
            return false;
        }
        Err(err) => {
            error!(
                "The NNDesk desktop composition root initialization task terminated abnormally: {err}"
            );
            eprintln!(
                "The NNDesk desktop composition root initialization task terminated abnormally: {err}"
            );
            return false;
        }
    };

    if let Some(guard) = &single_instance {
        guard.attach_window_command_sender(desktop_runtime.window_command_sender());
    }

    info!(
        endpoint_id = %desktop_runtime.endpoint.local_endpoint_id().short_label(),
        "The NNDesk desktop composition root is ready; entering the native GPUI event loop"
    );

    let shutdown_handle = single_instance
        .as_ref()
        .map(SingleInstanceGuard::shutdown_handle);
    windowing::run_native_windows(std::sync::Arc::clone(&desktop_runtime), shutdown_handle);

    if let Some(guard) = &single_instance {
        guard.begin_shutdown();
    }

    let shutdown_deadline = ShutdownDeadline::from_timeout(SHUTDOWN_BUDGET);
    let rt_for_shutdown = std::sync::Arc::clone(&desktop_runtime);
    match tokio_rt
        .block_on(tokio_rt.spawn(async move { rt_for_shutdown.shutdown(shutdown_deadline).await }))
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            error!("NNDesk shutdown cleanup timed out or failed: {err}");
        }
        Err(err) => {
            error!("The NNDesk shutdown cleanup task terminated abnormally: {err}");
        }
    }
    tokio_rt.shutdown_timeout(Duration::from_secs(2));
    drop(single_instance);
    true
}

/// 初始化默认 `tracing-subscriber` 环境日志过滤（优先读取 `RUST_LOG`，默认 `info`）。
fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}
