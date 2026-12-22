//! Windows 防窥保护幕 GUI 线程控制器与统一隐私屏生命周期/恢复账本实现。
//!
//! @author kongweiguang

#![cfg(windows)]

#[path = "win_privacy_curtain_hooks.rs"]
mod win_privacy_curtain_hooks;

use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nndesk_domain::PrivacyScreenMode;
use tracing::warn;
use win_privacy_curtain_hooks::{
    GuiHooks, handle_physical_emergency_exit, reset_hotkey_tracker, sync_tls_curtains,
};
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, WPARAM},
    Graphics::Gdi::{InvalidateRect, UpdateWindow},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};

use crate::{
    error::InfraError,
    platform::{
        privacy_lifecycle::{
            PRIVACY_TRANSITION_TIMEOUT, PrivacyCompletionDecision, PrivacyLifecycleController,
            PrivacyLifecyclePhase, PrivacyResource, PrivacyTransitionToken,
        },
        win_privacy_curtain::{
            apply_true_power_off_or_cursor_fallback, is_privacy_takeover_active,
            release_true_power_off_and_cursor, release_true_power_off_and_cursor_detailed,
        },
        win_privacy_curtain_render::clear_curtain_artwork_cache,
        win_privacy_curtain_wnd::*,
    },
};

const WM_APP_CURTAIN_CMD: u32 = WM_APP + 0x41;
pub(super) const WM_APP_CURTAIN_EMERGENCY: u32 = WM_APP + 0x43;
pub(super) const TOPMOST_PATROL_INTERVAL_MS: u32 = 500;
const COMMAND_REPLY_TIMEOUT: Duration = PRIVACY_TRANSITION_TIMEOUT;
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(800);

static CONTROLLER: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();
static LIFECYCLE: OnceLock<Mutex<PrivacyLifecycleController>> = OnceLock::new();
pub(super) static ACTIVE_MODE_TAG: AtomicU8 = AtomicU8::new(0);
pub(super) static HOOK_CMD_HWND: AtomicIsize = AtomicIsize::new(0);

/// 构造统一的 `privacy_screen` 系统控制错误对象。
fn gui_err(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: reason.into(),
    }
}

/// 访问全局统一隐私屏生命周期控制器（短临界区，不跨阻塞调用持锁）。
pub(super) fn with_lifecycle<R>(f: impl FnOnce(&mut PrivacyLifecycleController) -> R) -> R {
    let mut guard = LIFECYCLE
        .get_or_init(|| Mutex::new(PrivacyLifecycleController::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    f(&mut guard)
}

/// 读取是否存在待恢复资源责任。
pub(crate) fn privacy_recovery_pending() -> bool {
    with_lifecycle(|c| c.recovery_pending())
}

enum CurtainCommand {
    ApplyMode {
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<PrivacyApplyOutcome, InfraError>>,
    },
    CompensateOff {
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
    },
    RollbackActiveMode {
        token: PrivacyTransitionToken,
        prior_mode: PrivacyScreenMode,
        prior_resources: Vec<PrivacyResource>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

/// GUI 线程执行模式切换后的可验证结果。
#[derive(Clone, Debug)]
pub(crate) struct PrivacyApplyOutcome {
    pub effective: PrivacyScreenMode,
    pub recovery_pending: bool,
}

struct CurtainRuntime {
    cmd_hwnd_raw: isize,
    cmd_tx: mpsc::Sender<CurtainCommand>,
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl CurtainRuntime {
    /// 启动绑定当前活动输入桌面的防窥幕布专用 Win32 GUI 线程并等待命令窗口就绪。
    /// 超时时通过原子凭证通知迟到线程自行清理命令窗口并退出，避免遗留孤立 GUI 线程。
    fn spawn() -> Result<Self, InfraError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CurtainCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, InfraError>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cmd_tx_for_thread = cmd_tx.clone();

        let join = thread::Builder::new()
            .name("nndesk-privacy-curtain".to_owned())
            .spawn(move || {
                let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
                run_curtain_gui_loop(cmd_rx, cmd_tx_for_thread, ready_tx, cancelled_for_thread);
                let _ = done_tx.send(());
            })
            .map_err(|e| {
                gui_err(format!(
                    "Failed to start the Windows privacy curtain GUI thread: {e}"
                ))
            })?;

        match ready_rx.recv_timeout(COMMAND_REPLY_TIMEOUT) {
            Ok(Ok(cmd_hwnd_raw)) => Ok(Self {
                cmd_hwnd_raw,
                cmd_tx,
                done_rx,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                cancelled.store(true, Ordering::Release);
                Err(err)
            }
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                let _ = cmd_tx.send(CurtainCommand::Shutdown);
                Err(gui_err(
                    "Timed out waiting for the Windows privacy curtain GUI thread to initialize; the late thread was told to clean up and exit",
                ))
            }
        }
    }

    /// 向防窥 GUI 线程发送模式切换请求并有界阻塞等待执行结果回执。
    fn apply_mode(
        &mut self,
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
    ) -> Result<PrivacyApplyOutcome, InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::ApplyMode {
                token,
                ticket,
                reply: reply_tx,
            })
            .map_err(|_| gui_err("The privacy curtain GUI thread command channel is closed"))?;
        self.wake();
        reply_rx.recv_timeout(COMMAND_REPLY_TIMEOUT).map_err(|_| {
            gui_err("Timed out waiting for the Windows privacy curtain mode switch acknowledgment")
        })?
    }

    /// 已有 Active 幕布二次切换中途票据失效时，在 GUI 线程本地恢复原模式与资源账本；
    /// 若原模式为 `Off`，则同步完整拆卸本轮新建幕布与取色/光标资源，绝不留黑幕在屏。
    fn rollback_active_mode(
        &mut self,
        token: PrivacyTransitionToken,
        prior_mode: PrivacyScreenMode,
        prior_resources: Vec<PrivacyResource>,
    ) -> Result<(), InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::RollbackActiveMode {
                token,
                prior_mode,
                prior_resources,
                reply: reply_tx,
            })
            .map_err(|_| gui_err("The privacy curtain GUI thread command channel is closed"))?;
        self.wake();
        reply_rx.recv_timeout(COMMAND_REPLY_TIMEOUT).map_err(|_| {
            gui_err("Timed out waiting for the Windows privacy curtain rollback acknowledgment")
        })?
    }

    /// 超时或撤权后异步投递补偿关闭命令，不阻塞调用方二次超时。
    fn enqueue_compensation(
        &self,
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
    ) {
        if self
            .cmd_tx
            .send(CurtainCommand::CompensateOff { token, ticket })
            .is_ok()
        {
            self.wake();
        }
    }

    /// 唤醒 GUI 消息循环处理待执行命令。
    fn wake(&self) {
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        if unsafe { PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)) }
            .is_err()
        {
            warn!("防窥 GUI 线程唤醒消息投递失败");
        }
    }

    /// 通知防窥 GUI 线程优雅卸载钩子与幕布窗口，并有界等待线程汇合；重复调用幂等无副作用。
    fn teardown(&mut self) {
        if self.join.is_none() {
            return;
        }
        if self.cmd_tx.send(CurtainCommand::Shutdown).is_err() {
            warn!("防窥 GUI 线程命令通道已关闭，无法投递优雅退出指令");
        }
        self.wake();
        if self.done_rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT).is_ok()
            && let Some(handle) = self.join.take()
            && handle.join().is_err()
        {
            warn!("防窥 GUI 线程退出汇合失败");
        } else if self.join.is_some() {
            warn!("防窥 GUI 线程退出等待超时，触发强制清理后标记已收尾");
            self.join.take();
        }
    }
}

