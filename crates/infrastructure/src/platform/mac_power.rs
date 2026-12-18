//! macOS 宿主机电源与系统控制适配入口：防休眠（`sleep`）、默认输出静音（`mute`）、锁屏/注销/重启/关机（`native`）、
//! 两阶段零泄密防窥与真熄屏（`mac_privacy_curtain`）、虚拟显示器能力上报与 `.app` 应用枚举。
//!
//! 设计取舍：
//! - 严禁假开关：`capabilities()` 在运行时动态反射检测 `CGVirtualDisplay` 与两阶段防窥排除协调器绑定状态，诚实上报能力；
//! - 防窥开启强制执行 `prepare_hidden(alpha=0) -> exclusion_sync(&window_ids) -> reveal_curtain(alpha=1)` 两阶段闭环，
//!   若未注入采集窗口排除协调器则拒绝裸开，从根源杜绝黑幕窗被 `ScreenCaptureKit` 采入推流造成远端黑屏自锁。
//!
//! @author kongweiguang

pub mod app_names;
pub mod app_running;
pub mod apps;
mod mute;
#[cfg(target_os = "macos")]
mod native;
mod sleep;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_application::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};
use nndesk_domain::PrivacyScreenMode;

pub use apps::list_mac_installed_apps_v2;
pub use sleep::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacSleepInhibitor,
    sanitize_mac_assertion_reason,
};

use crate::{
    error::InfraError,
    platform::{
        mac_privacy_curtain::{
            MacWindowExclusionSyncFn, bind_mac_power_mode_slot, commit_mac_privacy_layout,
            current_mac_privacy_layout_epoch, current_mac_privacy_mode, hide_mac_privacy_curtain,
            prepare_mac_privacy_curtain_hidden, register_mac_privacy_layout_change_callback,
            reveal_mac_privacy_curtain_effective, reveal_mac_privacy_curtain_effective_with_ticket,
            rollback_mac_privacy_layout, set_global_mac_privacy_mode_tag,
        },
        mac_service::MacPermissionChecker,
        privacy_lifecycle::{
            PrivacyCompletionDecision, PrivacyLifecycleController, PrivacyLifecyclePhase,
            PrivacyResource,
        },
        viewport_ledger::HostViewportFitController,
        win_apps::validate_launch_path,
    },
};

/// 判定一次 macOS 隐私命令是否已被撤销：仅看生命周期代次/目标与取消凭证，
/// 绝不使用尚未提交的实际模式槽，避免首次从 Off 开启在显影前被误判为撤销。
pub fn mac_privacy_command_revoked(
    lifecycle: &PrivacyLifecycleController,
    token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
) -> bool {
    !(lifecycle.can_apply(token) && lifecycle.target() != PrivacyScreenMode::Off)
}

fn record_mac_privacy_effect_outcome(
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
    active: bool,
) {
    match ticket {
        Some(ticket) => ticket.record_outcome(active),
        None => nndesk_application::record_platform_security_effect_outcome(active),
    }
}

fn mac_privacy_ticket_error(err: nndesk_application::AppError) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: err.to_string(),
    }
}

/// 构造 macOS 宿主机静态基线平台能力声明（运行时动态能力如 `CGVirtualDisplay` 与两阶段防窥由 `MacPowerControl::capabilities` 探测覆盖）。
pub fn mac_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// macOS 宿主机电源、两阶段零泄密防窥真熄屏与外放静音控制适配器。
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    mute: mute::MacHostMute,
    viewport_fit: Arc<HostViewportFitController>,
    privacy_exclusion_sync: Option<MacWindowExclusionSyncFn>,
    privacy_hide_cursor: bool,
    active_privacy_mode: Arc<Mutex<PrivacyScreenMode>>,
    privacy_lifecycle: Arc<Mutex<PrivacyLifecycleController>>,
    privacy_failure: Arc<Mutex<Option<String>>>,
    actual_gamma_dark: Arc<AtomicBool>,
    actual_cursor_hidden: Arc<AtomicBool>,
    layout_lock: Arc<Mutex<()>>,
}

