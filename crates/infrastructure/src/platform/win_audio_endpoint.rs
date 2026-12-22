//! 崩溃安全的 Windows 虚拟麦克风默认端点自动切换与双重兜底还原管理器（`audio_endpoint_state.json`）。
//!
//! 铁律保证（Write-Ahead Crash Recovery）：
//! 1. **先原子落盘、后切默认设备**：在调用 `IPolicyConfig::SetDefaultEndpoint` 修改 `eConsole` + `eCommunications`
//!    之前，必须先将用户原本的物理默认麦克风 Endpoint ID 通过 `atomic_write_file`（`sync_all` + `rename`）
//!    持久化至 `audio_endpoint_state.json`；若写盘失败立即中止切换，绝不裸切！
//! 2. **防虚拟麦污染原始备份**：若上次进程崩溃导致系统当前默认已停留在虚拟声卡，合并既有 `audio_endpoint_state.json`
//!    中的真实物理麦备份，绝不把 `CABLE Output` 误当作原物理麦覆盖落盘；
//! 3. **关麦 / 断开会话 / 进程冷启动三重兜底还原**：仅在底层默认端点成功切回物理麦后才清理 `audio_endpoint_state.json`。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::Utc;
use nndesk_application::{AppError, ports::audio::AudioEndpointPort};
use nndesk_domain::AudioDeviceBrief;

pub use crate::platform::win_audio_state::{
    AUDIO_ENDPOINT_STATE_FILENAME, AUDIO_ENDPOINT_STATE_SCHEMA_VERSION, CaptureEndpointInfo,
    DefaultCaptureSnapshot, PairedVirtualMicRoute, PersistedAudioEndpointState, VirtualAudioFamily,
    audio_endpoint_state_path, classify_virtual_audio_family, classify_virtual_microphone_rank,
    deduplicate_audio_device_briefs, enumerate_paired_virtual_mic_devices,
    is_virtual_render_endpoint_name, resolve_paired_virtual_mic_devices,
    select_best_virtual_microphone,
};
use crate::{
    error::InfraError,
    platform::win_audio_state::{load_audio_state, remove_audio_state, save_audio_state},
};

/// 录音默认端点读写后端抽象：生产使用 `WindowsPolicyConfigBackend`，集成测试注入零副作用内存模拟后端。
pub trait AudioEndpointBackend: Send + Sync {
    /// 列出全部在线播放输出设备。
    fn list_active_render_endpoints(&self) -> Result<Vec<AudioDeviceBrief>, InfraError> {
        Ok(Vec::new())
    }

    /// 列出全部在线录音输入设备。
    fn list_active_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError>;

    /// 读取当前各角色默认录音设备快照。
    fn get_default_capture_snapshot(&self) -> Result<DefaultCaptureSnapshot, InfraError>;

    /// 将 `endpoint_id` 设为对应角色的默认录音设备。
    fn set_default_capture_endpoint(
        &self,
        endpoint_id: &str,
        set_console: bool,
        set_communications: bool,
        set_multimedia: bool,
    ) -> Result<(), InfraError>;
}

/// 基于真实 Windows `IMMDeviceEnumerator` + `IPolicyConfig`（含 `IPolicyConfigVista` 回退）的生产后端。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPolicyConfigBackend;

impl AudioEndpointBackend for WindowsPolicyConfigBackend {
    fn list_active_render_endpoints(&self) -> Result<Vec<AudioDeviceBrief>, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::enumerate_active_render_endpoints()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    fn list_active_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::enumerate_active_capture_endpoints()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    fn get_default_capture_snapshot(&self) -> Result<DefaultCaptureSnapshot, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::query_default_capture_snapshot()
        }
        #[cfg(not(windows))]
        {
            Ok(DefaultCaptureSnapshot::default())
        }
    }

    fn set_default_capture_endpoint(
        &self,
        endpoint_id: &str,
        set_console: bool,
        set_communications: bool,
        set_multimedia: bool,
    ) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::apply_default_capture_endpoint(
                endpoint_id,
                set_console,
                set_communications,
                set_multimedia,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (endpoint_id, set_console, set_communications, set_multimedia);
            Err(InfraError::Unsupported {
                feature: "virtual_mic_default_switch",
                reason: "This is not Windows, so switching the default recording device through IPolicyConfig is not supported".to_owned(),
            })
        }
    }
}

/// 崩溃安全的虚拟麦克风默认录音端点路由管理器。
#[derive(Clone)]
pub struct WindowsAudioEndpointManager {
    backend: Arc<dyn AudioEndpointBackend>,
    state_path: PathBuf,
    memory_state: Arc<Mutex<Option<PersistedAudioEndpointState>>>,
}

