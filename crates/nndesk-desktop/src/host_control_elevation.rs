//! 桌面内嵌被控端物理分辨率不匹配提示与远程高权限系统服务启用执行器（`host_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{ControlMessage, SystemControlKind};
use nndesk_infrastructure::{
    DriverSetupAction, HOST_CONTROL_PIPE_NAME, HostServiceAdoptPayload, HostServiceConfigPatch,
    HostServiceRequest, HostServiceResponse, HostServiceRuntimeState, InfraError,
    NNDESK_SERVICE_NAME, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, encode_host_secret_b64,
    endpoint_id_from_ed25519_seed, launch_elevated_host_driver_setup, query_windows_service_status,
    send_host_control_request,
};
use tracing::{info, warn};

use super::{
    run_blocking_bounded,
    topology::{enumerate_displays_blocking, switch_runner_and_broadcast_topology},
};
use crate::{
    host_control::{ControlRxContext, restore_power_guard_bounded, send_system_control_ack},
    ui_bridge::{is_isolated_runtime, schedule_self_relaunch_and_quit},
};

/// 远程请求 UAC 提权安装并启动系统服务的有界等待上限（预留被控端用户阅读并点击 UAC 弹窗的时间，同时防止永久挂起）。
const ELEVATION_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(90);

/// 生产环境确认 `NNDeskHostService` 已进入运行/启动中状态、即将自重启切入服务托管前向主控端回发的权威提示文案。
pub const AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL: &str =
    "被控端高权限系统服务已就绪，正在自动切换至服务托管并重连…";

/// 触发被控端桌面进程自重启前用于确保 QUIC 控制回执帧刷出的有界让步时长（300ms）。
pub const AUTO_SWITCH_QUIC_FLUSH_DELAY: Duration = Duration::from_millis(300);

/// 远程安装并启动 `NNDeskHostService` 后、发出 `HostServiceTakeover` 前等待控制管道就绪并移交 `host_seed` 的有界预算。
const PRE_TAKEOVER_ADOPT_PIPE_BUDGET: Duration = Duration::from_secs(6);
const PRE_TAKEOVER_RESPAWN_BUDGET: Duration = Duration::from_secs(6);
const PRE_TAKEOVER_IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// 当物理屏不支持请求分辨率且被控端未启用虚拟屏驱动导致超级屏回退亦不可用时，返回给终端用户的统一中文提示（严禁裸露内部英文标识）。
pub const PHYSICAL_DISPLAY_FALLBACK_USER_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 判断 `set_display_mode` 错误消息是否命中物理屏分辨率上限/模式不匹配标记（`physical_display_mode_mismatch`）。
///
/// 设计原因：基础设施层在物理屏 EDID 不含请求分辨率时通过该特征码通知组合根自动回退至独占超级屏，组合根必须拦截消费而绝不原样透传给 UI。
pub fn is_physical_display_mode_mismatch(error_message: &str) -> bool {
    error_message.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE)
}

/// 按“先探测 SCM 服务运行态，未运行时再经受控白名单触发 UAC 安装并回读核验”的闭环执行远程高权限服务启用。
///
/// 设计原因与取舍：
/// - 抽离平台判断、SCM 查询与受控 UAC 拉起闭包，使外置测试可确定性覆盖全部分支，而绝不在自动化测试中弹出真实系统 UAC 窗口；
/// - 生产环境固定绑定 `NNDESK_SERVICE_NAME` 与 `DriverSetupAction::InstallHostService` 白名单枚举，杜绝任何外部参数注入。
pub fn execute_input_elevation_with<Q, L>(
    is_windows: bool,
    mut query_status: Q,
    launch_setup: L,
) -> Result<String, String>
where
    Q: FnMut() -> Result<HostServiceRuntimeState, InfraError>,
    L: FnOnce() -> Result<(), InfraError>,
{
    if !is_windows {
        return Err("被控端当前非 Windows 平台，暂不支持启用 Windows 高权限系统服务".to_owned());
    }

    if matches!(
        query_status(),
        Ok(HostServiceRuntimeState::Running | HostServiceRuntimeState::StartPending)
    ) {
        return Ok(
            "被控端后台系统服务已在运行，重连会话或重启被控端 nnDesk 后即可操控高权限窗口"
                .to_owned(),
        );
    }

    launch_setup().map_err(|err| format!("启用被控端高权限系统服务未完成：{err}"))?;

    match query_status() {
        Ok(HostServiceRuntimeState::Running | HostServiceRuntimeState::StartPending) => Ok(
            "被控端后台系统服务已安装并启动，重连会话或重启被控端 nnDesk 后即可操控高权限窗口"
                .to_owned(),
        ),
        Ok(other) => Err(format!(
            "被控端系统服务安装已执行，但当前服务状态仍为 {other:?}，请在被控端检查权限或服务日志"
        )),
        Err(err) => Err(format!("被控端系统服务安装后回读状态失败：{err}")),
    }
}

