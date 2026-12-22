//! Windows 宿主机平台能力声明与真实 Win32 `SystemControlBackend` 实现子模块。
//!
//! @author kongweiguang

use std::collections::HashSet;

use nndesk_application::ports::system::HostPlatformCapabilities;
use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;

/// Windows 系统策略注册表子键（`HKLM`），用于控制软件生成安全注意序列（`SendSAS`）。
pub const WINDOWS_POLICIES_SYSTEM_SUBKEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
/// Windows 允许软件调用 `sas.dll!SendSAS` 的 DWORD 策略值名称。
pub const SOFTWARE_SAS_GENERATION_VALUE: &str = "SoftwareSASGeneration";
/// 位 0：允许 Windows 系统服务调用 `SendSAS(FALSE)`（`1`）。
pub const SOFTWARE_SAS_ALLOW_SERVICES: u32 = 1;
/// 位 1：允许轻松访问应用程序调用 `SendSAS(TRUE)`（`2`）。
pub const SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS: u32 = 2;
/// 同时允许系统服务与轻松访问应用程序生成软件 SAS（`3`）。
pub const SOFTWARE_SAS_ALLOW_ALL: u32 =
    SOFTWARE_SAS_ALLOW_SERVICES | SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS;

/// 计算 `HKLM\...\Policies\System\SoftwareSASGeneration` 的最小权限幂等更新目标值。
///
/// 设计原因与取舍：
/// - Windows Server 默认未配置或为 `0`，此时 `sas.dll!SendSAS(FALSE)` 返回 `void` 并被系统静默丢弃，
///   导致主控端误报「已发送 Ctrl+Alt+Del」但锁屏界面无法弹出密码输入框；
/// - `SendSAS(FALSE)` 要求位 0（`SOFTWARE_SAS_ALLOW_SERVICES = 1`）置位：
///   - 当前值为 `1` 或 `3`（位 0 已置位）时返回 `None`，零冗余写注册表且绝不降级已有 `3`；
///   - 为 `2`（仅允许轻松访问应用）时返回 `Some(3)` 保留既有授权；
/// - 文档仅定义 `0..=3`，缺失、为 `0` 或越界损坏时一律修复为 `Some(1)`，
///   不对任意 DWORD 按位合并，避免写入非法值或因位 0 已置位而漏修。
pub const fn plan_software_sas_generation_update(current: Option<u32>) -> Option<u32> {
    match current {
        Some(SOFTWARE_SAS_ALLOW_SERVICES | SOFTWARE_SAS_ALLOW_ALL) => None,
        Some(SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS) => Some(SOFTWARE_SAS_ALLOW_ALL),
        _ => Some(SOFTWARE_SAS_ALLOW_SERVICES),
    }
}

/// 宿主机音频静音接管前的可恢复基线：旧后端/测试替身使用单布尔；
/// Windows 保留 `eConsole` / `eMultimedia` 各自去重后的端点标识与原静音态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostAudioMuteBaseline {
    Bool(bool),
    Endpoints(Vec<(String, bool)>),
}

impl HostAudioMuteBaseline {
    /// 返回用于日志/兼容公开查询的代表性原始静音态（端点基线取首个端点）。
    pub fn primary_muted(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::Endpoints(list) => list.first().map(|(_, muted)| *muted),
        }
    }

    /// 判断基线是否已全部处于未静音态，用于手动取消静音后安全释放恢复快照。
    pub fn is_unmuted_baseline(&self) -> bool {
        match self {
            Self::Bool(value) => !*value,
            Self::Endpoints(list) => list.iter().all(|(_, muted)| !*muted),
        }
    }
}

/// 按端点标识去重并保留首次出现顺序，避免 `eConsole`/`eMultimedia` 指向同一物理设备时重复写入。
pub fn dedup_host_audio_endpoints(endpoints: Vec<(String, bool)>) -> Vec<(String, bool)> {
    let mut seen = HashSet::new();
    endpoints
        .into_iter()
        .filter(|(endpoint_id, _)| seen.insert(endpoint_id.clone()))
        .collect()
}

/// 对多个输出端点顺序写入目标静音态；任一写入失败立即逆序回滚此前已写入端点并返回聚合中文错误，
/// 避免半静音残留（例如仅 `eConsole` 被静音而 `eMultimedia` 写入失败）。
pub fn apply_host_mute_endpoints(
    endpoints: &[(String, bool)],
    muted: bool,
    mut write: impl FnMut(&str, bool) -> Result<(), InfraError>,
) -> Result<HostAudioMuteBaseline, InfraError> {
    let unique = dedup_host_audio_endpoints(endpoints.to_vec());
    if unique.is_empty() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "No usable default audio output endpoint was found".to_owned(),
        });
    }
    let mut applied: Vec<(String, bool)> = Vec::with_capacity(unique.len());
    for (endpoint_id, original_muted) in &unique {
        match write(endpoint_id, muted) {
            Ok(()) => applied.push((endpoint_id.clone(), *original_muted)),
            Err(write_err) => {
                let mut rollback_errors = Vec::new();
                // 写失败也可能发生在设备已部分受理之后；原值与目标值不同时必须一并尝试回滚当前端点。
                if *original_muted != muted
                    && let Err(err) = write(endpoint_id, *original_muted)
                {
                    rollback_errors.push(format!("{endpoint_id}: {err}"));
                }
                for (applied_id, applied_original) in applied.iter().rev() {
                    if let Err(err) = write(applied_id, *applied_original) {
                        rollback_errors.push(format!("{applied_id}: {err}"));
                    }
                }
                let reason = if rollback_errors.is_empty() {
                    format!(
                        "Failed to mute endpoint {endpoint_id}: {write_err} (endpoints written earlier were rolled back)"
                    )
                } else {
                    format!(
                        "Failed to mute endpoint {endpoint_id}: {write_err}; rolling back some endpoints also failed: {}",
                        rollback_errors.join("; ")
                    )
                };
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason,
                });
            }
        }
    }
    Ok(HostAudioMuteBaseline::Endpoints(applied))
}