impl MacPowerControl {
    /// 构造默认 macOS 电源与系统控制适配器（自动绑定 `⌃⌥P` 紧急退出状态归零钩子）。
    pub fn new() -> Self {
        let active_privacy_mode = Arc::new(Mutex::new(PrivacyScreenMode::Off));
        let privacy_lifecycle = Arc::new(Mutex::new(PrivacyLifecycleController::new()));
        let actual_gamma_dark = Arc::new(AtomicBool::new(false));
        let actual_cursor_hidden = Arc::new(AtomicBool::new(false));
        bind_mac_power_mode_slot(
            &active_privacy_mode,
            &privacy_lifecycle,
            &actual_gamma_dark,
            &actual_cursor_hidden,
        );
        Self {
            permission_checker: MacPermissionChecker::new(),
            mute: mute::MacHostMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            privacy_exclusion_sync: None,
            privacy_hide_cursor: true,
            active_privacy_mode,
            privacy_lifecycle,
            privacy_failure: Arc::new(Mutex::new(None)),
            actual_gamma_dark,
            actual_cursor_hidden,
            layout_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 绑定显式构造的活动窗口自适应控制器。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 绑定两阶段防窥窗口排除同步器（含屏幕热插拔异步重排除及 `sync` 返回后防竞态二次校验闭环）。
    pub fn with_privacy_exclusion_synchronizer(
        mut self,
        sync_fn: MacWindowExclusionSyncFn,
        hide_local_cursor: bool,
    ) -> Self {
        bind_mac_power_mode_slot(
            &self.active_privacy_mode,
            &self.privacy_lifecycle,
            &self.actual_gamma_dark,
            &self.actual_cursor_hidden,
        );
        let mode_slot = Arc::clone(&self.active_privacy_mode);
        let lifecycle = Arc::clone(&self.privacy_lifecycle);
        let failure = Arc::clone(&self.privacy_failure);
        let gamma_dark = Arc::clone(&self.actual_gamma_dark);
        let cursor_hidden = Arc::clone(&self.actual_cursor_hidden);
        let layout_lock = Arc::clone(&self.layout_lock);
        let sync_clone = Arc::clone(&sync_fn);
        register_mac_privacy_layout_change_callback(Some(Arc::new(
            move |layout_epoch, combined_ids| {
                let Ok(_serial) = layout_lock.lock() else {
                    return;
                };
                if layout_epoch == 0 || layout_epoch != current_mac_privacy_layout_epoch() {
                    return;
                }
                let before = mode_slot
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(PrivacyScreenMode::Off);
                if before == PrivacyScreenMode::Off
                    || !lifecycle
                        .lock()
                        .map(|g| g.layout_commit_allowed())
                        .unwrap_or(false)
                {
                    rollback_mac_privacy_layout(layout_epoch);
                    if hide_mac_privacy_curtain().is_ok() {
                        gamma_dark.store(false, Ordering::Release);
                        cursor_hidden.store(false, Ordering::Release);
                    }
                    return;
                }
                if let Err(err) = sync_clone(&combined_ids) {
                    // 异步排除等待期间若拓扑代次已推进，旧回调不得回滚或污染新代次生命周期。
                    if layout_epoch != current_mac_privacy_layout_epoch() {
                        return;
                    }
                    rollback_mac_privacy_layout(layout_epoch);
                    let reason = format!("macOS 屏幕拓扑变化后刷新采集排除失败：{err}");
                    if let Ok(mut f) = failure.lock() {
                        *f = Some(reason.clone());
                    }
                    if let Ok(mut lc) = lifecycle.lock() {
                        lc.note_layout_failure(reason, std::time::Instant::now());
                    }
                    return;
                }
                let after = mode_slot
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(PrivacyScreenMode::Off);
                if after == PrivacyScreenMode::Off
                    || current_mac_privacy_mode() == PrivacyScreenMode::Off
                {
                    rollback_mac_privacy_layout(layout_epoch);
                    if hide_mac_privacy_curtain().is_ok() {
                        gamma_dark.store(false, Ordering::Release);
                        cursor_hidden.store(false, Ordering::Release);
                    }
                    return;
                }
                if let Err(err) = commit_mac_privacy_layout(layout_epoch) {
                    // 提交失败也可能是更高拓扑代次已接管；过期代次静默退出，仅当前代真实失败保留旧窗口组并记录重试。
                    if layout_epoch != current_mac_privacy_layout_epoch() {
                        return;
                    }
                    rollback_mac_privacy_layout(layout_epoch);
                    let reason = format!("macOS 防窥幕布遮挡维持失败：{err}");
                    if let Ok(mut f) = failure.lock() {
                        *f = Some(reason.clone());
                    }
                    if let Ok(mut lc) = lifecycle.lock() {
                        lc.note_layout_failure(reason, std::time::Instant::now());
                    }
                    return;
                }
                let actual = if after == PrivacyScreenMode::MonitorPowerOff
                    && !gamma_dark.load(Ordering::Acquire)
                {
                    PrivacyScreenMode::BlackoutCurtain
                } else {
                    after
                };
                if actual != after
                    && let Ok(mut g) = mode_slot.lock()
                {
                    *g = actual;
                }
                if let Ok(mut f) = failure.lock() {
                    *f = None;
                }
                if let Ok(mut lc) = lifecycle.lock() {
                    lc.note_layout_committed(actual, std::time::Instant::now());
                }
                set_global_mac_privacy_mode_tag(actual);
            },
        )));
        self.privacy_exclusion_sync = Some(sync_fn);
        self.privacy_hide_cursor = hide_local_cursor;
        self
    }

    /// 返回内部活动窗口自适应控制器引用。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// 查询当前激活的 macOS 防窥模式（若已被物理 `⌃⌥P` 紧急解除则同步返回 `Off`）。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        self.active_privacy_mode
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off)
    }