impl WindowsAudioEndpointManager {
    /// 使用生产 `IPolicyConfig` 后端与指定 `audio_endpoint_state.json` 路径构造管理器。
    pub fn new(state_path: PathBuf) -> Self {
        Self::with_backend(Arc::new(WindowsPolicyConfigBackend), state_path)
    }

    /// 注入自定义后端与状态文件路径（供崩溃恢复与防哑麦集成测试使用）。
    pub fn with_backend(backend: Arc<dyn AudioEndpointBackend>, state_path: PathBuf) -> Self {
        Self {
            backend,
            state_path,
            memory_state: Arc::new(Mutex::new(None)),
        }
    }

    /// 返回绑定的 `audio_endpoint_state.json` 路径。
    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// 列出本机所有活跃录音端点（含虚拟麦标记）。
    pub fn list_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError> {
        self.backend.list_active_capture_endpoints()
    }

    /// 通过当前后端同时枚举在线渲染与录音端点，解析严格同家族成对可用的虚拟麦克风路由。
    pub fn probe_paired_virtual_mic(
        &self,
        preferred: Option<&str>,
    ) -> Result<Option<PairedVirtualMicRoute>, InfraError> {
        let renders = deduplicate_audio_device_briefs(self.backend.list_active_render_endpoints()?);
        let captures = deduplicate_audio_device_briefs(
            self.backend
                .list_active_capture_endpoints()?
                .into_iter()
                .map(|ep| AudioDeviceBrief {
                    id: ep.id,
                    name: ep.friendly_name,
                    is_default: false,
                    is_virtual: ep.is_virtual_mic,
                })
                .collect(),
        );
        Ok(resolve_paired_virtual_mic_devices(
            &renders, &captures, preferred,
        ))
    }

    /// 进程冷启动或 Session 0 看门狗自检入口：若磁盘残留上次崩溃未还原的 `audio_endpoint_state.json`，立即还原用户物理麦克风。
    pub fn recover_on_cold_start(&self) -> Result<bool, InfraError> {
        let Some(persisted) = load_audio_state(&self.state_path)? else {
            return Ok(false);
        };
        {
            let mut guard = self.lock_memory()?;
            if guard.is_none() {
                *guard = Some(persisted);
            }
        }
        self.restore_original_microphone()?;
        Ok(true)
    }

    /// 将虚拟麦克风临时切换为系统默认 `eConsole` + `eCommunications` 录音设备：
    /// 严格先将原始物理默认麦原子落盘至 `audio_endpoint_state.json`，写盘成功后再调用 `IPolicyConfig`。
    pub fn switch_to_virtual_microphone(
        &self,
        preferred_virtual_mic: Option<&str>,
    ) -> Result<CaptureEndpointInfo, InfraError> {
        let endpoints = self.backend.list_active_capture_endpoints()?;
        let target_virtual =
            select_best_virtual_microphone(&endpoints, preferred_virtual_mic)
                .cloned()
                .ok_or_else(|| InfraError::Unsupported {
                    feature: "virtual_mic_missing",
                    reason: "No usable virtual microphone recording endpoint detected (such as VB-Cable `CABLE Output` or `Steam Streaming Microphone`)".to_owned(),
                })?;

        // 先合并磁盘或内存中尚未还原的原始物理麦记录，绝不允许用虚拟声卡 ID 覆盖真实物理麦备份！
        let existing_backup = {
            let mem = self.lock_memory()?.clone();
            match mem {
                Some(s) => Some(s),
                None => load_audio_state(&self.state_path)?,
            }
        };

        let live_defaults = self.backend.get_default_capture_snapshot()?;
        let is_virtual_id = |id: &str| -> bool {
            endpoints
                .iter()
                .any(|ep| ep.id.eq_ignore_ascii_case(id) && ep.is_virtual_mic)
        };
        let first_physical_id = || -> Option<String> {
            endpoints
                .iter()
                .find(|ep| !ep.is_virtual_mic)
                .map(|ep| ep.id.clone())
        };

        let pick_safe_physical = |saved: Option<String>, live: Option<String>| -> Option<String> {
            if let Some(s) = saved.filter(|id| !is_virtual_id(id)) {
                return Some(s);
            }
            if let Some(l) = live.filter(|id| !is_virtual_id(id)) {
                return Some(l);
            }
            first_physical_id()
        };

        let state_to_persist = PersistedAudioEndpointState {
            schema_version: AUDIO_ENDPOINT_STATE_SCHEMA_VERSION,
            original_console_id: pick_safe_physical(
                existing_backup
                    .as_ref()
                    .and_then(|b| b.original_console_id.clone()),
                live_defaults.console_id,
            ),
            original_communications_id: pick_safe_physical(
                existing_backup
                    .as_ref()
                    .and_then(|b| b.original_communications_id.clone()),
                live_defaults.communications_id,
            ),
            original_multimedia_id: pick_safe_physical(
                existing_backup
                    .as_ref()
                    .and_then(|b| b.original_multimedia_id.clone()),
                live_defaults.multimedia_id,
            ),
            active_virtual_endpoint_id: target_virtual.id.clone(),
            switched_at_unix_ms: Utc::now().timestamp_millis(),
        };

        // 铁律第 1 步：切换系统默认端点前，必须先原子落盘 `audio_endpoint_state.json`！
        save_audio_state(&self.state_path, &state_to_persist)?;
        {
            *self.lock_memory()? = Some(state_to_persist.clone());
        }

        // 铁律第 2 步：执行 `eConsole` + `eCommunications`（及同步 `eMultimedia`）切换；若失败立即回滚。
        if let Err(switch_err) =
            self.backend
                .set_default_capture_endpoint(&target_virtual.id, true, true, true)
        {
            if existing_backup.is_none() {
                let _ = self.restore_from_record(&state_to_persist, &endpoints);
                *self.lock_memory()? = None;
                let _ = remove_audio_state(&self.state_path);
            }
            return Err(switch_err);
        }

        Ok(target_virtual)
    }