/// 执行远程一键提权成功后的回执下发与生产环境桌面端服务托管自重启编排。
///
/// 设计原因、约束与取舍：
/// - 生产环境（`can_auto_relaunch == true`，即 `!is_isolated_runtime()` 且持有 `window_cmd_tx`）确认
///   `NNDeskHostService` 进入 `Running | StartPending` 后，先下发结构化 `HostServiceTakeover` 通知并让步 `flush_delay` 刷出 QUIC 帧，
///   随后调度等待旧 PID 退出的自重启交接；若自重启调度失败则立即补发 `EnableHostService` 静态引导回执，绝不吞错让主控端干等；
/// - 隔离测试环境或无窗口控制通道时仅回发 `EnableHostService` 静态成功文案，绝不误触发测试运行器自重启。
pub async fn finalize_elevation_success_with<S, F, R>(
    can_auto_relaunch: bool,
    fallback_detail: String,
    flush_delay: Duration,
    mut send_ack: S,
    relaunch_fn: R,
) -> bool
where
    S: FnMut(SystemControlKind, String) -> F,
    F: Future<Output = ()>,
    R: FnOnce() -> bool,
{
    if can_auto_relaunch {
        send_ack(
            SystemControlKind::HostServiceTakeover,
            AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL.to_owned(),
        )
        .await;
        if !flush_delay.is_zero() {
            tokio::time::sleep(flush_delay).await;
        }
        if relaunch_fn() {
            return true;
        }
        send_ack(SystemControlKind::EnableHostService, fallback_detail).await;
        false
    } else {
        send_ack(SystemControlKind::EnableHostService, fallback_detail).await;
        false
    }
}

/// RAII 并发防重入守卫：移入 `spawn_blocking` 阻塞线程内部持有，确保 90s 等待超时不会提前释放单飞位而并发弹出第二个 UAC 窗。
struct ElevationInProgressGuard(Arc<AtomicBool>);

