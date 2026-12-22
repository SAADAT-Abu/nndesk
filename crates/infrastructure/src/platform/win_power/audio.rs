//! Windows 宿主机音频静音基线状态机：与电源/隐私状态锁解耦，统一处理捕获、切换、恢复与丢弃。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex, MutexGuard};

use crate::{
    error::InfraError,
    platform::win_power_backend::{HostAudioMuteBaseline, SystemControlBackend},
};

#[derive(Default)]
struct HostAudioState {
    baseline: Option<HostAudioMuteBaseline>,
    active: bool,
    /// 上次操作可能已部分写入；即使 active 看起来已回到目标值，也必须允许重试与恢复。
    recovery_pending: bool,
}

/// 可克隆的音频状态控制器；适配器克隆共享同一基线，避免会话守卫副本各自恢复不同快照。
#[derive(Clone, Default)]
pub(super) struct WinHostAudioMute {
    state: Arc<Mutex<HostAudioState>>,
    /// 序列化捕获/切换/恢复/丢弃，避免并发请求互相覆盖基线或重复写设备。
    operation: Arc<Mutex<()>>,
}

impl WinHostAudioMute {
    /// 按保存基线恢复原始静音态；失败保留基线并标记挂起恢复供重试。
    pub(super) fn restore(&self, backend: &dyn SystemControlBackend) -> Result<(), InfraError> {
        let _operation = self.lock_operation()?;
        let (baseline, recovery_pending) = {
            let state = self.lock()?;
            (state.baseline.clone(), state.recovery_pending)
        };
        let Some(baseline) = baseline else {
            if recovery_pending {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "The Windows audio restore baseline is missing, so the suspend restore cannot finish".to_owned(),
                });
            }
            return Ok(());
        };
        let result = backend.restore_host_audio_baseline(&baseline);
        let mut state = self.lock()?;
        match result {
            Ok(()) => {
                state.baseline = None;
                state.active = false;
                state.recovery_pending = false;
                Ok(())
            }
            Err(err) => {
                state.recovery_pending = true;
                Err(err)
            }
        }
    }

    /// 用户选择断开后不恢复时显式释放基线，Drop/安全兜底不再反向取消静音。
    pub(super) fn discard(&self) -> Result<(), InfraError> {
        let _operation = self.lock_operation()?;
        let mut state = self.lock()?;
        state.baseline = None;
        state.active = false;
        state.recovery_pending = false;
        Ok(())
    }

    /// 对已有基线执行切换；任何失败都保留基线并阻止下一次请求按旧 active 状态短路。
    fn apply_existing_baseline(
        &self,
        backend: &dyn SystemControlBackend,
        baseline: &HostAudioMuteBaseline,
        muted: bool,
        previous_active: bool,
    ) -> Result<bool, InfraError> {
        let result = backend.apply_host_audio_baseline_target(baseline, muted);
        let mut state = self.lock()?;
        match result {
            Ok(previous) => {
                state.active = muted;
                state.recovery_pending = false;
                if !muted
                    && state
                        .baseline
                        .as_ref()
                        .is_some_and(HostAudioMuteBaseline::is_unmuted_baseline)
                {
                    state.baseline = None;
                }
                Ok(previous)
            }
            Err(err) => {
                state.active = muted || previous_active;
                state.recovery_pending = true;
                Err(err)
            }
        }
    }

    /// 首次接管先只读捕获完整基线并落盘状态，再写端点；旧后端保留兼容回退但不能伪装事务成功。
    pub(super) fn set_muted(
        &self,
        backend: &dyn SystemControlBackend,
        muted: bool,
    ) -> Result<bool, InfraError> {
        let _operation = self.lock_operation()?;
        let (existing_baseline, active, recovery_pending) = {
            let state = self.lock()?;
            (state.baseline.clone(), state.active, state.recovery_pending)
        };
        if muted && active && !recovery_pending {
            return Ok(true);
        }
        if !muted && !active && !recovery_pending {
            return Ok(false);
        }
        if let Some(baseline) = existing_baseline {
            return self.apply_existing_baseline(backend, &baseline, muted, active);
        }

        if muted {
            if let Some(baseline) = backend.capture_host_audio_mute_baseline_read_only()? {
                // 在任何设备写入前保存稳定身份；apply 失败时 apply_existing_baseline 会保留它。
                self.lock()?.baseline = Some(baseline.clone());
                return self.apply_existing_baseline(backend, &baseline, true, active);
            }
            // 兼容仅实现旧 capture-and-mute 接口的测试/第三方后端；生产 Windows 使用上面的只读路径。
            let result = backend.capture_host_audio_mute_baseline(true);
            let mut state = self.lock()?;
            match result {
                Ok(baseline) => {
                    let previous = baseline.primary_muted().unwrap_or(false);
                    state.baseline = Some(baseline);
                    state.active = true;
                    state.recovery_pending = false;
                    Ok(previous)
                }
                Err(err) => {
                    state.recovery_pending = true;
                    Err(err)
                }
            }
        } else {
            // 无基线的旧后端只能兼容回退；有挂起恢复时仍尝试明确取消，绝不返回假成功。
            let result = backend.set_host_audio_muted(false);
            let mut state = self.lock()?;
            match result {
                Ok(previous) => {
                    state.active = false;
                    state.recovery_pending = false;
                    Ok(previous)
                }
                Err(err) => {
                    state.recovery_pending = true;
                    Err(err)
                }
            }
        }
    }

    /// 返回当前是否处于本适配器接管的静音态。
    pub(super) fn is_muted(&self) -> bool {
        self.state.lock().map(|state| state.active).unwrap_or(false)
    }

    /// 返回首个端点的原始静音态，供既有诊断接口兼容使用。
    pub(super) fn original_muted(&self) -> Option<bool> {
        self.state.lock().ok().and_then(|state| {
            state
                .baseline
                .as_ref()
                .and_then(HostAudioMuteBaseline::primary_muted)
        })
    }

    /// 判断是否存在尚未恢复或丢弃的恢复责任；锁失败必须向上传播，不能误判为无基线。
    pub(super) fn has_baseline(&self) -> Result<bool, InfraError> {
        let state = self.lock()?;
        Ok(state.baseline.is_some() || state.recovery_pending)
    }

    /// 将状态锁中毒转换为统一系统控制错误，绝不静默继续操作音频设备。
    fn lock(&self) -> Result<MutexGuard<'_, HostAudioState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::SystemControl {
            action: "state_lock",
            reason: "The system control audio state lock is poisoned".to_owned(),
        })
    }

    /// 操作锁中毒也必须显式失败，不能降级为跳过设备恢复。
    fn lock_operation(&self) -> Result<MutexGuard<'_, ()>, InfraError> {
        self.operation
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "state_lock",
                reason: "The system control audio operation lock is poisoned".to_owned(),
            })
    }
}
