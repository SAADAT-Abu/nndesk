//! 后台系统服务 SCM 状态投影、配置revision透传与有节流后台刷新。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_ui::HostServiceStatusSnapshot;
use tracing::warn;

use super::{DesktopUiBridge, is_isolated_runtime, service::probe_host_service_snapshot_with_ipc};
use crate::runtime::WindowCommand;

impl DesktopUiBridge {
    /// 0ms 读取内存缓存的 Windows 后台系统服务状态快照，并在生产环境下按 2s 节流后台静默刷新 SCM 状态，
    /// 确保用户在系统服务管理器外部启停服务时界面能实时同步而绝不阻塞 GPUI 主线程。
    pub(super) fn host_service_status_impl(&self) -> HostServiceStatusSnapshot {
        let live_delegated = self.runtime.is_service_delegated();
        let live_ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let live_ipc_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        let convergence = self
            .runtime
            .service_host
            .as_ref()
            .map(|svc| svc.convergence_snapshot());
        let desired_config_revision = convergence
            .as_ref()
            .map_or(0, |state| state.desired_config_revision);
        let synced_config_revision = convergence
            .as_ref()
            .map_or(0, |state| state.synced_config_revision);
        let cached = {
            let mut guard = self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut live = guard.clone();
            if live.supported {
                live.delegated_active = live_delegated;
                // SCM 尚未确认 Running 或处于 StartPending / StopPending 时不可宣称 IPC 已就绪。
                let scm_confirmed_running = live.running && !live.starting && !live.stopping;
                live.ipc_online = live_ipc_online && scm_confirmed_running;
                live.ipc_connection_failed =
                    !live.ipc_online && scm_confirmed_running && live_ipc_failed;
                live.desired_config_revision = desired_config_revision;
                live.synced_config_revision = synced_config_revision;
                if live != *guard {
                    *guard = live.clone();
                }
            }
            live
        };
        if cfg!(windows) && !is_isolated_runtime() && cached.supported {
            let should_refresh = {
                let mut ts = self
                    .runtime
                    .host_service_status_refreshed_at
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if ts.elapsed() >= Duration::from_secs(2) {
                    *ts = Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_refresh {
                let rt = Arc::clone(&self.runtime);
                self.runtime.runtime_handle.spawn(async move {
                    let delegated = rt.is_service_delegated();
                    let fresh = tokio::task::spawn_blocking(move || {
                        probe_host_service_snapshot_with_ipc(delegated, false)
                    })
                    .await;
                    match fresh {
                        Ok(Ok(mut fresh)) => {
                            // 在阻塞式 SCM 查询返回后再读取最新服务连接与收敛快照，避免旧快照覆写最新在线态。
                            let ipc_online =
                                rt.service_host.as_ref().is_some_and(|svc| svc.is_online());
                            let ipc_connection_failed = rt
                                .service_host
                                .as_ref()
                                .is_some_and(|svc| svc.connection_failed());
                            let convergence = rt
                                .service_host
                                .as_ref()
                                .map(|svc| svc.convergence_snapshot());
                            let scm_confirmed_running =
                                fresh.running && !fresh.starting && !fresh.stopping;
                            fresh.delegated_active = rt.is_service_delegated();
                            fresh.ipc_online = ipc_online && scm_confirmed_running;
                            fresh.ipc_connection_failed =
                                !fresh.ipc_online && scm_confirmed_running && ipc_connection_failed;
                            fresh.desired_config_revision = convergence
                                .as_ref()
                                .map_or(0, |state| state.desired_config_revision);
                            fresh.synced_config_revision = convergence
                                .as_ref()
                                .map_or(0, |state| state.synced_config_revision);
                            let changed = {
                                let mut guard = rt
                                    .cached_host_service_status
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                let diff = *guard != fresh;
                                *guard = fresh;
                                diff
                            };
                            if changed {
                                let _ = rt
                                    .window_cmd_tx
                                    .send(WindowCommand::RefreshConsoleSnapshots);
                            }
                        }
                        Ok(Err(err)) => {
                            // SCM 临时查询失败绝不覆写为「未安装」或破坏已有缓存。
                            warn!("Background refresh of the system service status failed; keeping the last known status: {err}");
                        }
                        Err(err) => {
                            warn!("The background task refreshing the system service status failed: {err}");
                        }
                    }
                });
            }
        }
        cached
    }
}
