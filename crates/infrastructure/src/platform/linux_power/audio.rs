//! Linux PipeWire/PulseAudio/ALSA 宿主机静音基线与事务控制。
//!
//! @author kongweiguang

#[cfg(target_os = "linux")]
use std::{process::Command, sync::Mutex};

use nndesk_application::AppError;

#[cfg(target_os = "linux")]
use super::linux_dbus::run_command_checked;
use crate::error::InfraError;

/// 解析 `wpctl get-volume @DEFAULT_AUDIO_SINK@` 输出中的 `[MUTED]` 标记（PipeWire WirePlumber）。
pub fn parse_wpctl_muted_output(stdout: &str) -> Option<bool> {
    let trimmed = stdout.trim();
    if !trimmed.starts_with("Volume:") {
        return None;
    }
    Some(trimmed.contains("[MUTED]"))
}

/// 从 `wpctl inspect @DEFAULT_AUDIO_SINK@` 中严格提取数值型对象 ID，供后续按同一 sink 恢复。
/// WirePlumber 版本同时存在 `id 42, type ...` 与 `id: 42` 两种输出，冒号可能出现在后续 type 字段中。
pub fn parse_wpctl_inspect_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim().trim_start_matches('*').trim_start();
        let key_end = trimmed
            .find(|ch: char| ch == ':' || ch.is_whitespace())
            .unwrap_or(trimmed.len());
        if &trimmed[..key_end] != "id" {
            continue;
        }
        let value =
            trimmed[key_end..].trim_start_matches(|ch: char| ch == ':' || ch.is_whitespace());
        let id = value
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .next()
            .unwrap_or_default();
        if !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()) {
            return Some(id.to_owned());
        }
        return None;
    }
    None
}

/// ALSA `amixer sget` 的声道静音基线；混合左右声道必须显式拒绝，不能用单个 bool 覆盖。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlsaMuteBaseline {
    Uniform(bool),
    Mixed,
    Invalid,
}

/// 解析 `amixer sget Master` 中每个 Playback 声道的 `[on]` / `[off]`，不把任意子串当作状态。
pub fn parse_amixer_mute_baseline(stdout: &str) -> AlsaMuteBaseline {
    let mut states = Vec::new();
    for line in stdout.lines() {
        let Some((channel, _)) = line.split_once(": Playback") else {
            continue;
        };
        if channel.trim().is_empty() {
            return AlsaMuteBaseline::Invalid;
        }
        // 每个 Playback 声道都必须恰好提供一个明确状态；缺失状态不能被其他声道的可读值掩盖。
        let mut line_states = Vec::new();
        let mut rest = line;
        while let Some(start) = rest.find('[') {
            let Some(end) = rest[start + 1..].find(']') else {
                return AlsaMuteBaseline::Invalid;
            };
            let end = start + 1 + end;
            match &rest[start + 1..end] {
                "on" => line_states.push(false),
                "off" => line_states.push(true),
                _ => {}
            }
            rest = &rest[end + 1..];
        }
        if line_states.len() != 1 {
            return AlsaMuteBaseline::Invalid;
        }
        states.push(line_states[0]);
    }
    let Some(first) = states.first().copied() else {
        return AlsaMuteBaseline::Invalid;
    };
    if states.iter().all(|state| *state == first) {
        AlsaMuteBaseline::Uniform(first)
    } else {
        AlsaMuteBaseline::Mixed
    }
}

/// 解析 `pactl get-sink-mute @DEFAULT_SINK@` 输出中的静音状态（PulseAudio / PipeWire-Pulse）。
pub fn parse_pactl_muted_output(stdout: &str) -> Option<bool> {
    for line in stdout.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("mute") {
            continue;
        }
        return match value.trim().to_ascii_lowercase().as_str() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        };
    }
    None
}

/// Linux 默认输出静音使用的命令行后端。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxAudioBackend {
    Wpctl,
    Pactl,
    Amixer,
}

/// 首次接管前记录的 Linux 音频基线：保存后端、目标 sink 标识与精确解析的原静音态，
/// 恢复时按同一后端与 sink 写回，不依赖之后可能变化的默认设备。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxAudioBaseline {
    pub backend: LinuxAudioBackend,
    pub sink: String,
    pub original_muted: bool,
}

