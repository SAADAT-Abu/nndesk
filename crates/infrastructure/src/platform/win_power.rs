//! Windows 电源与安全系统控制适配：锁屏、注销、重启、关机、SendSAS、键鼠锁定、防窥幕及紧急锁屏退出。
//!
//! 安全红线：
//! - 底层权限拒绝如实透传为强类型错误，绝不返回假成功；
//! - `InputLockGuard` 与 `SessionSystemControlGuard` 在 `Drop` 时强制解除输入锁定、关闭防窥黑幕并还原静音原态；
//! - 被控端物理紧急退出（`emergency_exit_privacy_and_lock`）严格保证**先执行 `lock_screen` (`LockWorkStation`) 再关闭防窥幕**，防撤幕瞬间偷窥。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

/// 隐私屏模式切换平台串行锁：保证“条件归属校验 + 真正 OS 关闭/开启”对其他 owner 接管原子。
static PRIVACY_MODE_SERIAL: Mutex<()> = Mutex::new(());

use nndesk_application::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    RemotePowerAction,
    ports::system::{
        DisplayModeDescriptor, HostPlatformCapabilities, HostPowerControlPort,
        InstalledAppDescriptor,
    },
};
use nndesk_domain::PrivacyScreenMode;

#[cfg(windows)]
use crate::platform::win_privacy_curtain::register_privacy_emergency_exit_callback;
pub use crate::platform::{
    win_autostart_sleep::{
        WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_RUN_SUBKEY, WindowsAutoStart,
        WindowsPermissionChecker, WindowsSleepInhibitor, build_windows_autostart_command,
        evaluate_windows_permissions,
    },
    win_power_backend::{
        SOFTWARE_SAS_ALLOW_ALL, SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS, SOFTWARE_SAS_ALLOW_SERVICES,
        SOFTWARE_SAS_GENERATION_VALUE, SystemControlBackend, WINDOWS_POLICIES_SYSTEM_SUBKEY,
        WindowsSystemControlBackend, plan_software_sas_generation_update,
        windows_host_capabilities,
    },
};
use crate::{
    error::InfraError,
    platform::{
        viewport_ledger::HostViewportFitController,
        win_apps::{
            launch_windows_remote_app, list_windows_installed_apps, list_windows_installed_apps_v2,
        },
        win_display_mode::{
            list_windows_display_modes, restore_windows_display_settings, set_windows_display_mode,
            set_windows_display_scale,
        },
    },
};

#[derive(Default)]
struct SystemControlState {
    input_locked: bool,
    privacy_mode: PrivacyScreenMode,
    original_host_muted: Option<bool>,
    host_audio_muted_active: bool,
}

/// 生产级系统电源与安全控制适配器：封装可注入后端、防窥紧急锁屏退出与 RAII 回滚守卫。
#[derive(Clone)]
pub struct SystemControlAdapter {
    backend: Arc<dyn SystemControlBackend>,
    state: Arc<Mutex<SystemControlState>>,
    viewport_fit: Arc<HostViewportFitController>,
    /// 生产 Windows 适配器始终以全局物理输入锁账本为权威，绝不回退陈旧 `state.input_locked`。
    #[cfg(windows)]
    use_physical_input_ledger: bool,
}

impl Default for SystemControlAdapter {
    fn default() -> Self {
        Self::system()
    }
}

impl SystemControlAdapter {
    /// 构造绑定真实 Win32 系统的生产控制适配器，并连接物理 `Ctrl+Alt+P` 紧急退出状态回调。
    pub fn system() -> Self {
        let adapter = Self {
            backend: Arc::new(WindowsSystemControlBackend),
            state: Arc::new(Mutex::new(SystemControlState::default())),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            #[cfg(windows)]
            use_physical_input_ledger: true,
        };
        #[cfg(windows)]
        {
            let shared_state = Arc::clone(&adapter.state);
            register_privacy_emergency_exit_callback(Some(Arc::new(move || {
                if let Ok(mut guard) = shared_state.lock() {
                    guard.input_locked = false;
                    guard.privacy_mode = PrivacyScreenMode::Off;
                }
            })));
        }
        adapter
    }