    /// 供跨平台单测注入内存态激活防窥模式标签与生命周期目标（验证 `⌃⌥P` 紧急重置与热插拔二次校验防竞态）。
    pub fn set_simulated_privacy_mode_for_test(&self, mode: PrivacyScreenMode) {
        if let Ok(mut g) = self.active_privacy_mode.lock() {
            *g = mode;
        }
        self.actual_gamma_dark.store(
            mode == PrivacyScreenMode::MonitorPowerOff,
            Ordering::Release,
        );
        self.actual_cursor_hidden
            .store(mode != PrivacyScreenMode::Off, Ordering::Release);
        if let Ok(mut lc) = self.lifecycle().lock() {
            let now = std::time::Instant::now();
            let token = lc.begin(mode, now);
            if mode == PrivacyScreenMode::Off {
                let _ = lc.complete(token, Ok(mode), now);
            } else {
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                if mode == PrivacyScreenMode::MonitorPowerOff {
                    lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                    lc.activate_resource(PrivacyResource::CcdWatchdog);
                }
                let _ = lc.complete(token, Ok(mode), now);
            }
        }
        set_global_mac_privacy_mode_tag(mode);
    }

    /// 执行两阶段零泄密防窥或真熄屏切换：`prepare_hidden(alpha=0) -> sync_exclude(&window_ids) -> reveal_curtain(alpha=1)`。
    pub fn apply_two_phase_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, None)
    }

    /// 带显式安全命令票据的两阶段防窥切换，票据在准备、同步完成与真正显影/撤幕前均复核。
    pub fn apply_two_phase_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, Some(ticket))
    }

    fn apply_two_phase_privacy_mode_inner(
        &self,
        mode: PrivacyScreenMode,
        ticket: Option<&nndesk_application::SecurityCommandTicket>,
    ) -> Result<(), InfraError> {
        match ticket {
            Some(ticket) => ticket.check().map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: err.to_string(),
            })?,
            None => {
                nndesk_application::ensure_platform_security_effect_allowed().map_err(|err| {
                    InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: err.to_string(),
                    }
                })?
            }
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局事务锁已中毒".to_owned(),
            });
        };
        // 拿布局串行锁后先校验票据再决定是否 begin：过期票据不得创建/污染全局生命周期事务。
        if let Some(ticket) = ticket
            && let Err(err) = ticket.check()
        {
            return Err(mac_privacy_ticket_error(err));
        }
        let now = std::time::Instant::now();
        let token = self
            .lifecycle()
            .lock()
            .map(|mut c| c.begin(mode, now))
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥生命周期锁已中毒".to_owned(),
            })?;
        if mode == PrivacyScreenMode::Off {
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = PrivacyScreenMode::Off;
            }
            let _ = self.lifecycle().lock().map(|mut c| c.begin_all_recovery());
            let hide_res = hide_mac_privacy_curtain();
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            match hide_res {
                Ok(()) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    self.actual_cursor_hidden.store(false, Ordering::Release);
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.complete(token, Ok(PrivacyScreenMode::Off), now);
                    lc.note_recovery_attempt(Ok(()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = None;
                    }
                    record_mac_privacy_effect_outcome(ticket, false);
                    Ok(())
                }
                Err(err) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    let _ = lc.complete(token, Err(err.to_string()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = Some(err.to_string());
                    }
                    Err(err)
                }
            }
        } else {
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            let Some(ref sync_fn) = self.privacy_exclusion_sync else {
                let err = InfraError::Unsupported {
                    feature: "privacy_screen",
                    reason: "macOS 防窥需绑定 ScreenCapturer 窗口排除协调器以防黑幕采入推流"
                        .to_owned(),
                };
                self.mark_apply_failed(token, &err.to_string(), now);
                return Err(err);
            };
            {
                let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            }
            let prior_slot_mode = self.privacy_screen_mode();
            let prior_mode = if prior_slot_mode != PrivacyScreenMode::Off {
                prior_slot_mode
            } else {
                self.lifecycle()
                    .lock()
                    .map(|c| c.effective_mode())
                    .unwrap_or(PrivacyScreenMode::Off)
            };
            let had_prior_active = prior_mode != PrivacyScreenMode::Off;
            let (window_ids, layout_epoch) = match prepare_mac_privacy_curtain_hidden(mode) {
                Ok(prepared) => prepared,
                Err(err) => {
                    if let Some(ticket) = ticket
                        && let Err(ticket_err) = ticket.check()
                    {
                        if let Ok(mut lifecycle) = self.lifecycle().lock() {
                            lifecycle.abort_uncommitted(token);
                        }
                        return Err(mac_privacy_ticket_error(ticket_err));
                    }
                    self.mark_apply_failed(token, &err.to_string(), now);
                    return Err(err);
                }
            };
            if let Err(err) = sync_fn(&window_ids) {
                if let Some(ticket) = ticket
                    && let Err(ticket_err) = ticket.check()
                {
                    // 已创建隐藏幕布/热键：票据失效必须先回滚销毁本轮原生资源，失败保留 RecoveryPending。
                    self.rollback_stale_enable_after_prepare(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                    );
                    return Err(mac_privacy_ticket_error(ticket_err));
                }
                // 采集排除等待期间若已被新拓扑代次接管：回滚旧事务并收尾生命周期，绝不残留 Enabling。
                if layout_epoch != current_mac_privacy_layout_epoch() {
                    self.cleanup_failed_enable(Some(layout_epoch));
                    let reason = "macOS 防窥首次开启期间布局代次已推进，已回滚旧代事务";
                    self.mark_apply_failed(token, reason, now);
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("{reason}：{err}"),
                    });
                }
                self.cleanup_failed_enable(Some(layout_epoch));
                self.mark_apply_failed(token, &err.to_string(), now);
                return Err(err);
            }
            // 排除同步是异步等待窗口：返回后必须复核凭证与目标代次，过期票据先回滚本轮已创建资源。
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                self.cleanup_failed_enable(Some(layout_epoch));
                let reason = "macOS 防窥首次开启期间布局代次已更新，已回滚旧代开启事务";
                self.mark_apply_failed(token, reason, now);
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            let actual = match reveal_mac_privacy_curtain_effective_with_ticket(
                layout_epoch,
                mode,
                self.privacy_hide_cursor,
                ticket,
            ) {
                Ok(actual) => actual,
                Err(err) => {
                    let reveal_cancelled = matches!(
                        &err,
                        InfraError::SystemControl { action, .. }
                            if *action == "mac_privacy_reveal_cancelled"
                    );
                    let ticket_stale = ticket.is_some_and(|ticket| ticket.check().is_err());
                    if reveal_cancelled || ticket_stale {
                        // AppKit 主线程显影前已识别票据过期：先回滚隐藏幕布/热键，再返回票据错误。
                        self.rollback_stale_enable_after_prepare(
                            layout_epoch,
                            token,
                            now,
                            had_prior_active,
                            prior_mode,
                        );
                        return Err(err);
                    }
                    if layout_epoch != current_mac_privacy_layout_epoch() {
                        self.cleanup_failed_enable(Some(layout_epoch));
                        let reason = "macOS 防窥首次开启期间布局代次已推进，已回滚显影失败事务";
                        self.mark_apply_failed(token, reason, now);
                        return Err(InfraError::SystemControl {
                            action: "privacy_screen",
                            reason: format!("{reason}：{err}"),
                        });
                    }
                    self.cleanup_failed_enable(Some(layout_epoch));
                    self.mark_apply_failed(token, &err.to_string(), now);
                    return Err(err);
                }
            };
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                // 显影后票据失效：先恢复原活跃模式或回滚新建资源；本票据未提交全局状态，不触发外层 Off 补偿。
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                self.cleanup_failed_enable(Some(layout_epoch));
                let reason = "macOS 防窥显影期间布局代次已更新，已回滚旧代显影事务";
                self.mark_apply_failed(token, reason, now);
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            // 显影期间若发生紧急退出/目标撤销，立即回滚布局并撤幕补偿，绝不提交迟到模式。
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            if let Some(ticket) = ticket
                && !ticket.is_compensating()
                && !ticket.try_commit_effect(actual != PrivacyScreenMode::Off)
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(
                    nndesk_application::AppError::InvalidState(
                        "安全命令提交前票据已失效，已本地回滚原 macOS 防窥模式".to_owned(),
                    ),
                ));
            }
            let gamma_dark = actual == PrivacyScreenMode::MonitorPowerOff;
            self.actual_gamma_dark.store(gamma_dark, Ordering::Release);
            self.actual_cursor_hidden.store(
                self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                Ordering::Release,
            );
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = actual;
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            lc.activate_resource(PrivacyResource::CurtainWindows);
            if self.privacy_hide_cursor {
                lc.activate_resource(PrivacyResource::CursorHidden);
            }
            if actual == PrivacyScreenMode::MonitorPowerOff {
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            } else {
                lc.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
                lc.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
            }
            match lc.complete(token, Ok(actual), now) {
                PrivacyCompletionDecision::Applied {
                    phase: PrivacyLifecyclePhase::Active,
                    effective,
                } if effective != PrivacyScreenMode::Off => {
                    drop(lc);
                    if ticket.is_none() {
                        record_mac_privacy_effect_outcome(None, true);
                    }
                    Ok(())
                }
                _ => Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "macOS 防窥显影后状态未确认".to_owned(),
                }),
            }
        }
    }

    fn lifecycle(&self) -> &Arc<Mutex<PrivacyLifecycleController>> {
        &self.privacy_lifecycle
    }

    /// 票据在 prepare/sync/reveal 后失效时先销毁本轮新建窗口与热键；回滚失败则由 complete 保留 RecoveryPending。
    fn rollback_stale_enable_after_prepare(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
        had_prior_active: bool,
        prior_mode: PrivacyScreenMode,
    ) {
        rollback_mac_privacy_layout(layout_epoch);
        if had_prior_active {
            match reveal_mac_privacy_curtain_effective(
                current_mac_privacy_layout_epoch(),
                prior_mode,
                self.privacy_hide_cursor,
            ) {
                Ok(actual) => {
                    self.actual_gamma_dark.store(
                        actual == PrivacyScreenMode::MonitorPowerOff,
                        Ordering::Release,
                    );
                    self.actual_cursor_hidden.store(
                        self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                        Ordering::Release,
                    );
                    if let Ok(mut mode) = self.active_privacy_mode.lock() {
                        *mode = actual;
                    }
                    if let Ok(mut failure) = self.privacy_failure.lock() {
                        *failure = None;
                    }
                    if let Ok(mut lifecycle) = self.lifecycle().lock() {
                        lifecycle.abort_uncommitted(token);
                    }
                }
                Err(err) => {
                    let reason =
                        format!("票据失效回滚原 macOS 防窥模式失败，保留恢复责任待巡检：{err}");
                    self.mark_apply_failed(token, &reason, now);
                }
            }
            return;
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut failure) = self.privacy_failure.lock() {
                    *failure = None;
                }
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    lc.abort_uncommitted(token);
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                let reason =
                    format!("票据失效且回滚新建 macOS 防窥资源失败，保留恢复责任待巡检：{err}");
                self.mark_apply_failed(token, &reason, now);
            }
        }
    }

    /// 开启失败后回滚新布局并隐藏残留幕布；清理失败保留恢复账本交给巡检重试。
    fn cleanup_failed_enable(&self, layout_epoch: Option<u64>) {
        if let Some(epoch) = layout_epoch {
            rollback_mac_privacy_layout(epoch);
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                self.handle_cleanup_failure(None);
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.handle_cleanup_failure(Some(err.to_string()));
            }
        }
    }

    fn mark_apply_failed(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        reason: &str,
        now: std::time::Instant,
    ) {
        let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
        let _ = lc.complete(token, Err(reason.to_owned()), now);
        if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some(reason.to_owned());
        }
    }

    /// 判断一次两阶段开启代次是否仍为当前有效命令（目标仍非 Off 且模式未被紧急重置）。
    fn privacy_command_revoked(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
    ) -> bool {
        let lifecycle_ok = self
            .lifecycle()
            .lock()
            .map(|c| !mac_privacy_command_revoked(&c, token))
            .unwrap_or(false);
        !lifecycle_ok
    }

    /// 对已撤销但已进入准备/显影的开启事务执行布局回滚、撤幕与 Gamma/光标补偿恢复。
    fn compensate_revoked_privacy_enable(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
    ) -> InfraError {
        rollback_mac_privacy_layout(layout_epoch);
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                }
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "防窥命令已撤销，已回滚布局并补偿关闭迟到显影".to_owned(),
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                let reason = format!("防窥命令已撤销且补偿撤幕失败：{err}");
                self.mark_apply_failed(token, &reason, now);
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason,
                }
            }
        }
    }

    fn handle_cleanup_failure(&self, error: Option<String>) {
        if let Some(error) = error {
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = Some(error.clone());
            }
            if let Ok(mut lc) = self.lifecycle().lock() {
                lc.note_layout_failure(error, std::time::Instant::now());
            }
        } else if let Ok(mut lc) = self.lifecycle().lock() {
            for resource in [
                PrivacyResource::CurtainWindows,
                PrivacyResource::CursorHidden,
                PrivacyResource::PhysicalDisplayTakeover,
                PrivacyResource::CcdWatchdog,
            ] {
                lc.confirm_resource_recovered(resource);
            }
        }
    }

    /// 最近的隐私屏失效原因（供宿主 ACK 与诊断如实上报）。
    pub fn last_privacy_failure(&self) -> Option<String> {
        self.privacy_failure.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for MacPowerControl {
    /// 实例释放时若仍处于防窥激活态则自动撤除遮罩幕布并还原 Gamma/光标。
    fn drop(&mut self) {
        if (self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit())
                .unwrap_or(true))
            && let Err(err) = hide_mac_privacy_curtain()
        {
            tracing::warn!("macOS 防窥控制器释放时撤除幕布失败，保留恢复责任：{err}");
        } else {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
        }
    }
}