    /// 切换虚拟麦克风并返回离开作用域自动还原物理麦的 RAII 守卫。
    pub fn acquire_virtual_mic_guard(
        &self,
        preferred_virtual_mic: Option<&str>,
    ) -> Result<(CaptureEndpointInfo, VirtualMicRouteGuard), InfraError> {
        let info = self.switch_to_virtual_microphone(preferred_virtual_mic)?;
        Ok((
            info,
            VirtualMicRouteGuard {
                manager: self.clone(),
                armed: true,
            },
        ))
    }

    /// 关闭麦克风、断开远控会话或进程退出时幂等还原用户原始物理麦克风，返回是否真实执行了还原。
    pub fn restore_original_microphone(&self) -> Result<bool, InfraError> {
        let record = {
            let mem = self.lock_memory()?.clone();
            match mem {
                Some(s) => Some(s),
                None => load_audio_state(&self.state_path)?,
            }
        };
        let Some(saved) = record else {
            return Ok(false);
        };

        let endpoints = self.backend.list_active_capture_endpoints()?;
        self.restore_from_record(&saved, &endpoints)?;

        *self.lock_memory()? = None;
        remove_audio_state(&self.state_path)?;
        Ok(true)
    }

    fn restore_from_record(
        &self,
        saved: &PersistedAudioEndpointState,
        active_endpoints: &[CaptureEndpointInfo],
    ) -> Result<(), InfraError> {
        let is_online = |id: &str| {
            active_endpoints
                .iter()
                .any(|ep| ep.id.eq_ignore_ascii_case(id))
        };
        let fallback_physical: Option<String> = active_endpoints
            .iter()
            .find(|ep| !ep.is_virtual_mic)
            .map(|ep| ep.id.clone());

        let resolve_target = |orig: Option<&str>| -> Option<String> {
            orig.filter(|id| is_online(id))
                .map(str::to_owned)
                .or_else(|| fallback_physical.clone())
        };

        let mut failures = Vec::new();
        if let Some(console_target) = resolve_target(saved.original_console_id.as_deref())
            && let Err(err) =
                self.backend
                    .set_default_capture_endpoint(&console_target, true, false, false)
        {
            failures.push(format!("Restoring eConsole failed: {err}"));
        }
        if let Some(comm_target) = resolve_target(saved.original_communications_id.as_deref())
            && let Err(err) =
                self.backend
                    .set_default_capture_endpoint(&comm_target, false, true, false)
        {
            failures.push(format!("Restoring eCommunications failed: {err}"));
        }
        if let Some(mm_target) = resolve_target(saved.original_multimedia_id.as_deref())
            && let Err(err) = self
                .backend
                .set_default_capture_endpoint(&mm_target, false, false, true)
        {
            failures.push(format!("Restoring eMultimedia failed: {err}"));
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_audio_endpoint",
                reason: failures.join("; "),
            })
        }
    }

    fn lock_memory(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<PersistedAudioEndpointState>>, InfraError> {
        self.memory_state
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "audio_endpoint_lock",
                reason: "The virtual microphone state lock is poisoned".to_owned(),
            })
    }
}