/// 追踪 Linux 宿主机外放静音接管前的原始状态，供 `Drop` 时自动还原。
#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxMuteState {
    baseline: Option<LinuxAudioBaseline>,
    active: bool,
    /// 命令可能已部分生效；失败后必须保留基线并允许重试，不能按旧 active 状态短路。
    recovery_pending: bool,
}

/// 将 Linux 音频基线、命令行事务与 Drop 恢复封装为独立控制器，避免电源适配器堆叠音频职责。
#[derive(Default)]
pub(super) struct AudioMuteController {
    #[cfg(target_os = "linux")]
    state: Mutex<LinuxMuteState>,
}

impl AudioMuteController {
    /// 先只读捕获完整基线并保存，再写同一后端/sink；任何失败都保留挂起恢复责任。
    pub(super) fn set_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            if muted && state.active && !state.recovery_pending {
                return Ok(());
            }
            if !muted && !state.active && !state.recovery_pending {
                return Ok(());
            }
            let previous_active = state.active;
            if state.baseline.is_none() {
                if !muted {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "Linux 音频恢复基线缺失，无法安全取消静音".to_owned(),
                    }));
                }
                let baseline = capture_default_sink_baseline().map_err(AppError::from)?;
                state.baseline = Some(baseline);
            }
            let baseline = state.baseline.clone().ok_or_else(|| {
                AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "Linux 音频基线缺失，无法安全重试".to_owned(),
                })
            })?;
            match set_sink_muted(&baseline.backend, &baseline.sink, muted) {
                Ok(()) => {
                    state.active = muted;
                    state.recovery_pending = false;
                    if !muted && !baseline.original_muted {
                        state.baseline = None;
                    }
                    Ok(())
                }
                Err(err) => {
                    state.active = muted || previous_active;
                    state.recovery_pending = true;
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "当前非 Linux 平台，无法控制 PulseAudio/PipeWire 默认输出静音".to_owned(),
            }))
        }
    }

    /// 按保存身份恢复基线；失败保留快照并标记挂起恢复供重试。
    pub(super) fn restore(&self) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            // 与 set_muted/discard 共用同一把状态锁，恢复期间的并发切换不能覆盖基线。
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            let Some(baseline) = state.baseline.clone() else {
                if state.recovery_pending {
                    return Err(AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "Linux 音频恢复基线缺失，无法完成挂起恢复".to_owned(),
                    }));
                }
                return Ok(());
            };
            match set_sink_muted(&baseline.backend, &baseline.sink, baseline.original_muted) {
                Ok(()) => {
                    state.baseline = None;
                    state.active = false;
                    state.recovery_pending = false;
                    Ok(())
                }
                Err(err) => {
                    state.recovery_pending = true;
                    Err(AppError::from(err))
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(())
        }
    }

    /// 用户选择断开后不恢复时显式释放基线。
    pub(super) fn discard(&self) -> Result<(), AppError> {
        #[cfg(target_os = "linux")]
        {
            let mut state = self.state.lock().map_err(|_| poisoned_error())?;
            state.baseline = None;
            state.active = false;
            state.recovery_pending = false;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
fn poisoned_error() -> AppError {
    AppError::from(InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "Linux 静音状态锁已中毒".to_owned(),
    })
}

impl Drop for AudioMuteController {
    /// 控制器销毁时按保存身份恢复；已 discard 的基线不会反向取消静音。
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Ok(mut state) = self.state.lock()
                && let Some(baseline) = state.baseline.take()
            {
                let _ = set_sink_muted(&baseline.backend, &baseline.sink, baseline.original_muted);
                state.active = false;
                state.recovery_pending = false;
            }
        }
    }
}

/// 只读发现默认输出后端与稳定 sink 基线，优先 `wpctl`、其次 `pactl`、最后 `amixer`。
/// 所有返回 `Ok(None)` 的分支都尚未执行写操作，因此可以干净回退；写入由控制器在基线落盘后单独执行。
#[cfg(target_os = "linux")]
fn capture_default_sink_baseline() -> Result<LinuxAudioBaseline, InfraError> {
    if let Some(baseline) = try_wpctl_baseline()? {
        return Ok(baseline);
    }
    if let Some(baseline) = try_pactl_baseline()? {
        return Ok(baseline);
    }
    try_amixer_baseline()
}