impl Drop for CurtainRuntime {
    /// 控制器销毁时自动触发 GUI 线程优雅关闭。
    fn drop(&mut self) {
        self.teardown();
    }
}

/// 读取当前实时生效的防窥模式。
pub(crate) fn active_mode() -> PrivacyScreenMode {
    match ACTIVE_MODE_TAG.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// 供幕布窗口过程在 DPI 同步失败时请求 GUI 线程重建幕布。
pub(crate) fn request_curtain_rebuild_from_window() {
    let raw = HOOK_CMD_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let cmd_hwnd = HWND(raw as *mut c_void);
        let _ = unsafe {
            PostMessageW(
                Some(cmd_hwnd),
                WM_APP_CURTAIN_DISPLAY_CHANGE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

/// 输入锁后台重试确认解除后，把生命周期账本中的 `InputLockReference` 恢复责任清除。
pub(crate) fn confirm_input_lock_resource_recovered() {
    with_lifecycle(|c| {
        c.confirm_resource_recovered(PrivacyResource::InputLockReference);
        if c.target() == PrivacyScreenMode::Off
            && !c.recovery_pending()
            && !c.needs_cleanup_on_exit()
        {
            let _ = c.note_recovery_attempt(Ok(()), Instant::now());
        }
        publish_active_mode(c);
    });
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// 将 `PrivacyScreenMode` 编码为原子无锁模式标志值。
fn encode_mode_tag(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 按已确认实际生效模式更新全局标签；恢复异常期间保留最后一次真实确认态，绝不提前清零。
pub(super) fn publish_active_mode(lifecycle: &mut PrivacyLifecycleController) {
    ACTIVE_MODE_TAG.store(
        encode_mode_tag(lifecycle.effective_mode()),
        Ordering::Release,
    );
}

/// 统一切换入口：所有开启/关闭都经生命周期控制器代次与恢复账本，不再独立超时。
pub(crate) fn set_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    set_mode_inner(mode, None)
}

/// 带显式凭证票据的切换入口：跨 GUI 队列传递票据并在真正调用 OS 副作用前再次原子校验。
pub(crate) fn set_mode_with_ticket(
    mode: PrivacyScreenMode,
    ticket: nndesk_application::SecurityCommandTicket,
) -> Result<(), InfraError> {
    ticket.check().map_err(|err| gui_err(err.to_string()))?;
    set_mode_inner(mode, Some(ticket))
}

fn set_mode_inner(
    mode: PrivacyScreenMode,
    ticket: Option<nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    let slot = CONTROLLER.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| gui_err("The Windows privacy curtain controller lock is poisoned"))?;
    // 拿控制器串行锁后先校验票据再决定是否 begin：过期票据绝不创建/污染全局生命周期事务。
    if let Some(ticket) = &ticket {
        ticket.check().map_err(|err| gui_err(err.to_string()))?;
    }
    let now = Instant::now();
    let direct_off = mode == PrivacyScreenMode::Off
        && guard.is_none()
        && !with_lifecycle(|c| c.needs_cleanup_on_exit());
    let token = with_lifecycle(|c| c.begin(mode, now));

    if direct_off {
        if let Some(ticket) = &ticket
            && let Err(err) = ticket.check()
        {
            with_lifecycle(|c| c.abort_uncommitted(token));
            return Err(gui_err(err.to_string()));
        }
        let res = release_true_power_off_and_cursor();
        if res.is_ok()
            && let Some(ticket) = &ticket
        {
            ticket.record_outcome(false);
        }
        return finalize_direct_off(token, res, now);
    }

    if guard.is_none() {
        *guard = Some(CurtainRuntime::spawn()?);
    }
    let prior_mode = active_mode();
    let prior_active_resources: Vec<PrivacyResource> = with_lifecycle(|c| {
        [
            PrivacyResource::CurtainWindows,
            PrivacyResource::CursorHidden,
            PrivacyResource::CursorWatchdog,
            PrivacyResource::PhysicalDisplayTakeover,
            PrivacyResource::VirtualDisplaySlot,
            PrivacyResource::CcdWatchdog,
        ]
        .into_iter()
        .filter(|resource| c.has_active_resource(*resource))
        .collect()
    });
    let runtime = guard
        .as_mut()
        .ok_or_else(|| gui_err("Abnormal privacy curtain runtime initialization"))?;
    match runtime.apply_mode(token, ticket.clone()) {
        Ok(outcome) => {
            if let Some(ticket) = &ticket
                && let Err(err) = ticket.check()
            {
                // 副作用提交后票据恰好失效：无论此前是否已有幕布，一律回交 GUI 线程同步回滚/拆卸，
                // 严禁在幕布仍挂在屏幕上时直接 `abort_uncommitted` 把生命周期重置为 Off。
                if mode != PrivacyScreenMode::Off {
                    runtime.rollback_active_mode(token, prior_mode, prior_active_resources)?;
                } else if with_lifecycle(|c| c.can_apply(token)) {
                    with_lifecycle(|c| c.abort_uncommitted(token));
                }
                return Err(gui_err(err.to_string()));
            }
            let decision =
                with_lifecycle(|c| c.complete(token, Ok(outcome.effective), Instant::now()));
            match decision {
                PrivacyCompletionDecision::Applied { phase, effective }
                    if !outcome.recovery_pending
                        && phase != PrivacyLifecyclePhase::RecoveryPending =>
                {
                    with_lifecycle(publish_active_mode);
                    if phase == PrivacyLifecyclePhase::Off && mode == PrivacyScreenMode::Off {
                        let _ = guard.take();
                        crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
                    }
                    if effective == outcome.effective {
                        return Ok(());
                    }
                    Err(gui_err(
                        "The privacy screen's effective mode does not match the acknowledgment",
                    ))
                }
                _ => {
                    let token_off = with_lifecycle(|c| {
                        if c.target() == PrivacyScreenMode::Off {
                            PrivacyTransitionToken {
                                generation: c.generation(),
                                requested: PrivacyScreenMode::Off,
                            }
                        } else {
                            c.force_target_off("Privacy screen resource restore is unconfirmed; continuing the compensating close", Instant::now())
                        }
                    });
                    // 内部运行期失败补偿走生命周期 token_off 校验，不附带要求 `cancelled == true` 的撤销票据。
                    runtime.enqueue_compensation(token_off, None);
                    with_lifecycle(publish_active_mode);
                    Err(gui_err(
                        "Privacy screen resource restore is unconfirmed; moved to RecoveryPending for continuous restore",
                    ))
                }
            }
        }
        Err(err) => {
            let ticket_aborted = ticket
                .as_ref()
                .is_some_and(|ticket| ticket.check().is_err());
            let token_current = with_lifecycle(|c| c.can_apply(token));
            if ticket_aborted || !token_current {
                // 过期/被替代票据直接返回：严禁写 RecoveryPending、补偿撤幕或触碰新 owner 状态。
                if ticket_aborted {
                    with_lifecycle(|c| c.abort_uncommitted(token));
                }
                return Err(err);
            }
            let now = Instant::now();
            let token_off = with_lifecycle(|c| {
                c.complete(token, Err(err.to_string()), now);
                PrivacyTransitionToken {
                    generation: c.generation(),
                    requested: PrivacyScreenMode::Off,
                }
            });
            // 原生 OS 失败但凭证尚未被撤销时，内部补偿关闭仅受生命周期代次门控。
            runtime.enqueue_compensation(token_off, None);
            with_lifecycle(publish_active_mode);
            Err(err)
        }
    }
}

/// 无 GUI 运行时直接关闭路径的账本收尾（唯一 complete 入口）。
fn finalize_direct_off(
    token: PrivacyTransitionToken,
    res: Result<(), InfraError>,
    now: Instant,
) -> Result<(), InfraError> {
    let decision = match res {
        Ok(()) => with_lifecycle(|c| c.complete(token, Ok(PrivacyScreenMode::Off), now)),
        Err(err) => {
            let message = err.to_string();
            let _ = with_lifecycle(|c| c.complete(token, Err(message), now));
            with_lifecycle(publish_active_mode);
            return Err(err);
        }
    };
    with_lifecycle(publish_active_mode);
    match decision {
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Off,
            ..
        } => Ok(()),
        PrivacyCompletionDecision::Failed { error, .. } => Err(gui_err(error)),
        _ => Err(gui_err(
            "Closing the privacy screen moved to the restore-pending state",
        )),
    }
}

/// 由当前票据派生同凭证的撤销补偿票据，只允许仍被撤销且未被新代次接管的补偿执行。
fn compensation_ticket(
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Option<nndesk_application::SecurityCommandTicket> {
    ticket
        .filter(|ticket| !ticket.is_conditional_privacy_release())
        .map(|ticket| nndesk_application::SecurityCommandTicket::compensation(ticket.credential()))
}

/// 关闭并释放全局防窥幕布线程与任何防窥接管状态。
pub(crate) fn shutdown() {
    if let Some(slot) = CONTROLLER.get()
        && let Ok(mut guard) = slot.lock()
        && let Some(mut runtime) = guard.take()
    {
        runtime.teardown();
    }
    let now = Instant::now();
    let token = with_lifecycle(|c| {
        c.begin_all_recovery();
        c.begin(PrivacyScreenMode::Off, now)
    });
    let report = release_true_power_off_and_cursor_detailed();
    if report.takeover_released.is_ok() {
        with_lifecycle(|c| {
            c.confirm_resource_recovered(PrivacyResource::CurtainWindows);
            c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
        });
    }
    if report.cursor_restored.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorHidden));
    }
    if report.physical_display.is_confirmed() && report.ccd_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CcdWatchdog));
    }
    if report.cursor_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorWatchdog));
    }
    let res = report.combined();
    if let Err(err) = finalize_direct_off(token, res, now) {
        warn!("关闭防窥幕布时直接关闭路径未能完全确认恢复：{err}");
    }
}