/// 虚拟麦克风会话级 RAII 守卫：Drop 时自动还原用户物理默认麦克风。
pub struct VirtualMicRouteGuard {
    manager: WindowsAudioEndpointManager,
    armed: bool,
}

impl VirtualMicRouteGuard {
    /// 显式还原并释放守卫。
    pub fn release(mut self) -> Result<bool, InfraError> {
        self.armed = false;
        self.manager.restore_original_microphone()
    }
}

impl AudioEndpointPort for WindowsAudioEndpointManager {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        let raw = self.backend.list_active_render_endpoints()?;
        Ok(deduplicate_audio_device_briefs(raw))
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        let defaults = self
            .backend
            .get_default_capture_snapshot()
            .unwrap_or_default();
        let endpoints = self.backend.list_active_capture_endpoints()?;
        let mapped = endpoints
            .into_iter()
            .map(|ep| {
                let is_default = defaults
                    .console_id
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&ep.id));
                AudioDeviceBrief {
                    id: ep.id,
                    name: ep.friendly_name,
                    is_default,
                    is_virtual: ep.is_virtual_mic,
                }
            })
            .collect();
        Ok(deduplicate_audio_device_briefs(mapped))
    }

    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        match self.switch_to_virtual_microphone(preferred_device_id) {
            Ok(ep) => Ok(Some(AudioDeviceBrief {
                id: ep.id,
                name: ep.friendly_name,
                is_default: true,
                is_virtual: ep.is_virtual_mic,
            })),
            Err(InfraError::Unsupported {
                feature: "virtual_mic_missing" | "virtual_mic_default_switch",
                ..
            }) => Ok(None),
            Err(other) => Err(AppError::from(other)),
        }
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        Ok(self.restore_original_microphone()?)
    }

    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        Ok(self.recover_on_cold_start()?)
    }
}

impl Drop for VirtualMicRouteGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.manager.restore_original_microphone();
        }
    }
}

/// 便捷冷启动自检函数：供组合根启动瞬间传入 `config_root` 兜底恢复上次崩溃残留的默认麦克风状态。
pub fn recover_audio_endpoint_on_startup(config_root: &Path) -> Result<bool, InfraError> {
    let mgr = WindowsAudioEndpointManager::new(audio_endpoint_state_path(config_root));
    mgr.recover_on_cold_start()
}

/// 只读枚举当前 Windows 主机全部严格同家族成对可用的虚拟麦克风渲染+录音端点（非 Windows 返回空列表）。
pub fn enumerate_paired_virtual_mics() -> Vec<PairedVirtualMicRoute> {
    let backend = WindowsPolicyConfigBackend;
    let Ok(raw_renders) = backend.list_active_render_endpoints() else {
        return Vec::new();
    };
    let Ok(raw_captures) = backend.list_active_capture_endpoints() else {
        return Vec::new();
    };
    let renders = deduplicate_audio_device_briefs(raw_renders);
    let captures = deduplicate_audio_device_briefs(
        raw_captures
            .into_iter()
            .map(|ep| AudioDeviceBrief {
                id: ep.id,
                name: ep.friendly_name,
                is_default: false,
                is_virtual: ep.is_virtual_mic,
            })
            .collect(),
    );
    enumerate_paired_virtual_mic_devices(&renders, &captures)
}

/// 只读探测当前 Windows 主机是否存在严格同家族成对可用的虚拟麦克风渲染+录音端点（非 Windows 返回 `None`）。
pub fn probe_paired_virtual_mic(preferred: Option<&str>) -> Option<PairedVirtualMicRoute> {
    let backend = WindowsPolicyConfigBackend;
    let renders = deduplicate_audio_device_briefs(backend.list_active_render_endpoints().ok()?);
    let captures = deduplicate_audio_device_briefs(
        backend
            .list_active_capture_endpoints()
            .ok()?
            .into_iter()
            .map(|ep| AudioDeviceBrief {
                id: ep.id,
                name: ep.friendly_name,
                is_default: false,
                is_virtual: ep.is_virtual_mic,
            })
            .collect(),
    );
    resolve_paired_virtual_mic_devices(&renders, &captures, preferred)
}

/// 只读探测当前 Windows 主机是否存在严格成对可用的虚拟麦克风端点，供能力上报与驱动健康卡片共用。
pub fn has_paired_virtual_mic_endpoint() -> bool {
    probe_paired_virtual_mic(None).is_some()
}