    /// 注入自定义系统控制后端（供零副作用集成测试使用）。
    pub fn with_backend(backend: Arc<dyn SystemControlBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(SystemControlState::default())),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            #[cfg(windows)]
            use_physical_input_ledger: false,
        }
    }

    /// 绑定指定持有者身份与共享账本路径的活动窗口自适应控制器（供 `nndesk-host` 服务态传入 `HostService`）。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 返回内部活动窗口自适应控制器引用，供上层连接断网宽限、重连恢复与 `HostServiceTakeover` 交接。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// 锁定当前用户桌面。
    pub fn lock_screen(&self) -> Result<(), InfraError> {
        self.backend.lock_screen()
    }

    /// 注销当前用户会话。
    pub fn sign_out(&self) -> Result<(), InfraError> {
        self.backend.sign_out()
    }

    /// 触发系统安全注意序列（Ctrl+Alt+Del）。
    pub fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        self.backend.send_ctrl_alt_del()
    }

    /// 重启宿主机。
    pub fn restart(&self) -> Result<(), InfraError> {
        self.backend.restart()
    }

    /// 关闭宿主机。
    pub fn shutdown(&self) -> Result<(), InfraError> {
        self.backend.shutdown()
    }

    /// 按 `RemotePowerAction` 派发对应的系统电源或安全组合键动作。
    pub fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), InfraError> {
        match action {
            RemotePowerAction::LockScreen => self.lock_screen(),
            RemotePowerAction::SignOut => self.sign_out(),
            RemotePowerAction::Restart => self.restart(),
            RemotePowerAction::Shutdown => self.shutdown(),
            RemotePowerAction::SendCtrlAltDel => self.send_ctrl_alt_del(),
        }
    }

    /// 按统一代次闸门校验当前安全命令是否仍活跃，阻止过期任务产生/补偿平台副作用。
    fn ensure_security_effect_generation(&self) -> Result<(), InfraError> {
        nndesk_application::ensure_platform_security_effect_allowed().map_err(|err| {
            InfraError::SystemControl {
                action: "security_command",
                reason: err.to_string(),
            }
        })
    }

    /// 锁定或解除锁定本机物理键鼠输入；仅确认解除成功后才清除状态账本。
    pub fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        self.backend.set_remote_input_locked(locked)?;
        self.lock_state()?.input_locked = locked;
        nndesk_application::record_platform_security_effect_outcome(locked);
        Ok(())
    }

    /// 按所属会话标识切换物理键鼠锁定，确保多会话账本独立且解除失败保留责任。
    pub fn set_remote_input_locked_for_owner(
        &self,
        locked: bool,
        owner: &str,
    ) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        self.backend
            .set_remote_input_locked_for_owner(locked, owner)?;
        let mut state = self.lock_state()?;
        state.input_locked = if locked {
            true
        } else {
            #[cfg(windows)]
            {
                crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                    .has_active_lock()
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        drop(state);
        let still_held = self.is_remote_input_locked();
        if locked || !still_held {
            nndesk_application::record_platform_security_effect_outcome(still_held);
        }
        Ok(())
    }

    /// 带显式代次票据的归属物理输入锁切换：在平台副作用前校验票据并把真实提交结果登记回票据。
    pub fn set_remote_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        self.backend
            .set_remote_input_locked_for_owner_with_ticket(locked, owner, ticket)?;
        let mut state = self.lock_state()?;
        state.input_locked = if locked {
            true
        } else {
            #[cfg(windows)]
            {
                crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                    .has_active_lock()
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        drop(state);
        let still_held = self.is_remote_input_locked();
        ticket.note_effect_committed();
        if locked || !still_held {
            ticket.record_outcome(still_held);
        }
        Ok(())
    }

    /// 查询指定会话 owner 自身是否仍有输入锁解除失败待恢复责任（不混入其他会话）。
    pub fn input_lock_recovery_pending_for_owner(&self, owner: &str) -> bool {
        #[cfg(windows)]
        {
            crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending_for_owner(owner)
        }
        #[cfg(not(windows))]
        {
            let _ = owner;
            false
        }
    }

    /// 强制解除全部物理键鼠锁定，失败时保留账本恢复责任由后续重试兜底。
    pub fn force_release_remote_input(&self) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        let result = self.backend.force_release_remote_input_lock();
        if result.is_ok() {
            self.lock_state()?.input_locked = false;
            nndesk_application::record_platform_security_effect_outcome(false);
        }
        result
    }

    /// 精细切换本机隐私防窥模式，并记录底层实际生效模式（回退时不再伪报请求目标）。
    pub fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let _serial = PRIVACY_MODE_SERIAL
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "Windows 隐私屏平台串行锁已中毒".to_owned(),
            })?;
        self.ensure_security_effect_generation()?;
        self.backend.set_privacy_mode(mode)?;
        let effective = self.backend.effective_privacy_mode(mode);
        self.lock_state()?.privacy_mode = effective;
        nndesk_application::record_platform_security_effect_outcome(
            effective != PrivacyScreenMode::Off,
        );
        Ok(())
    }

    /// 带显式代次票据的隐私屏切换：在平台副作用前校验并把真实生效模式登记回票据。
    pub fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        let _serial = PRIVACY_MODE_SERIAL
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "Windows 隐私屏平台串行锁已中毒".to_owned(),
            })?;
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        let prior_mode = self.privacy_screen_mode();
        self.backend.set_privacy_mode_with_ticket(mode, ticket)?;
        let effective = self.backend.effective_privacy_mode(mode);
        if ticket.is_compensating() {
            self.lock_state()?.privacy_mode = effective;
            ticket.record_outcome(effective != PrivacyScreenMode::Off);
        } else if !ticket.try_commit_effect(effective != PrivacyScreenMode::Off) {
            // 原子提交失败：在平台串行锁内回滚到 prior_mode，且保持 effect_committed=false。
            self.backend.set_privacy_mode(prior_mode)?;
            let restored = self.backend.effective_privacy_mode(prior_mode);
            self.lock_state()?.privacy_mode = restored;
            return Err(InfraError::InvalidInput {
                field: "security_command_generation",
                reason: "安全命令提交前票据已失效，已本地回滚原隐私模式".to_owned(),
            });
        } else {
            self.lock_state()?.privacy_mode = effective;
        }
        Ok(())
    }

    /// 带显式代次票据的旧式隐私屏开关兼容入口。
    pub fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode_with_ticket(mode, ticket)
    }

    /// 开启或关闭本机隐私防窥黑屏（默认委托 `BlackoutCurtain` / `Off`）。
    pub fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode(mode)
    }

    /// 执行被控端物理 `Ctrl+Alt+P` 紧急退出防窥：**严格按「先执行 `LockWorkStation` -> 解锁键鼠 -> 撤掉防窥幕」**顺序执行，
    /// 杜绝在关闭防窥幕瞬间暴露未锁定的物理桌面；若未处于防窥态则幂等空操作返回 `Ok(())`。
    pub fn emergency_exit_privacy_and_lock(&self) -> Result<(), InfraError> {
        let (was_privacy, was_input_locked) = {
            let guard = self.lock_state()?;
            (
                guard.privacy_mode != PrivacyScreenMode::Off,
                guard.input_locked,
            )
        };
        if !was_privacy {
            return Ok(());
        }

        let lock_res = self.backend.lock_screen();
        if was_input_locked {
            let unlock_res = self.force_release_remote_input();
            if unlock_res.is_ok() {
                self.lock_state()?.input_locked = false;
            }
        }
        let curtain_res = self.set_privacy_mode(PrivacyScreenMode::Off);
        lock_res?;
        curtain_res
    }

    /// 断开会话时按首次接管前记录的 `original_host_muted` 精确恢复宿主机扬声器静音态。
    pub fn restore_host_audio_state(&self) -> Result<(), InfraError> {
        let Some(original_muted) = self.lock_state()?.original_host_muted else {
            return Ok(());
        };
        self.backend.set_host_audio_muted(original_muted)?;
        let mut guard = self.lock_state()?;
        guard.original_host_muted = None;
        guard.host_audio_muted_active = false;
        Ok(())
    }

    /// 可逆地开启或关闭宿主机默认扬声器静音，并返回变更前的静音状态。
    pub fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        {
            let guard = self.lock_state()?;
            if muted && guard.host_audio_muted_active {
                return Ok(true);
            }
            if !muted && !guard.host_audio_muted_active {
                return Ok(false);
            }
        }
        let previous = self.backend.set_host_audio_muted(muted)?;
        let mut guard = self.lock_state()?;
        if muted {
            if guard.original_host_muted.is_none() {
                guard.original_host_muted = Some(previous);
            }
            guard.host_audio_muted_active = true;
        } else {
            guard.host_audio_muted_active = false;
            if guard.original_host_muted == Some(false) {
                guard.original_host_muted = None;
            }
        }
        Ok(previous)
    }

    /// 查询当前是否处于输入锁定状态（Windows 以物理输入锁专用线程账本为准）。
    pub fn is_remote_input_locked(&self) -> bool {
        #[cfg(windows)]
        if self.use_physical_input_ledger {
            return crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .is_held();
        }
        self.state.lock().map(|g| g.input_locked).unwrap_or(false)
    }

    /// 查询物理键鼠锁是否仍存在未确认解除的恢复责任。
    pub fn input_lock_recovery_pending(&self) -> bool {
        #[cfg(windows)]
        {
            crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 查询隐私屏是否处于待恢复/失败状态（Windows 以统一生命周期账本为准）。
    pub fn privacy_recovery_pending(&self) -> bool {
        #[cfg(windows)]
        {
            crate::platform::win_privacy_curtain::windows_privacy_recovery_pending()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 查询当前是否处于任意隐私防窥保护状态。
    pub fn is_privacy_screen_enabled(&self) -> bool {
        self.privacy_screen_mode() != PrivacyScreenMode::Off
    }

    /// 查询当前激活的精细隐私防窥模式（Windows 以底层统一控制器的实际生效模式为准）。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        let state_mode = self
            .state
            .lock()
            .map(|g| g.privacy_mode)
            .unwrap_or(PrivacyScreenMode::Off);
        self.backend.effective_privacy_mode(state_mode)
    }

    /// 查询当前是否开启了宿主机物理扬声器静音。
    pub fn is_host_audio_muted(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.host_audio_muted_active)
            .unwrap_or(false)
    }

    /// 返回首次静音前记录的宿主机原始静音状态。
    pub fn original_host_audio_muted(&self) -> Option<bool> {
        self.state.lock().ok().and_then(|g| g.original_host_muted)
    }

    /// 锁定远端键鼠并返回 RAII `InputLockGuard`。
    pub fn acquire_input_lock_guard(&self) -> Result<InputLockGuard, InfraError> {
        self.set_remote_input_locked(true)?;
        Ok(InputLockGuard {
            adapter: self.clone(),
            armed: true,
        })
    }

    /// 构造会话级 RAII 安全守卫。
    pub fn session_guard(&self) -> SessionSystemControlGuard {
        SessionSystemControlGuard {
            adapter: self.clone(),
        }
    }

    /// 幂等恢复宿主机安全交互默认状态（单项失败不阻断其余恢复）。
    pub fn restore_safe_defaults(&self) -> Result<(), InfraError> {
        // 退出兜底以真实资源账本为准：会话层布尔可能因超时/崩溃未更新，仍需清理残留锁定与隐私屏。
        // 先释放状态锁再查账本，避免账本查询回读状态锁导致自锁。
        let (state_unlock, state_wake, has_saved_audio) = {
            let guard = self.lock_state()?;
            (
                guard.input_locked,
                guard.privacy_mode != PrivacyScreenMode::Off,
                guard.original_host_muted.is_some(),
            )
        };
        let need_unlock =
            state_unlock || self.is_remote_input_locked() || self.input_lock_recovery_pending();
        let need_wake = state_wake || self.privacy_recovery_pending();
        if !need_unlock && !need_wake && !has_saved_audio {
            return Ok(());
        }
        let mut failures = Vec::new();
        if need_unlock && let Err(err) = self.force_release_remote_input() {
            failures.push(format!("解除输入锁定失败：{err}"));
        }
        if need_wake && let Err(err) = self.set_privacy_mode(PrivacyScreenMode::Off) {
            failures.push(format!("关闭隐私黑屏失败：{err}"));
        }
        if has_saved_audio && let Err(err) = self.restore_host_audio_state() {
            failures.push(format!("恢复宿主机扬声器静音状态失败：{err}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_safe_defaults",
                reason: failures.join("；"),
            })
        }
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SystemControlState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::SystemControl {
            action: "state_lock",
            reason: "系统控制状态锁已中毒".to_owned(),
        })
    }
}