/// 由宿主会话退出/进程退出兜底调用：按真实资源账本强制补偿关闭，忽略会话层布尔标记。
pub fn reconcile_privacy_resources_for_exit() -> Result<(), InfraError> {
    let needs_work = with_lifecycle(|c| c.needs_cleanup_on_exit() || c.recovery_pending());
    if !needs_work && active_mode() == PrivacyScreenMode::Off {
        return Ok(());
    }
    set_mode(PrivacyScreenMode::Off)
}

/// 运行防窥 GUI 专用消息循环：处理模式命令、显示器热重排、定时置顶巡检及物理紧急退出。
fn run_curtain_gui_loop(
    cmd_rx: mpsc::Receiver<CurtainCommand>,
    _cmd_tx: mpsc::Sender<CurtainCommand>,
    ready_tx: mpsc::Sender<Result<isize, InfraError>>,
    cancelled: Arc<AtomicBool>,
) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (hinstance, cmd_hwnd) = match init_window_classes_and_cmd_hwnd() {
        Ok(pair) => {
            HOOK_CMD_HWND.store(pair.1.0 as isize, Ordering::Release);
            let _ = ready_tx.send(Ok(pair.1.0 as isize));
            pair
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    if cancelled.load(Ordering::Acquire) {
        sync_tls_curtains(&[]);
        unsafe {
            let _ = DestroyWindow(cmd_hwnd);
        }
        return;
    }
    let mut hooks = GuiHooks::install(hinstance);
    let mut curtain_hwnds: Vec<HWND> = Vec::new();
    let mut pending_reclaim: Vec<HWND> = Vec::new();
    let mut topology_rebuild_pending = false;
    let mut msg = MSG::default();

    loop {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            break;
        }
        if msg.message == WM_TIMER && hooks.timer != 0 && msg.wParam.0 == hooks.timer {
            if !pending_reclaim.is_empty() {
                reclaim_pending_windows(&curtain_hwnds, &mut pending_reclaim);
            }
            if crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending()
            {
                let _ = crate::platform::physical_input_lock::retry_global_physical_input_unlock();
            }
            if topology_rebuild_pending && active_mode() != PrivacyScreenMode::Off {
                topology_rebuild_pending = !try_rebuild_curtain_windows(
                    hinstance,
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            }
            if privacy_recovery_pending() {
                let _ = recover_privacy_resources_on_gui_thread(
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            } else if active_mode() != PrivacyScreenMode::Off && !curtain_hwnds.is_empty() {
                raise_curtain_windows_topmost(&curtain_hwnds);
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_EMERGENCY {
            handle_physical_emergency_exit(&mut curtain_hwnds, &mut pending_reclaim);
            topology_rebuild_pending = false;
            continue;
        }
        if msg.message == WM_APP_CURTAIN_CMD {
            let mut should_quit = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    CurtainCommand::ApplyMode {
                        token,
                        ticket,
                        reply,
                    } => {
                        let result = apply_mode_step(
                            hinstance,
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            &mut topology_rebuild_pending,
                            token,
                            ticket.as_ref(),
                        );
                        let _ = reply.send(result);
                    }
                    CurtainCommand::CompensateOff { token, ticket } => {
                        compensate_off_on_gui_thread(
                            hinstance,
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            ticket.as_ref(),
                        );
                        topology_rebuild_pending = false;
                    }
                    CurtainCommand::RollbackActiveMode {
                        token,
                        prior_mode,
                        prior_resources,
                        reply,
                    } => {
                        let result = rollback_active_mode_on_gui_thread(
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            prior_mode,
                            &prior_resources,
                        );
                        let _ = reply.send(result);
                    }
                    CurtainCommand::Shutdown => {
                        let now = Instant::now();
                        let token = with_lifecycle(|c| c.begin(PrivacyScreenMode::Off, now));
                        let _ = teardown_and_confirm_on_gui_thread(
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            now,
                        );
                        should_quit = true;
                        break;
                    }
                }
            }
            if should_quit {
                hooks.teardown(Some(cmd_hwnd));
                unsafe { PostQuitMessage(0) };
                return;
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_DISPLAY_CHANGE {
            let (mut pending, ch) = (MSG::default(), Some(cmd_hwnd));
            while unsafe {
                PeekMessageW(
                    &mut pending,
                    ch,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    PM_REMOVE,
                )
                .as_bool()
            } {}
            if active_mode() != PrivacyScreenMode::Off && !curtain_hwnds.is_empty() {
                topology_rebuild_pending = !try_rebuild_curtain_windows(
                    hinstance,
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    let now = Instant::now();
    let token = with_lifecycle(|c| c.begin(PrivacyScreenMode::Off, now));
    if let Err(err) =
        teardown_and_confirm_on_gui_thread(&mut curtain_hwnds, &mut pending_reclaim, token, now)
    {
        warn!("防窥 GUI 循环退出时仍有资源未确认恢复：{err}");
    }
    hooks.teardown(Some(cmd_hwnd));
}

/// 按给定资源快照精确还原生命周期账本的正常持有集合，避免回滚/失效路径残留幽灵资源记录。
fn restore_lifecycle_resources(
    lifecycle: &mut PrivacyLifecycleController,
    resources: &[PrivacyResource],
) {
    for resource in [
        PrivacyResource::CurtainWindows,
        PrivacyResource::CursorHidden,
        PrivacyResource::CursorWatchdog,
        PrivacyResource::PhysicalDisplayTakeover,
        PrivacyResource::VirtualDisplaySlot,
        PrivacyResource::CcdWatchdog,
    ] {
        if resources.contains(&resource) {
            lifecycle.activate_resource(resource);
        } else {
            lifecycle.confirm_resource_recovered(resource);
        }
    }
}

/// 票据在副作用提交后失效时的 GUI 线程同步回滚：
/// 原为 Active 则恢复原模式与原幕布，原为 Off 则立即拆卸新建幕布与取色/光标资源。
fn rollback_active_mode_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    prior_mode: PrivacyScreenMode,
    prior_resources: &[PrivacyResource],
) -> Result<(), InfraError> {
    if prior_mode == PrivacyScreenMode::Off {
        let now = Instant::now();
        let off_token = with_lifecycle(|c| {
            c.force_target_off("The ticket expired after commit; rolling back and closing the newly created privacy curtain", now)
        });
        return teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, off_token, now);
    }
    let restored = match apply_true_power_off_or_cursor_fallback(prior_mode) {
        Ok(restored) => restored,
        Err(err) => {
            let reason = format!(
                "Rolling back to the original privacy mode failed; restore responsibility is kept for the patrol: {err}"
            );
            with_lifecycle(|c| {
                let _ = c.complete(token, Err(reason.clone()), Instant::now());
            });
            return Err(gui_err(reason));
        }
    };
    if restored != prior_mode {
        let reason = format!(
            "Rolling back to the original privacy mode is unconfirmed: expected {prior_mode:?}, actual {restored:?}"
        );
        with_lifecycle(|c| {
            let _ = c.complete(token, Err(reason.clone()), Instant::now());
        });
        return Err(gui_err(reason));
    }
    ACTIVE_MODE_TAG.store(encode_mode_tag(prior_mode), Ordering::Release);
    for &hwnd in curtain_hwnds.iter() {
        // SAFETY: hwnd 来自本 GUI 线程保留的活动幕布窗口集合。
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    with_lifecycle(|c| {
        restore_lifecycle_resources(c, prior_resources);
        c.abort_uncommitted(token);
        publish_active_mode(c);
    });
    Ok(())
}

/// 新建幕布后票据失效：先销毁本轮新建窗口并恢复此前账本；销毁失败保留残留句柄并转入 RecoveryPending。
fn rollback_new_curtain_windows_after_stale_ticket(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    previously_active: &[PrivacyResource],
    ticket_error: &str,
) -> InfraError {
    let now = Instant::now();
    match destroy_all_curtain_windows(curtain_hwnds, pending_reclaim) {
        Ok(()) => {
            clear_curtain_artwork_cache();
            sync_tls_curtains(&[]);
            with_lifecycle(|c| {
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::CursorWatchdog,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::VirtualDisplaySlot,
                    PrivacyResource::CcdWatchdog,
                ] {
                    if !previously_active.contains(&resource) {
                        c.confirm_resource_recovered(resource);
                    }
                }
                c.abort_uncommitted(token);
            });
            gui_err(format!(
                "The ticket expired after the native curtain was created; this round's new resources were destroyed: {ticket_error}"
            ))
        }
        Err(cleanup_err) => {
            sync_tls_curtains(curtain_hwnds);
            let reason = format!(
                "The ticket expired and rolling back the new curtain failed; the leftover handles are kept for the patrol: {cleanup_err} ({ticket_error})"
            );
            with_lifecycle(|c| {
                let _ = c.complete(token, Err(reason.clone()), now);
            });
            gui_err(reason)
        }
    }
}

/// 校验代次后执行一次模式切换；迟到/撤权命令立即转为补偿 Off。
fn apply_mode_step(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    topology_rebuild_pending: &mut bool,
    token: PrivacyTransitionToken,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<PrivacyApplyOutcome, InfraError> {
    if let Some(ticket) = ticket {
        ticket.check().map_err(|err| gui_err(err.to_string()))?;
    }
    let allowed = with_lifecycle(|c| c.can_apply(token));
    if !allowed {
        if ticket.is_some_and(|ticket| ticket.is_conditional_privacy_release()) {
            // 条件释放票据对应生命周期已换代时绝不触发补偿撤幕，直接按过期返回。
            *topology_rebuild_pending = false;
            return Err(gui_err(
                "The conditional release ticket has expired; refusing to touch the new lifecycle",
            ));
        }
        compensate_off_on_gui_thread(
            hinstance,
            curtain_hwnds,
            pending_reclaim,
            token,
            compensation_ticket(ticket).as_ref(),
        );
        *topology_rebuild_pending = false;
        return Err(gui_err(
            "The privacy mode command expired or the target was revoked; a compensating close was performed",
        ));
    }
    reset_hotkey_tracker();

    if token.requested == PrivacyScreenMode::Off {
        let outcome = teardown_and_confirm_on_gui_thread(
            curtain_hwnds,
            pending_reclaim,
            token,
            Instant::now(),
        );
        if outcome.is_ok()
            && let Some(ticket) = ticket
        {
            ticket.record_outcome(false);
        }
        return outcome.map(|()| PrivacyApplyOutcome {
            effective: PrivacyScreenMode::Off,
            recovery_pending: privacy_recovery_pending(),
        });
    }

    let created_new_windows = curtain_hwnds.is_empty();
    let previously_active: Vec<PrivacyResource> = with_lifecycle(|c| {
        [
            PrivacyResource::CurtainWindows,
            PrivacyResource::CursorHidden,
            PrivacyResource::CursorWatchdog,
            PrivacyResource::PhysicalDisplayTakeover,
            PrivacyResource::VirtualDisplaySlot,
            PrivacyResource::CcdWatchdog,
        ]
        .into_iter()
        .filter(|resource| c.has_active_resource(*resource))
        .collect()
    });
    // 票据有效且首次系统副作用前登记全部可能持有的正常资源；外层唯一 complete 失败时会统一转入恢复责任。
    with_lifecycle(|c| {
        c.activate_resource(PrivacyResource::CurtainWindows);
        c.activate_resource(PrivacyResource::CursorHidden);
        c.activate_resource(PrivacyResource::CursorWatchdog);
        c.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
        c.activate_resource(PrivacyResource::VirtualDisplaySlot);
        c.activate_resource(PrivacyResource::CcdWatchdog);
    });

    if created_new_windows {
        let hwnds = spawn_curtain_windows_for_all_monitors(hinstance, pending_reclaim)?;
        *curtain_hwnds = hwnds;
        sync_tls_curtains(curtain_hwnds);
    } else {
        for &hwnd in curtain_hwnds.iter() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
            }
        }
    }

    if let Some(ticket) = ticket
        && let Err(err) = ticket.check()
    {
        if created_new_windows {
            return Err(rollback_new_curtain_windows_after_stale_ticket(
                curtain_hwnds,
                pending_reclaim,
                token,
                &previously_active,
                &err.to_string(),
            ));
        }
        // 二次切换尚未发生实质模式变更时撤销预先登记的资源槽，避免幽灵资源污染账本。
        with_lifecycle(|c| restore_lifecycle_resources(c, &previously_active));
        return Err(gui_err(err.to_string()));
    }
    let prior_mode = active_mode();
    let actual = match apply_true_power_off_or_cursor_fallback(token.requested) {
        Ok(actual) => actual,
        Err(err) => {
            // 新建幕布后若底层熄屏/光标隐藏失败，必须同步销毁新建全屏黑幕再交还错误，避免屏幕被黑幕卡死。
            if created_new_windows {
                let _ = destroy_all_curtain_windows(curtain_hwnds, pending_reclaim);
                clear_curtain_artwork_cache();
                sync_tls_curtains(&[]);
            } else {
                with_lifecycle(|c| restore_lifecycle_resources(c, &previously_active));
            }
            return Err(err);
        }
    };
    // GUI 线程已确定真实生效模式（含真熄屏失败回退黑幕）：必须在返回调用方前立即更新绘制模式标签，
    // 否则首次创建窗口时 ACTIVE_MODE_TAG 仍为 Off，紧跟的 WM_PAINT 会把幕布错误绘制成纯黑。
    ACTIVE_MODE_TAG.store(encode_mode_tag(actual), Ordering::Release);
    for &hwnd in curtain_hwnds.iter() {
        // SAFETY: hwnd 来自本 GUI 线程刚创建并保留的活动幕布窗口集合。
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    let takeover_active = is_privacy_takeover_active();
    with_lifecycle(|c| {
        if takeover_active && actual == PrivacyScreenMode::MonitorPowerOff {
            c.confirm_resource_recovered(PrivacyResource::CursorHidden);
            c.confirm_resource_recovered(PrivacyResource::CursorWatchdog);
        } else {
            c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
            c.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
        }
    });

    if let Some(ticket) = ticket {
        if ticket.is_compensating() {
            ticket.record_outcome(actual != PrivacyScreenMode::Off);
        } else if !ticket.try_commit_effect(actual != PrivacyScreenMode::Off) {
            if prior_mode != PrivacyScreenMode::Off {
                rollback_active_mode_on_gui_thread(
                    curtain_hwnds,
                    pending_reclaim,
                    token,
                    prior_mode,
                    &previously_active,
                )?;
            } else {
                let release = apply_true_power_off_or_cursor_fallback(PrivacyScreenMode::Off);
                if let Err(release_err) = release {
                    let reason = format!(
                        "The ticket expired before the security command was committed and rolling back the screen-off resources failed: {release_err}"
                    );
                    with_lifecycle(|c| {
                        let _ = c.complete(token, Err(reason.clone()), Instant::now());
                    });
                    return Err(gui_err(reason));
                }
                // 首次开启（prior_mode == Off）回滚：ACTIVE_MODE_TAG 在原子提交前已写入非 Off，
                // 销毁窗口并 abort_uncommitted 后必须同步重置回 prior_mode，
                // 否则幕布已撤但主控仍读到开启态。
                ACTIVE_MODE_TAG.store(encode_mode_tag(prior_mode), Ordering::Release);
                return Err(rollback_new_curtain_windows_after_stale_ticket(
                    curtain_hwnds,
                    pending_reclaim,
                    token,
                    &previously_active,
                    "The ticket expired before the security command was committed",
                ));
            }
            return Err(gui_err(
                "The ticket expired before the security command was committed; the original Windows privacy mode was rolled back locally",
            ));
        }
    }
    Ok(PrivacyApplyOutcome {
        effective: actual,
        recovery_pending: with_lifecycle(|c| c.recovery_pending()),
    })
}

/// 补偿关闭：尝试恢复全部资源，失败则保持 RecoveryPending 由巡检定时器持续兜底。
fn compensate_off_on_gui_thread(
    _hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) {
    if let Some(ticket) = ticket {
        if let Err(err) = ticket.check() {
            warn!("补偿关闭票据代次已失效，拒绝执行旧代次副作用：{err}");
            return;
        }
    } else if !with_lifecycle(|c| {
        c.generation() == token.generation && c.target() == PrivacyScreenMode::Off
    }) {
        warn!("内部补偿关闭已过期或被更新防窥代次接管，跳过旧代清理");
        return;
    }
    let now = Instant::now();
    let result = teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, token, now);
    match result {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
        }
        Err(err) => {
            warn!("防窥补偿关闭未完全确认，已保留恢复责任继续重试：{err}");
        }
    }
    with_lifecycle(publish_active_mode);
}

/// 定时巡检恢复入口：重复释放所有未确认恢复的资源，全部成功才进入 Off。
fn recover_privacy_resources_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> Result<(), InfraError> {
    let now = Instant::now();
    let token = with_lifecycle(|c| {
        if c.target() != PrivacyScreenMode::Off {
            c.force_target_off("Restore patrol forced the target to Off", now)
        } else {
            PrivacyTransitionToken {
                generation: c.generation(),
                requested: PrivacyScreenMode::Off,
            }
        }
    });
    let result = teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, token, now);
    let resolved = with_lifecycle(|c| {
        publish_active_mode(c);
        c.phase() == PrivacyLifecyclePhase::Off
    });
    if result.is_ok() || resolved {
        crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
    }
    result
}

/// 统一拆卸并逐项确认资源恢复结果；任一项失败都保留账本、watchdog 与 RecoveryPending。
fn teardown_and_confirm_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    _token: PrivacyTransitionToken,
    now: Instant,
) -> Result<(), InfraError> {
    let mut failures = Vec::new();
    with_lifecycle(|c| c.begin_all_recovery());
    let windows_res = destroy_all_curtain_windows(curtain_hwnds, pending_reclaim);
    if windows_res.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CurtainWindows));
        clear_curtain_artwork_cache();
        sync_tls_curtains(&[]);
    } else if let Err(err) = &windows_res {
        failures.push(err.to_string());
    }

    let report = release_true_power_off_and_cursor_detailed();
    let physical_confirmed = report.physical_display.is_confirmed();
    if report.takeover_released.is_ok() {
        with_lifecycle(|c| {
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
            if physical_confirmed {
                c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            }
        });
    }
    if report.cursor_restored.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorHidden));
    }
    if physical_confirmed && report.ccd_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CcdWatchdog));
    }
    if report.cursor_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorWatchdog));
    }
    if let Err(err) = report.combined() {
        failures.push(err.to_string());
    }

    let result = if failures.is_empty() {
        Ok(())
    } else {
        Err(gui_err(failures.join("; ")))
    };
    let phase = with_lifecycle(|c| {
        let outcome = match &result {
            Ok(()) => Ok(()),
            Err(err) => Err(err.to_string()),
        };
        c.note_recovery_attempt(outcome, now)
    });
    with_lifecycle(publish_active_mode);
    if phase == PrivacyLifecyclePhase::Off {
        Ok(())
    } else {
        result
    }
}