impl Drop for ElevationInProgressGuard {
    /// 阻塞安装/提权调用真正返回后释放进程级单飞原子位，允许后续重试。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 采集当前内嵌被控端用于 `AdoptAndSync` / `UpdateConfig` 移交给 `NNDeskHostService` 的完整配置补丁。
///
/// 设计原因：与 `runtime_bootstrap::connect_service_host_and_select_seed` 保持 100% 字段对齐，
/// 必须同步携带 `unattended_secret_b64`、`account_session_json`、`allow_same_account` 与 `enable_lan_discovery`，
/// 确保主控端在 `HostServiceTakeover` 后立即自动重连时，系统服务不会因缺失无人值守密钥或同账号会话而返回 `AuthFailed`。
async fn build_pre_takeover_service_config_patch(ctx: &ControlRxContext) -> HostServiceConfigPatch {
    if let Some(builder) = &ctx.service_adopt_patch_builder {
        builder().await
    } else {
        HostServiceConfigPatch {
            device_name: Some(ctx.deps.orchestrator.host_name()),
            relay_policy: Some(ctx.deps.endpoint.relay_policy()),
            access_policy: Some(
                crate::account_sync::strip_dynamic_same_account_trusted_peers(
                    ctx.deps.orchestrator.access_policy(),
                ),
            ),
            allow_file_transfer: Some(ctx.deps.allow_file_transfer.load(Ordering::Relaxed)),
            ..HostServiceConfigPatch::default()
        }
    }
}

/// 在向主控端发出 `HostServiceTakeover` 并退出旧 `nnDesk.exe` 之前，提前通过控制管道将当前宿主 32 字节 `host_seed`
/// 与全量安全/鉴权配置移交（`AdoptAndSync`）给刚启动的 `NNDeskHostService` 并等待服务以同一 `EndpointId` 重启就绪。
///
/// 设计原因：避免主控端在收到 `HostServiceTakeover` 后按旧 `EndpointId` 自动重连时，新安装的系统服务尚持有随机临时种子
/// 或缺少 `unattended_secret_b64` / `account_session_json` / `allow_same_account` 导致 `AuthFailed` 拒连或重连超时。
async fn adopt_host_seed_into_service_before_takeover(ctx: &ControlRxContext) {
    let host_seed = ctx.deps.endpoint.secret_key_bytes();
    let Ok(expected_ep) = endpoint_id_from_ed25519_seed(&host_seed) else {
        return;
    };
    let pipe_name = HOST_CONTROL_PIPE_NAME;
    let pipe_deadline = Instant::now() + PRE_TAKEOVER_ADOPT_PIPE_BUDGET;
    let mut initial_snap = None;
    while Instant::now() < pipe_deadline {
        if let Ok(HostServiceResponse::Snapshot(snap)) = send_host_control_request(
            pipe_name,
            &HostServiceRequest::GetSnapshot,
            PRE_TAKEOVER_IPC_TIMEOUT,
        )
        .await
        {
            initial_snap = Some(snap);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let Some(snap) = initial_snap else {
        warn!(
            "服务托管切换前等待 NNDeskHostService 控制管道超时，将交由重启后的桌面端补完身份移交"
        );
        return;
    };
    let config = build_pre_takeover_service_config_patch(ctx).await;
    let wire_config = if snap.config_revision.is_none() {
        config.into_legacy_clear_compatible()
    } else {
        config
    };
    if snap.identity_adopted {
        if snap.endpoint_id == expected_ep {
            let _ = send_host_control_request(
                pipe_name,
                &HostServiceRequest::UpdateConfig(wire_config),
                PRE_TAKEOVER_IPC_TIMEOUT,
            )
            .await;
        } else {
            warn!(
                service_endpoint = %snap.endpoint_id.short_label(),
                expected_endpoint = %expected_ep.short_label(),
                "NNDeskHostService 已采用其他节点身份，拒绝在托管切换前覆盖 AdoptAndSync"
            );
        }
        return;
    }

    let adopt_payload = HostServiceAdoptPayload {
        node_seed_b64: encode_host_secret_b64(&host_seed),
        config: wire_config,
    };
    match send_host_control_request(
        pipe_name,
        &HostServiceRequest::AdoptAndSync(adopt_payload),
        Duration::from_secs(3),
    )
    .await
    {
        Ok(HostServiceResponse::AdoptedRestarting) => {
            let respawn_deadline = Instant::now() + PRE_TAKEOVER_RESPAWN_BUDGET;
            while Instant::now() < respawn_deadline {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Ok(HostServiceResponse::Snapshot(next_snap)) = send_host_control_request(
                    pipe_name,
                    &HostServiceRequest::GetSnapshot,
                    PRE_TAKEOVER_IPC_TIMEOUT,
                )
                .await
                    && next_snap.endpoint_id == expected_ep
                {
                    info!(
                        endpoint_id = %expected_ep.short_label(),
                        "远程提权前已将 host_seed 移交 NNDeskHostService 并确认同 EndpointId 重启就绪"
                    );
                    return;
                }
            }
            warn!("远程提权身份移交后等待系统服务以同 EndpointId 重启超时，仍继续切换托管");
        }
        Ok(HostServiceResponse::Snapshot(next_snap)) if next_snap.endpoint_id == expected_ep => {
            info!(
                endpoint_id = %expected_ep.short_label(),
                "NNDeskHostService 已同步持有当前 host_seed，准备移交托管"
            );
        }
        Ok(other) => {
            warn!("远程提权预移交 AdoptAndSync 返回非预期响应：{other:?}");
        }
        Err(err) => {
            warn!("远程提权预移交 host_seed 至系统服务失败（将由重启后桌面端补完）：{err}");
        }
    }
}

/// 异步派发 `ControlMessage::RequestInputElevation`（仅限 `FullControl` 会话）：
/// 在有界阻塞任务中检测 `NNDeskHostService` 状态并按需拉起受控 UAC 服务安装，完成后回发结构化 `EnableHostService` 或 `HostServiceTakeover`。
pub(crate) fn spawn_request_input_elevation_op(ctx: Arc<ControlRxContext>) {
    if ctx.elevation_in_progress.swap(true, Ordering::AcqRel) {
        tokio::spawn(async move {
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::EnableHostService,
                false,
                Some(
                    "被控端正在等待启用高权限系统服务的管理员权限确认（UAC），请先在被控端完成确认"
                        .to_owned(),
                ),
            )
            .await;
        });
        return;
    }

    let flag_guard = ElevationInProgressGuard(Arc::clone(&ctx.elevation_in_progress));
    tokio::spawn(async move {
        // 将单飞守卫移入阻塞线程内部：即使外部 90s 超时返回，只要被控端 UAC 弹窗尚未关闭就不会放行并发重复弹窗。
        let blocking = tokio::task::spawn_blocking(move || {
            let _hold = flag_guard;
            execute_input_elevation_with(
                cfg!(windows),
                || query_windows_service_status(NNDESK_SERVICE_NAME),
                || launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService),
            )
        });

        let outcome = tokio::select! {
            _ = ctx.cancel_ctrl.cancelled() => return,
            timed = tokio::time::timeout(ELEVATION_CONTROL_OP_TIMEOUT, blocking) => match timed {
                Ok(Ok(res)) => res,
                Ok(Err(join_err)) => Err(format!("启用被控端高权限系统服务任务异常：{join_err}")),
                Err(_) => Err(
                    "等待被控端启用高权限系统服务的管理员权限确认（UAC）超时（90s）".to_owned(),
                ),
            }
        };

        match outcome {
            Ok(fallback_detail) => {
                let relaunch_tx = (!is_isolated_runtime())
                    .then(|| ctx.window_cmd_tx.clone())
                    .flatten();
                let will_relaunch = relaunch_tx.is_some();
                if will_relaunch {
                    ctx.power_guard.begin_service_handoff();
                    adopt_host_seed_into_service_before_takeover(&ctx).await;
                }
                let peer_ctrl = Arc::clone(&ctx.peer_ctrl);
                let webrtc_slot = ctx.webrtc_slot.clone();
                let scheduled = finalize_elevation_success_with(
                    will_relaunch,
                    fallback_detail,
                    AUTO_SWITCH_QUIC_FLUSH_DELAY,
                    move |kind, detail| {
                        let peer_ctrl = Arc::clone(&peer_ctrl);
                        let webrtc_slot = webrtc_slot.clone();
                        async move {
                            send_system_control_ack(
                                &peer_ctrl,
                                &webrtc_slot,
                                kind,
                                true,
                                Some(detail),
                            )
                            .await;
                        }
                    },
                    move || {
                        relaunch_tx
                            .as_ref()
                            .is_some_and(schedule_self_relaunch_and_quit)
                    },
                )
                .await;
                if will_relaunch && !scheduled {
                    ctx.power_guard.cancel_service_handoff();
                }
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, "远程请求启用高权限系统服务未成功：{reason}");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::EnableHostService,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListDisplayModes`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let modes = match run_blocking_bounded("枚举显示器分辨率档位", move || {
            sys.list_display_modes(display_id)
        })
        .await
        {
            Ok(list) => list,
            Err(reason) => {
                warn!(session_id = %ctx.session_id, display_id, "{reason}");
                Vec::new()
            }
        };
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(
                &ctx.peer_ctrl,
                &ControlMessage::DisplayModesList { display_id, modes },
            )
            .await;
    });
}

/// 缩放等待期间也可能关屏，等待前固定代际以免随后返回过期的成功回执。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统 DPI 缩放", move || {
            sys.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                let base_gen = ctx.orchestrator.displays_with_generation().0;
                tokio::time::sleep(Duration::from_millis(120)).await;
                let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    base_gen,
                    refreshed,
                    SystemControlKind::DisplayScale,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListInstalledApps`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let apps =
            match run_blocking_bounded("枚举已安装应用", move || sys.list_installed_apps()).await
            {
                Ok(list) => list,
                Err(reason) => {
                    warn!(session_id = %ctx.session_id, "{reason}");
                    Vec::new()
                }
            };
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer_ctrl, &ControlMessage::InstalledAppsList { apps })
            .await;
    });
}