/// 键鼠输入锁定 RAII 守卫。
pub struct InputLockGuard {
    adapter: SystemControlAdapter,
    armed: bool,
}

impl InputLockGuard {
    /// 主动解除输入锁定并返回底层结果。
    pub fn release(mut self) -> Result<(), InfraError> {
        self.armed = false;
        self.adapter.set_remote_input_locked(false)
    }
}

impl Drop for InputLockGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = self.adapter.set_remote_input_locked(false)
        {
            tracing::warn!("输入锁守卫释放失败，账本保留恢复责任：{err}");
        }
    }
}

/// 会话级系统控制 RAII 守卫。
pub struct SessionSystemControlGuard {
    adapter: SystemControlAdapter,
}

impl Drop for SessionSystemControlGuard {
    fn drop(&mut self) {
        if let Err(err) = self.adapter.restore_safe_defaults() {
            tracing::warn!("会话系统控制守卫退出兜底恢复失败，账本保留恢复责任：{err}");
        }
    }
}

impl HostPowerControlPort for SystemControlAdapter {
    fn capabilities(&self) -> HostPlatformCapabilities {
        #[cfg(windows)]
        {
            let elevated =
                crate::platform::win_power_win32::is_current_process_elevated().unwrap_or(false);
            let has_vdd = crate::platform::win_power_win32::has_virtual_display_driver();
            windows_host_capabilities(elevated, has_vdd)
        }
        #[cfg(not(windows))]
        {
            HostPlatformCapabilities {
                supports_privacy_screen: false,
                supports_lock_input: false,
                supports_host_mute: false,
                supports_virtual_display: false,
                supports_ctrl_alt_del: false,
                supports_system_audio: false,
                supports_clipboard: true,
                supports_mic_passthrough: false,
                supports_voice_intercom: false,
                supports_display_mode_switch: false,
                supports_display_scale_switch: false,
                supports_quick_launch: false,
                supports_remote_terminal: false,
                missing_permissions: Vec::new(),
            }
        }
    }

    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        SystemControlAdapter::execute_power_action(self, action).map_err(AppError::from)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_screen(self, enabled).map_err(AppError::from)
    }

    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_screen_with_ticket(self, enabled, ticket)
            .map_err(AppError::from)
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_mode(self, mode).map_err(AppError::from)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_mode_with_ticket(self, mode, ticket)
            .map_err(AppError::from)
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked(self, locked).map_err(AppError::from)
    }

    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        self.privacy_screen_mode()
    }

    fn privacy_recovery_pending(&self) -> bool {
        SystemControlAdapter::privacy_recovery_pending(self)
    }

    fn input_lock_recovery_pending(&self) -> bool {
        SystemControlAdapter::input_lock_recovery_pending(self)
    }

    fn input_lock_recovery_pending_for_owner(&self, owner: &str) -> bool {
        SystemControlAdapter::input_lock_recovery_pending_for_owner(self, owner)
    }

    fn input_lock_held(&self) -> bool {
        self.is_remote_input_locked()
    }

    fn input_lock_held_for_owner(&self, owner: &str) -> bool {
        #[cfg(windows)]
        if self.use_physical_input_ledger {
            return crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .has_active_lock_for_owner(owner);
        }
        let _ = owner;
        self.is_remote_input_locked()
    }

    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        let mut errors = Vec::new();
        #[cfg(windows)]
        {
            if let Err(err) =
                crate::platform::win_privacy_curtain::reconcile_windows_privacy_resources_for_exit()
            {
                errors.push(err.to_string());
            }
            match crate::platform::physical_input_lock::force_unlock_all() {
                Ok(()) => {
                    if let Ok(mut guard) = self.lock_state() {
                        guard.input_locked = false;
                        guard.privacy_mode = PrivacyScreenMode::Off;
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let state_privacy = self
                .state
                .lock()
                .map(|g| g.privacy_mode != PrivacyScreenMode::Off)
                .unwrap_or(true);
            if (state_privacy || SystemControlAdapter::privacy_recovery_pending(self))
                && let Err(err) = self
                    .backend
                    .set_privacy_mode(PrivacyScreenMode::Off)
                    .and_then(|()| {
                        self.lock_state()?.privacy_mode = PrivacyScreenMode::Off;
                        Ok(())
                    })
            {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("兜底恢复隐私屏/物理输入锁失败：{}", errors.join("；")),
            }))
        }
    }

    fn set_input_locked_for_owner(&self, locked: bool, owner: &str) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked_for_owner(self, locked, owner)
            .map_err(AppError::from)
    }

    fn set_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked_for_owner_with_ticket(
            self, locked, owner, ticket,
        )
        .map_err(AppError::from)
    }

    fn force_release_input_lock(&self) -> Result<(), AppError> {
        SystemControlAdapter::force_release_remote_input(self).map_err(AppError::from)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_host_audio_muted(self, muted)
            .map(|_| ())
            .map_err(AppError::from)
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        SystemControlAdapter::restore_host_audio_state(self).map_err(AppError::from)
    }

    fn list_display_modes(&self, display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        list_windows_display_modes(display_id).map_err(AppError::from)
    }

    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        set_windows_display_mode(display_id, width, height, refresh_hz).map_err(AppError::from)
    }

    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        set_windows_display_scale(display_id, scale_percent).map_err(AppError::from)
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        restore_windows_display_settings().map_err(AppError::from)
    }

    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        list_windows_installed_apps().map_err(AppError::from)
    }

    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        launch_windows_remote_app(name, executable_path, args).map_err(AppError::from)
    }

    /// 将阻塞式 Shell 查询留给按需入口，扫描目录时不分配 GDI 资源。
    #[cfg(windows)]
    fn extract_app_icon_png(&self, executable_path: &str) -> Result<Option<Vec<u8>>, AppError> {
        super::win_apps::icons::extract_app_icon_png(executable_path)
    }

    /// 单应用目录和实际启动共享快捷方式解析，避免保存不能附着的入口。
    #[cfg(windows)]
    fn list_standalone_apps(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Ok(self
            .list_apps_catalog_v2()?
            .into_iter()
            .filter(|entry| {
                super::win_apps::standalone_target_path(&entry.executable_path).is_some()
            })
            .collect())
    }

    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = list_windows_installed_apps_v2().map_err(AppError::from)?;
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

    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
