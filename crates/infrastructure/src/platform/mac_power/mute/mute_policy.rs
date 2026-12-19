//! macOS 宿主机静音的纯策略模型与事务辅助函数（跨平台可测试，无 CoreAudio FFI）。
//!
//! @author kongweiguang

use crate::error::InfraError;

/// 默认音频输出设备远程静音支持模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostMuteSupportMode {
    /// 设备暴露可读可写的原生 `kAudioDevicePropertyMute`。
    NativeMute,
    /// 设备无原生静音属性，回退到通道或主控 `kAudioDevicePropertyVolumeScalar`。
    VolumeScalarFallback,
    /// 设备未暴露任何可读可写的静音/音量控制，诚实声明不支持。
    #[default]
    Unsupported,
}

impl HostMuteSupportMode {
    /// 判断该模式是否真正支持远程静音。
    pub const fn supports_host_mute(self) -> bool {
        !matches!(self, Self::Unsupported)
    }
}

/// 纯能力判定：原生静音属性优先，其次音量标量回退；二者皆不可用时诚实返回 `Unsupported`。
pub const fn decide_host_mute_support(
    has_native_mute: bool,
    has_volume_scalar: bool,
) -> HostMuteSupportMode {
    if has_native_mute {
        HostMuteSupportMode::NativeMute
    } else if has_volume_scalar {
        HostMuteSupportMode::VolumeScalarFallback
    } else {
        HostMuteSupportMode::Unsupported
    }
}

/// 默认输出设备的只读静音能力探测结果（供能力上报与诊断日志使用）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostMuteProbe {
    pub device_uid: String,
    pub device_name: String,
    pub channel_count: u32,
    pub mode: HostMuteSupportMode,
    pub detail: Option<String>,
}

/// 单个 CoreAudio 控制元素的原始基线值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MacChannelValue {
    Mute(bool),
    VolumeScalar(f32),
}

/// 一次静音接管前捕获的完整设备基线（按稳定 UID 标识设备，绝不依赖之后可能切换的默认设备）。
#[derive(Clone, Debug, PartialEq)]
pub struct MacAudioBaseline {
    pub device_uid: String,
    pub device_name: String,
    pub mode: HostMuteSupportMode,
    /// `(element_id, baseline_value)`，覆盖 StreamConfiguration 枚举出的全部真实输出通道或主控元素。
    pub elements: Vec<(u32, MacChannelValue)>,
}

impl MacAudioBaseline {
    /// 手动取消静音后是否已回到基线态从而可释放恢复快照（原生静音原本就静音时需保留以便断连恢复）。
    pub fn can_clear_after_unmute(&self) -> bool {
        match self.mode {
            HostMuteSupportMode::NativeMute => self
                .elements
                .iter()
                .all(|(_, value)| matches!(value, MacChannelValue::Mute(false))),
            HostMuteSupportMode::VolumeScalarFallback => true,
            HostMuteSupportMode::Unsupported => true,
        }
    }
}

/// 本次 CoreAudio 事务已到达的阶段，供调用方决定失败后是否应重新探测默认设备。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacAudioTransactionStatus {
    pub device_resolved: bool,
    pub write_started: bool,
}

impl MacAudioTransactionStatus {
    /// UID 尚未解析且没有任何写操作时，保存的旧 UID 没有继续重试价值。
    pub const fn should_reprobe_default_device(self) -> bool {
        !self.device_resolved && !self.write_started
    }
}

/// 决定静音切换失败后是否应丢弃旧 UID 并重新探测默认设备。
/// 尚未持有静音时，任何零写入失败都可安全重新探测；已持有静音时仅 UID 解析失败可清理，
/// 读取失败仍保留基线，避免把恢复责任误删。
pub const fn should_reprobe_mac_default_after_set_failure(
    status: MacAudioTransactionStatus,
    previous_active: bool,
) -> bool {
    status.should_reprobe_default_device() || (!status.write_started && !previous_active)
}