/// 操作系统电源与安全控制底层后端抽象，生产使用 `WindowsSystemControlBackend`，测试注入零副作用桩。
pub trait SystemControlBackend: Send + Sync {
    /// 锁定当前交互式用户桌面（Win32 `LockWorkStation`）。
    fn lock_screen(&self) -> Result<(), InfraError>;

    /// 注销当前用户会话（Win32 `ExitWindowsEx(EWX_LOGOFF)`）。
    fn sign_out(&self) -> Result<(), InfraError>;

    /// 模拟安全注意序列 Ctrl+Alt+Del。
    fn send_ctrl_alt_del(&self) -> Result<(), InfraError>;

    /// 重启宿主机。
    fn restart(&self) -> Result<(), InfraError>;

    /// 关闭宿主机。
    fn shutdown(&self) -> Result<(), InfraError>;

    /// 锁定或解除锁定本机物理键鼠输入（Win32 `BlockInput`）。
    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError>;

    /// 关联指定会话的物理键鼠锁申请/释放；默认回退到无归属接口以兼容注入桩。
    fn set_remote_input_locked_for_owner(
        &self,
        locked: bool,
        _owner: &str,
    ) -> Result<(), InfraError> {
        self.set_remote_input_locked(locked)
    }

    /// 带显式代次票据的归属物理输入锁切换，默认校验后在平台副作用前委托。
    fn set_remote_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(ticket_generation_error)?;
        self.set_remote_input_locked_for_owner(locked, owner)
    }

    /// 无条件解除全部物理键鼠锁定责任（紧急退出与进程兜底）。
    fn force_release_remote_input_lock(&self) -> Result<(), InfraError> {
        self.set_remote_input_locked(false)
    }

    /// 开启或关闭隐私防窥黑屏。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError>;

    /// 精细切换被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// 带显式代次票据的隐私屏切换，默认校验后委托兼容实现。
    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(ticket_generation_error)?;
        self.set_privacy_mode(mode)
    }

    /// 带显式代次票据的旧式隐私屏开关兼容入口。
    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(ticket_generation_error)?;
        self.set_privacy_screen(enabled)
    }

    /// 返回后端视角下实际生效模式；测试注入桩默认回传适配器记录态，真实平台后端覆盖为 OS 权威值。
    fn effective_privacy_mode(&self, state_mode: PrivacyScreenMode) -> PrivacyScreenMode {
        state_mode
    }

    /// 开启或关闭宿主机默认音频输出设备的系统级静音，并返回变更前的原始静音状态。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason:
                "The current system control backend does not implement host speaker mute control"
                    .to_owned(),
        })
    }

    /// 接管宿主机音频静音并返回可恢复基线；默认回退到单布尔 `set_host_audio_muted` 以兼容旧后端/测试替身。
    fn capture_host_audio_mute_baseline(
        &self,
        muted: bool,
    ) -> Result<HostAudioMuteBaseline, InfraError> {
        let previous = self.set_host_audio_muted(muted)?;
        Ok(HostAudioMuteBaseline::Bool(previous))
    }

    /// 只读捕获可恢复基线；返回 `None` 表示旧后端仅提供 capture-and-mute 兼容接口。
    /// 端点感知后端必须返回完整的稳定身份基线，且此调用不得产生任何设备写副作用。
    fn capture_host_audio_mute_baseline_read_only(
        &self,
    ) -> Result<Option<HostAudioMuteBaseline>, InfraError> {
        Ok(None)
    }

    /// 对已经保存的基线所标识的同一设备/端点再次应用静音目标，返回操作前的代表性静音态。
    /// 默认旧后端仅支持单布尔；端点基线必须由端点感知后端按稳定标识实现，禁止回落到当前默认设备。
    fn apply_host_audio_baseline_target(
        &self,
        baseline: &HostAudioMuteBaseline,
        muted: bool,
    ) -> Result<bool, InfraError> {
        match baseline {
            HostAudioMuteBaseline::Bool(_) => self.set_host_audio_muted(muted),
            HostAudioMuteBaseline::Endpoints(_) => Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "The current system control backend does not support toggling host audio mute again by endpoint identifier".to_owned(),
            }),
        }
    }

    /// 按已捕获基线精确恢复宿主机音频静音态（单布尔或按端点恢复）。
    fn restore_host_audio_baseline(
        &self,
        baseline: &HostAudioMuteBaseline,
    ) -> Result<(), InfraError> {
        match baseline {
            HostAudioMuteBaseline::Bool(previous) => {
                self.set_host_audio_muted(*previous).map(|_| ())
            }
            HostAudioMuteBaseline::Endpoints(_) => Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "The current system control backend does not support restoring the host audio baseline by endpoint".to_owned(),
            }),
        }
    }
}

