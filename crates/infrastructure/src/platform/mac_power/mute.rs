//! macOS 默认音频输出静音控制（CoreAudio）与 Process Tap 运行时能力探测。
//!
//! 设计取舍：
//! - 能力上报必须只读探测当前默认输出设备是否具备可读可写的原生静音属性或音量标量回退，
//!   不再盲报 `supports_host_mute = true`；
//! - 接管前先按稳定设备 UID 与真实 StreamConfiguration 通道列表完整读取基线，任一读取失败即拒绝修改；
//! - 恢复按保存的设备 UID 重新解析 `AudioDeviceID`，绝不盲改当前默认设备；
//! - 多通道写入失败立即回滚已写通道；`discard_saved_audio_state()` 释放快照后 `Drop` 不再反向取消静音。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
mod core_audio;
mod mute_policy;

pub use mute_policy::{
    HostMuteProbe, HostMuteSupportMode, MacAudioBaseline, MacAudioTransactionStatus,
    MacChannelValue, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    parse_stream_configuration_channel_count, restore_mac_audio_baseline,
    restore_mac_audio_transaction, should_reprobe_mac_default_after_set_failure,
};

use nndesk_application::AppError;

use crate::error::InfraError;

/// 追踪 macOS 宿主机扬声器静音接管前的完整基线，供恢复与 `Drop` 自动还原。
#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMuteState {
    baseline: Option<MacAudioBaseline>,
    active: bool,
    /// 上次事务可能已部分写入，必须保留基线并允许重试，不能按普通幂等态短路。
    recovery_pending: bool,
}

/// macOS 宿主机默认输出静音控制器（含接管前完整设备基线记忆）。
#[derive(Default)]
pub(super) struct MacHostMute {
    #[cfg(target_os = "macos")]
    state: Mutex<MacMuteState>,
}

impl MacHostMute {
    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的完整 UID/通道基线以便恢复。
    pub(super) fn set_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            if muted && state.active && !state.recovery_pending {
                return Ok(());
            }
            if !muted && !state.active && !state.recovery_pending {
                return Ok(());
            }
            let previous_active = state.active;
            if muted && state.baseline.is_none() {
                let baseline =
                    core_audio::capture_default_output_baseline().map_err(AppError::from)?;
                state.baseline = Some(baseline);
            }
            let Some(baseline) = state.baseline.clone() else {
                return Err(AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "macOS 默认输出静音基线缺失，无法安全重试".to_owned(),
                }));
            };
            let mut status = MacAudioTransactionStatus::default();
            match core_audio::apply_baseline_target(&baseline, muted, &mut status) {
                Ok(()) => {
                    state.active = muted;
                    state.recovery_pending = false;
                    if !muted && baseline.can_clear_after_unmute() {
                        state.baseline = None;
                    }
                    Ok(())
                }
                Err(err) => {
                    if should_reprobe_mac_default_after_set_failure(status, previous_active) {
                        // 零写入且当前未持有静音时可重新探测；已持有时仅 UID 解析失败清理旧基线。
                        state.baseline = None;
                        state.active = false;
                        state.recovery_pending = false;
                    } else {
                        // 读失败或已开始写入都保守保留恢复责任，绝不把部分事务当成成功。
                        state.recovery_pending = true;
                        if status.write_started {
                            state.active = muted || previous_active;
                        }
                    }
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "当前非 macOS 平台，无法调用 CoreAudio 默认输出静音".to_owned(),
            }))
        }
    }

    /// 断开会话时按保存的设备 UID 与通道基线恢复原始静音态（未接管时幂等成功）；
    /// 恢复失败保留基线供重试，绝不谎报成功。
    pub(super) fn restore(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            // 与 set_muted/discard 共用状态锁，恢复期间的并发切换不能覆盖基线。
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            let previous_active = state.active;
            let Some(baseline) = state.baseline.clone() else {
                if state.recovery_pending {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "macOS 音频恢复基线缺失，无法完成挂起恢复".to_owned(),
                    }));
                }
                return Ok(());
            };
            let mut status = MacAudioTransactionStatus::default();
            match core_audio::restore_baseline(&baseline, &mut status) {
                Ok(()) => {
                    state.baseline = None;
                    state.active = false;
                    state.recovery_pending = false;
                    Ok(())
                }
                Err(err) => {
                    if status.should_reprobe_default_device() {
                        state.baseline = None;
                        state.active = false;
                        state.recovery_pending = false;
                    } else {
                        state.active = previous_active;
                        state.recovery_pending = true;
                    }
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }

    /// 用户选择「断开后不恢复远端声音设置」时释放基线快照，确保 `Drop` 不会反向取消刻意保留的静音。
    pub(super) fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            state.baseline = None;
            state.active = false;
            state.recovery_pending = false;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }
}

impl Drop for MacHostMute {
    /// 销毁时按保存的设备 UID 与完整通道基线恢复静音态，防止宿主机永久静音或误改另一台默认设备。
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.state.lock()
                && let Some(baseline) = state.baseline.take()
            {
                let mut status = MacAudioTransactionStatus::default();
                if let Err(err) = core_audio::restore_baseline(&baseline, &mut status) {
                    tracing::warn!("macOS 宿主机静音退出兜底恢复失败：{err}");
                }
                state.active = false;
                state.recovery_pending = false;
            }
        }
    }
}

/// 只读探测当前默认输出设备是否支持原生静音或音量标量回退（不产生任何写副作用）。
pub fn probe_default_output_mute_support() -> HostMuteProbe {
    #[cfg(target_os = "macos")]
    {
        core_audio::probe_default_output_mute_support()
    }
    #[cfg(not(target_os = "macos"))]
    {
        HostMuteProbe {
            device_uid: String::new(),
            device_name: String::new(),
            channel_count: 0,
            mode: HostMuteSupportMode::Unsupported,
            detail: Some("当前平台非 macOS，无法探测 CoreAudio 输出设备".to_owned()),
        }
    }
}

/// 构造静音状态锁中毒错误。
#[cfg(target_os = "macos")]
fn poisoned_error() -> AppError {
    AppError::from(InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "macOS 静音状态锁已中毒".to_owned(),
    })
}

/// 检测当前运行 macOS 系统版本是否支持 CoreAudio Process Tap（macOS 14.2+）。
#[cfg(target_os = "macos")]
pub(super) fn supports_process_tap_runtime() -> bool {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `sysctlbyname("kern.osproductversion")` 为只读系统版本查询。
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    let end = buf[..len.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(len.min(buf.len()));
    let Ok(text) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    let mut parts = text.trim().split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok());
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    matches!(major, Some(m) if m > 14 || (m == 14 && minor >= 2))
}