impl HostPowerControlPort for MacPowerControl {
    /// 如实返回当前实际生效的隐私模式（零显示器降级为黑幕后不再伪报已关物理屏）。
    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        self.privacy_screen_mode()
    }

    /// 如实返回拓扑换代/恢复是否处于待确认失效状态。
    fn privacy_recovery_pending(&self) -> bool {
        self.lifecycle()
            .lock()
            .map(|c| c.recovery_pending())
            .unwrap_or(true)
    }

    /// 按真实资源账本兜底关闭仍残留的 macOS 防窥幕、Gamma 与光标（忽略会话布尔标记）。
    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        let needs_cleanup = self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit() || c.recovery_pending())
                .unwrap_or(true);
        if !needs_cleanup {
            return Ok(());
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(AppError::from(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局事务锁已中毒".to_owned(),
            }));
        };
        let now = std::time::Instant::now();
        if let Ok(mut guard) = self.active_privacy_mode.lock() {
            *guard = PrivacyScreenMode::Off;
        }
        let _ = self.lifecycle().lock().map(|mut c| {
            c.begin_all_recovery();
            let _ = c.force_target_off("宿主退出兜底恢复 macOS 防窥资源", now);
        });
        let hide_res = hide_mac_privacy_curtain();
        if hide_res.is_ok() {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
            if let Ok(mut lc) = self.lifecycle().lock() {
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::CcdWatchdog,
                ] {
                    lc.confirm_resource_recovered(resource);
                }
                let _ = lc.note_recovery_attempt(Ok(()), now);
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
        } else if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some("macOS 退出兜底恢复防窥幕布失败".to_owned());
        }
        hide_res.map_err(AppError::from)
    }

    /// 诚实上报 macOS 宿主机支持能力与实时缺失的 TCC 权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        #[cfg(target_os = "macos")]
        {
            let mut caps = mac_host_capabilities(permissions.missing_permissions);
            caps.supports_system_audio = mute::supports_process_tap_runtime();
            caps.supports_virtual_display =
                crate::platform::mac_virtual_display::is_mac_virtual_display_supported();
            caps.supports_privacy_screen = self.privacy_exclusion_sync.is_some()
                && crate::platform::mac_privacy_curtain::is_mac_privacy_curtain_supported();
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            mac_host_capabilities(permissions.missing_permissions)
        }
    }

    /// 执行锁屏、注销、重启或关机；对 macOS 不存在的 `SendCtrlAltDel` 明确返回不支持错误。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "macOS 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match action {
                RemotePowerAction::LockScreen => native::lock_screen(),
                RemotePowerAction::SignOut => native::sign_out(),
                RemotePowerAction::Restart => native::restart(),
                RemotePowerAction::Shutdown => native::shutdown(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_power_action",
                reason: format!("当前非 macOS 平台，无法执行 macOS 电源动作 {action:?}"),
            }))
        }
    }

    /// 开关 macOS 被控端隐私防窥保护幕（默认映射到 `BlackoutCurtain` / `Off`）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// 精细切换 macOS 被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff` 全黑 Gamma 真熄屏）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// macOS 无 Win32 `BlockInput` 等价安全物理输入锁定接口，诚实拒绝而非假成功。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "macOS 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便自动恢复。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute.set_muted(muted)
    }

    /// 断开会话时恢复连接前的 macOS 默认音频输出静音态。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.mute.restore()
    }

    /// 枚举 `/Applications` 与 `~/Applications` 下已安装的 `.app` 应用列表。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(apps::list_mac_installed_apps())
    }

    /// 通过 macOS `open` 非阻塞启动目标 `.app` 或可执行程序。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(trimmed);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            cmd.spawn().map(|_| ()).map_err(|err| {
                AppError::from(InfraError::SystemControl {
                    action: "launch_remote_app",
                    reason: format!("macOS 启动应用 {name}（{trimmed}）失败：{err}"),
                })
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 macOS 平台，无法调用 macOS open 启动应用".to_owned(),
            }))
        }
    }

    /// 枚举 macOS 增强应用目录 V2。
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = apps::list_mac_installed_apps_v2().map_err(AppError::from)?;
        Ok(entries
            .into_iter()
            .map(|entry| AppCatalogEntryV2 {
                name: entry.name,
                english_name: entry.english_name,
                executable_path: entry.executable_path,
                icon_key: entry.icon_key,
                is_running: entry.is_running,
                window_titles: entry.window_titles,
            })
            .collect())
    }

    /// 执行 macOS 活动窗口就地自适应或全量还原。
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