/// 构造 Windows 宿主机真实平台能力声明。
pub fn windows_host_capabilities(
    is_elevated: bool,
    has_virtual_display: bool,
) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: true,
        supports_lock_input: is_elevated,
        supports_host_mute: true,
        supports_virtual_display: has_virtual_display,
        supports_ctrl_alt_del: is_elevated,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: true,
        supports_voice_intercom: true,
        supports_display_mode_switch: true,
        supports_display_scale_switch: true,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions: Vec::new(),
    }
}

/// 基于真实 Win32 API 的系统电源与安全控制后端。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSystemControlBackend;

#[cfg(windows)]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::lock_workstation()
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::sign_out_session()
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::send_sas_ctrl_alt_del()
    }

    fn restart(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::initiate_power_transition(true)
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::initiate_power_transition(false)
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        crate::platform::physical_input_lock::set_locked(locked)
    }

    fn set_remote_input_locked_for_owner(
        &self,
        locked: bool,
        owner: &str,
    ) -> Result<(), InfraError> {
        crate::platform::physical_input_lock::set_locked_for_owner(locked, owner)
    }

    fn set_remote_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(ticket_generation_error)?;
        crate::platform::physical_input_lock::set_locked_for_owner_with_ticket(
            locked, owner, ticket,
        )
    }

    fn force_release_remote_input_lock(&self) -> Result<(), InfraError> {
        crate::platform::physical_input_lock::force_unlock_all()
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.set_privacy_mode(if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        })
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        crate::platform::win_privacy_curtain::set_windows_privacy_mode(mode)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(ticket_generation_error)?;
        crate::platform::win_privacy_curtain::set_windows_privacy_mode_with_ticket(mode, ticket)
    }

    fn effective_privacy_mode(&self, _state_mode: PrivacyScreenMode) -> PrivacyScreenMode {
        crate::platform::win_privacy_curtain::current_windows_privacy_mode()
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        crate::platform::win_power_audio::set_default_render_audio_muted(muted)
    }

    fn capture_host_audio_mute_baseline(
        &self,
        muted: bool,
    ) -> Result<HostAudioMuteBaseline, InfraError> {
        crate::platform::win_power_audio::capture_and_mute_default_render_audio(muted)
    }

    fn capture_host_audio_mute_baseline_read_only(
        &self,
    ) -> Result<Option<HostAudioMuteBaseline>, InfraError> {
        crate::platform::win_power_audio::capture_default_render_audio_baseline().map(Some)
    }

    fn apply_host_audio_baseline_target(
        &self,
        baseline: &HostAudioMuteBaseline,
        muted: bool,
    ) -> Result<bool, InfraError> {
        match baseline {
            HostAudioMuteBaseline::Endpoints(endpoints) => {
                crate::platform::win_power_audio::apply_saved_render_audio_endpoints(
                    endpoints, muted,
                )
            }
            HostAudioMuteBaseline::Bool(_) => self.set_host_audio_muted(muted),
        }
    }

    fn restore_host_audio_baseline(
        &self,
        baseline: &HostAudioMuteBaseline,
    ) -> Result<(), InfraError> {
        match baseline {
            HostAudioMuteBaseline::Endpoints(endpoints) => {
                crate::platform::win_power_audio::restore_default_render_audio_endpoints(endpoints)
            }
            HostAudioMuteBaseline::Bool(previous) => {
                self.set_host_audio_muted(*previous).map(|_| ())
            }
        }
    }
}

#[cfg(not(windows))]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_screen"))
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("sign_out"))
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("send_ctrl_alt_del"))
    }

    fn restart(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("restart"))
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("shutdown"))
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_remote_input"))
    }

    fn set_remote_input_locked_for_owner(
        &self,
        _locked: bool,
        _owner: &str,
    ) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_remote_input"))
    }

    fn force_release_remote_input_lock(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_remote_input"))
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("privacy_screen"))
    }
}

/// 把显式票据校验失败统一映射为基础设施代次过期错误，禁止平台忽略后继续执行。
fn ticket_generation_error(err: nndesk_application::AppError) -> InfraError {
    InfraError::InvalidInput {
        field: "security_command_generation",
        reason: err.to_string(),
    }
}

#[cfg(not(windows))]
fn unsupported_platform_error(action: &'static str) -> InfraError {
    InfraError::SystemControl {
        action,
        reason: "This remote power/security system control operation is not supported on non-Windows platforms yet".to_owned(),
    }
}