/// 销毁当前幕布与待回收句柄；失败句柄保留在各自集合供后续巡检重试。
fn destroy_all_curtain_windows(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> Result<(), InfraError> {
    let mut failures = Vec::new();
    if let Err(err) = destroy_curtain_windows(curtain_hwnds) {
        failures.push(err.to_string());
    }
    let mut pending = std::mem::take(pending_reclaim);
    if let Err(err) = destroy_curtain_windows(&mut pending) {
        failures.push(err.to_string());
    }
    if !pending.is_empty() {
        pending_reclaim.extend(pending);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(gui_err(failures.join("; ")))
    }
}

/// 仅重试回收已脱离当前集合的旧幕布失败句柄；仅当活动/待回收集合同时为空才确认恢复。
fn reclaim_pending_windows(curtain_hwnds: &[HWND], pending_reclaim: &mut Vec<HWND>) {
    let mut pending = std::mem::take(pending_reclaim);
    match destroy_curtain_windows(&mut pending) {
        Ok(()) => {
            if pending.is_empty() && curtain_hwnds.is_empty() {
                with_lifecycle(|c| {
                    c.confirm_resource_recovered(PrivacyResource::CurtainWindows);
                    publish_active_mode(c);
                });
            }
        }
        Err(err) => {
            warn!("旧防窥幕布句柄回收失败，已保留等待下一次重试：{err}");
            pending_reclaim.extend(pending);
        }
    }
}

/// 多屏拓扑热重排原子事务：先创建完整新幕布，成功后再销毁旧幕布并保留失败待回收句柄。
fn try_rebuild_curtain_windows(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> bool {
    let mut new_hwnds = match spawn_curtain_windows_for_all_monitors(hinstance, pending_reclaim) {
        Ok(hwnds) => hwnds,
        Err(err) => {
            warn!("多屏拓扑变化后创建新防窥幕布失败，已保留旧幕布并等待重试：{err}");
            return false;
        }
    };
    let old = std::mem::take(curtain_hwnds);
    let mut failed = Vec::new();
    for hwnd in old {
        if hwnd.is_invalid() {
            continue;
        }
        if unsafe { DestroyWindow(hwnd) }.is_err() {
            failed.push(hwnd);
        }
    }
    if !failed.is_empty() {
        warn!(
            "旧防窥幕布窗口销毁失败 {} 个，已保留至独立待回收集合继续重试",
            failed.len()
        );
        pending_reclaim.extend(failed);
    }
    *curtain_hwnds = std::mem::take(&mut new_hwnds);
    sync_tls_curtains(curtain_hwnds);
    true
}