/// CoreAudio 恢复身份必须是非空、无控制字符的稳定 UID，空 UID 不能冒充可恢复设备。
pub fn is_valid_core_audio_device_uid(uid: &str) -> bool {
    let trimmed = uid.trim();
    !trimmed.is_empty() && trimmed.len() <= 512 && !trimmed.chars().any(|ch| ch.is_control())
}

/// 构造 StreamConfiguration 解析错误，统一使用系统控制错误分类。
fn stream_configuration_error(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "host_audio_mute",
        reason: reason.into(),
    }
}

/// 按 CoreAudio 实际返回的 `io_size` 读取小端原生整型，绝不读取缓冲区零填充尾部。
fn read_stream_u32(bytes: &[u8], start: usize) -> Result<u32, InfraError> {
    let raw: [u8; 4] = bytes
        .get(start..start.saturating_add(4))
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| stream_configuration_error("CoreAudio StreamConfiguration 缓冲区截断"))?;
    Ok(u32::from_ne_bytes(raw))
}

/// 校验并解析整个 AudioBufferList；`io_size` 是 CoreAudio 第二次调用实际返回的字节数。
/// 每个 buffer 的完整 stride 都必须落在该实际字节 span 内，计数溢出和短回复均明确拒绝。
pub fn parse_stream_configuration_channel_count(
    bytes: &[u8],
    io_size: usize,
    buffer_offset: usize,
    buffer_stride: usize,
) -> Result<u32, InfraError> {
    if io_size < 4 || io_size > bytes.len() || buffer_offset < 4 || buffer_stride < 4 {
        return Err(stream_configuration_error(
            "CoreAudio StreamConfiguration 实际字节范围无效",
        ));
    }
    let valid = &bytes[..io_size];
    let buffer_count = usize::try_from(read_stream_u32(valid, 0)?)
        .map_err(|_| stream_configuration_error("CoreAudio StreamConfiguration 数量溢出"))?;
    let buffers_size = buffer_count
        .checked_mul(buffer_stride)
        .ok_or_else(|| stream_configuration_error("CoreAudio StreamConfiguration 字节数溢出"))?;
    let required_size = buffer_offset
        .checked_add(buffers_size)
        .ok_or_else(|| stream_configuration_error("CoreAudio StreamConfiguration 偏移溢出"))?;
    if required_size > io_size {
        return Err(stream_configuration_error(
            "CoreAudio StreamConfiguration 短回复，拒绝读取零填充尾部",
        ));
    }
    let mut channels = 0u32;
    for index in 0..buffer_count {
        let start = buffer_offset + index * buffer_stride;
        // required_size 已证明完整 stride 可用；此处再次使用有界读取，避免未来布局改动引入越界。
        let count = read_stream_u32(valid, start)?;
        channels = channels
            .checked_add(count)
            .ok_or_else(|| stream_configuration_error("CoreAudio 输出通道总数溢出"))?;
    }
    if channels == 0 {
        return Err(stream_configuration_error(
            "默认音频输出设备没有可用输出通道",
        ));
    }
    Ok(channels)
}

/// 校验目标与事务前快照描述的是同一设备、同一组完整通道，任何不一致都在写入前拒绝。
fn validate_mac_transaction_baselines(
    target: &MacAudioBaseline,
    current: &MacAudioBaseline,
) -> Result<(), InfraError> {
    if target.mode == HostMuteSupportMode::Unsupported
        || current.mode == HostMuteSupportMode::Unsupported
        || target.mode != current.mode
        || target.device_uid != current.device_uid
        || target.elements.is_empty()
        || target.elements.len() != current.elements.len()
        || target
            .elements
            .iter()
            .zip(&current.elements)
            .any(|((target_id, _), (current_id, _))| target_id != current_id)
    {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "macOS 音频事务的目标与事务前通道基线不一致，拒绝写入".to_owned(),
        });
    }
    Ok(())
}