/// 按已记录的精确后端与 sink 标识切换静音目标态，供恢复、解静音与丢弃后的重试使用。
#[cfg(target_os = "linux")]
pub(super) fn set_sink_muted(
    backend: &LinuxAudioBackend,
    sink: &str,
    muted: bool,
) -> Result<(), InfraError> {
    match backend {
        LinuxAudioBackend::Wpctl => run_command_checked(
            "host_audio_mute",
            "wpctl",
            &["set-mute", sink, if muted { "1" } else { "0" }],
        ),
        LinuxAudioBackend::Pactl => run_command_checked(
            "host_audio_mute",
            "pactl",
            &["set-sink-mute", sink, if muted { "1" } else { "0" }],
        ),
        LinuxAudioBackend::Amixer => run_command_checked(
            "host_audio_mute",
            "amixer",
            &["sset", sink, if muted { "mute" } else { "unmute" }],
        ),
    }
}

/// 使用 WirePlumber `wpctl` 先把默认别名解析为数值型对象 ID，再只读获取同一 sink 静音态。
#[cfg(target_os = "linux")]
fn try_wpctl_baseline() -> Result<Option<LinuxAudioBaseline>, InfraError> {
    let inspect = match Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let sink = parse_wpctl_inspect_id(&String::from_utf8_lossy(&inspect.stdout));
    let Some(sink) = sink else {
        return Ok(None);
    };
    let query = match Command::new("wpctl").args(["get-volume", &sink]).output() {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let previous = parse_wpctl_muted_output(&String::from_utf8_lossy(&query.stdout));
    let Some(previous) = previous else {
        return Ok(None);
    };
    Ok(Some(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Wpctl,
        sink,
        original_muted: previous,
    }))
}

/// 使用 PulseAudio / PipeWire-Pulse `pactl` 将默认 sink 解析为稳定名称后只读获取静音态。
#[cfg(target_os = "linux")]
fn try_pactl_baseline() -> Result<Option<LinuxAudioBaseline>, InfraError> {
    let default_sink = match Command::new("pactl").args(["get-default-sink"]).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(_) | Err(_) => return Ok(None),
    };
    if default_sink.is_empty() {
        return Ok(None);
    }
    let query = match Command::new("pactl")
        .args(["get-sink-mute", &default_sink])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(_) | Err(_) => return Ok(None),
    };
    let previous = parse_pactl_muted_output(&String::from_utf8_lossy(&query.stdout));
    let Some(previous) = previous else {
        return Ok(None);
    };
    Ok(Some(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Pactl,
        sink: default_sink,
        original_muted: previous,
    }))
}

/// 最终兜底：使用 ALSA `amixer` 严格解析 `[off]/[on]`，混合或不完整声道基线在写入前拒绝。
#[cfg(target_os = "linux")]
fn try_amixer_baseline() -> Result<LinuxAudioBaseline, InfraError> {
    let sink = "Master";
    let query = Command::new("amixer")
        .args(["sget", sink])
        .output()
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("PipeWire/PulseAudio 与 amixer 均不可用：{err}"),
        })?;
    if !query.status.success() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "amixer 查询默认音频输出失败".to_owned(),
        });
    }
    let output = String::from_utf8_lossy(&query.stdout);
    let previous = match parse_amixer_mute_baseline(&output) {
        AlsaMuteBaseline::Uniform(muted) => muted,
        AlsaMuteBaseline::Mixed => {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "amixer 左右声道静音状态不一致，拒绝用单一开关覆盖混合基线".to_owned(),
            });
        }
        AlsaMuteBaseline::Invalid => {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "amixer 输出未包含完整可解析的 Playback [on]/[off] 声道状态".to_owned(),
            });
        }
    };
    Ok(LinuxAudioBaseline {
        backend: LinuxAudioBackend::Amixer,
        sink: sink.to_owned(),
        original_muted: previous,
    })
}