/// 通用通道事务：目标值与事务前当前值分离，任一写失败都回滚到**本次事务前**的值。
pub fn apply_mac_value_transaction(
    target: &MacAudioBaseline,
    current: &MacAudioBaseline,
    mut write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    validate_mac_transaction_baselines(target, current)?;
    let mut applied: Vec<(u32, MacChannelValue)> = Vec::with_capacity(current.elements.len());
    for ((element, target_value), (_, current_value)) in
        target.elements.iter().zip(&current.elements)
    {
        match write(*element, *target_value) {
            Ok(()) => applied.push((*element, *current_value)),
            Err(write_err) => {
                let mut rollback_errors = Vec::new();
                if target_value != current_value
                    && let Err(err) = write(*element, *current_value)
                {
                    rollback_errors.push(format!("element {element}: {err}"));
                }
                for (applied_element, applied_value) in applied.iter().rev() {
                    if let Err(err) = write(*applied_element, *applied_value) {
                        rollback_errors.push(format!("element {applied_element}: {err}"));
                    }
                }
                let reason = if rollback_errors.is_empty() {
                    format!(
                        "设置 macOS 默认输出静音失败（element={element}）：{write_err}（已回滚到事务前状态）"
                    )
                } else {
                    format!(
                        "设置 macOS 默认输出静音失败（element={element}）：{write_err}；回滚部分通道亦失败：{}",
                        rollback_errors.join("；")
                    )
                };
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason,
                });
            }
        }
    }
    Ok(())
}

/// 执行静音/取消静音事务：取消静音的音量目标来自会话基线，失败回滚则来自事务前当前快照。
pub fn apply_mac_mute_transaction(
    restore_baseline: &MacAudioBaseline,
    current_baseline: &MacAudioBaseline,
    muted: bool,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let mut target = restore_baseline.clone();
    for (_, value) in &mut target.elements {
        *value = match (restore_baseline.mode, *value, muted) {
            (HostMuteSupportMode::NativeMute, _, muted) => MacChannelValue::Mute(muted),
            (HostMuteSupportMode::VolumeScalarFallback, _, true) => {
                MacChannelValue::VolumeScalar(0.0)
            }
            (HostMuteSupportMode::VolumeScalarFallback, original, false) => original,
            (HostMuteSupportMode::Unsupported, _, _) => {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "默认输出设备未暴露任何可读可写的静音或音量控制".to_owned(),
                });
            }
        };
    }
    apply_mac_value_transaction(&target, current_baseline, write)
}

/// 兼容旧调用方；新代码应传入独立的会话基线与事务前快照并调用 `apply_mac_mute_transaction`。
pub fn apply_mac_mute_targets(
    baseline: &MacAudioBaseline,
    muted: bool,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    apply_mac_mute_transaction(baseline, baseline, muted, write)
}

/// 断连恢复也使用同一事务前快照回滚，避免部分恢复后留下混合通道状态。
pub fn restore_mac_audio_transaction(
    restore_baseline: &MacAudioBaseline,
    current_baseline: &MacAudioBaseline,
    write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    apply_mac_value_transaction(restore_baseline, current_baseline, write)
}

/// 将完整基线逐元素写回，单元素失败继续尝试其余元素并汇总返回，尽量把设备恢复到原始状态。
/// 这是旧接口兼容实现；生产恢复路径使用 `restore_mac_audio_transaction`。
pub fn restore_mac_audio_baseline(
    baseline: &MacAudioBaseline,
    mut write: impl FnMut(u32, MacChannelValue) -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let mut errors = Vec::new();
    for (element, original) in &baseline.elements {
        if let Err(err) = write(*element, *original) {
            errors.push(format!("element {element}: {err}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("恢复 macOS 输出基线失败：{}", errors.join("；")),
        })
    }
}
