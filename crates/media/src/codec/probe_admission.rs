//! 硬件编码器隔离准入去重与进程级原生 NVENC 能力准入快照。
//!
//! 设计原因与约束：
//! - 父进程无法直接读取隔离探针子进程内的静态能力缓存，必须以探针报告为唯一事实源，
//!   在每次权威探测/重测完成后把「哪些编码标准真实准入原生 `NvencNative`」发布到父进程，
//!   避免无 NVENC 硬件的显卡（如 NVIDIA MX 系列独显）被反复唤醒尝试并触发驱动异常；
//! - 在尚未完成任何权威探测前默认放行（`None` 快照），保持单元测试与独立调用方既有行为；
//! - MF 硬件编码器准入按编码标准去重：同一探针内每个编码标准最多构造一次 `MfHardwareEncoder`，
//!   只保留真实胜出后端对应的描述并缓存失败结果，避免重复激活 MFT 与长达数百毫秒的排空开销；
//! - 所有准入判定逻辑均为纯函数或可注入闭包，便于外置 `tests/` 确定性验证。
//!
//! @author kongweiguang

use std::sync::{Mutex, OnceLock};

use nndesk_domain::VideoCodecKind;

use crate::codec::probe::{CodecBackendKind, CodecDescriptor, CodecProbeReport};

/// MF 硬件编码器构造成功后返回的真实后端与友好名称（作为该编码标准唯一胜出 MF 描述）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmittedMfEncoderInfo {
    pub backend: CodecBackendKind,
    pub friendly_name: String,
}

impl AdmittedMfEncoderInfo {
    /// 以实际激活的编码器后端与名称构造准入结果，供测试与探针适配层统一复用。
    pub fn new(backend: CodecBackendKind, friendly_name: impl Into<String>) -> Self {
        Self {
            backend,
            friendly_name: friendly_name.into(),
        }
    }
}

/// 判断某后端是否属于 Media Foundation 硬件编码器家族（用于同编码标准内 MF 候选去重）。
pub fn is_mf_hardware_backend(backend: CodecBackendKind) -> bool {
    matches!(
        backend,
        CodecBackendKind::MfNvenc
            | CodecBackendKind::MfAmf
            | CodecBackendKind::MfQsv
            | CodecBackendKind::MfGenericHardware
    )
}

#[derive(Default)]
struct CodecAdmissionState {
    native_probed: bool,
    native_admitted: bool,
    mf_probed: bool,
    mf_info: Option<AdmittedMfEncoderInfo>,
    mf_admitted_once: bool,
}

/// 按编码标准去重执行硬件编码器基线准入：
/// - 原生 `NvencNative` 与 MF 硬件后端互相独立，同编码标准各自最多探测一次；
/// - MF 只准入与真实构造出的 `(backend, friendly_name)` 匹配的胜出描述，其余同标准 MF 描述剔除；
/// - 失败的 MF 选择结果在同一次探测内缓存，绝不重复构造第二次；
/// - 非硬件描述（OpenH264 软兜底）始终原样保留。
pub fn admit_validated_hardware_encoders_dedup(
    descriptors: Vec<CodecDescriptor>,
    mut probe_native_nvenc: impl FnMut(VideoCodecKind) -> bool,
    mut probe_mf_hardware: impl FnMut(VideoCodecKind) -> Option<AdmittedMfEncoderInfo>,
) -> Vec<CodecDescriptor> {
    let mut states: Vec<(VideoCodecKind, CodecAdmissionState)> = Vec::new();
    let mut admitted = Vec::with_capacity(descriptors.len());

    for mut descriptor in descriptors {
        if !descriptor.is_hardware {
            admitted.push(descriptor);
            continue;
        }
        if descriptor.codec == VideoCodecKind::Av1 {
            continue;
        }
        let state_index = if let Some(index) = states
            .iter()
            .position(|(codec, _)| *codec == descriptor.codec)
        {
            index
        } else {
            states.push((descriptor.codec, CodecAdmissionState::default()));
            states.len() - 1
        };
        let state = &mut states[state_index].1;

        match descriptor.backend {
            CodecBackendKind::NvencNative => {
                if !state.native_probed {
                    state.native_probed = true;
                    state.native_admitted = probe_native_nvenc(descriptor.codec);
                }
                if state.native_admitted {
                    admitted.push(descriptor);
                }
            }
            backend if is_mf_hardware_backend(backend) => {
                if !state.mf_probed {
                    state.mf_probed = true;
                    state.mf_info = probe_mf_hardware(descriptor.codec);
                }
                let Some(info) = state.mf_info.as_ref() else {
                    continue;
                };
                if state.mf_admitted_once || info.backend != backend {
                    continue;
                }
                descriptor.backend = info.backend;
                descriptor.friendly_name = info.friendly_name.clone();
                descriptor.is_hardware = true;
                descriptor.score = info.backend.priority_score();
                state.mf_admitted_once = true;
                admitted.push(descriptor);
            }
            // 其他平台原生硬件后端在各自平台探针流程中处理，此处保持原样避免跨平台回归。
            _ => admitted.push(descriptor),
        }
    }

    admitted
}

/// 父进程原生 NVENC 准入快照：`None` 表示尚未完成权威探测，默认放行以兼容既有调用方。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AdmittedNativeNvencCodecs {
    h264: bool,
    hevc: bool,
    av1: bool,
}

static ADMITTED_NATIVE_NVENC_CODECS: OnceLock<Mutex<Option<AdmittedNativeNvencCodecs>>> =
    OnceLock::new();

/// 访问父进程原生 NVENC 能力准入槽。
fn native_nvenc_admission_slot() -> &'static Mutex<Option<AdmittedNativeNvencCodecs>> {
    ADMITTED_NATIVE_NVENC_CODECS.get_or_init(|| Mutex::new(None))
}

/// 将权威探测报告中的原生 NVENC 准入结果发布到父进程快照：
/// 只有报告 `encoders` 中真实出现且 `is_hardware` 的 `NvencNative` 描述才允许后续创建原生 NVENC。
pub fn update_admitted_native_nvenc_codecs_from_report(report: &CodecProbeReport) {
    let admitted = |codec: VideoCodecKind| {
        report.encoders.iter().any(|entry| {
            entry.codec == codec
                && entry.backend == CodecBackendKind::NvencNative
                && entry.is_hardware
        })
    };
    let snapshot = AdmittedNativeNvencCodecs {
        h264: admitted(VideoCodecKind::H264),
        hevc: admitted(VideoCodecKind::Hevc),
        av1: admitted(VideoCodecKind::Av1),
    };
    *native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
}

/// 重置父进程原生 NVENC 准入快照为「尚未权威探测」默认放行态（仅测试或显式重置使用）。
pub fn clear_admitted_native_nvenc_codecs() {
    *native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
}

/// 判断指定编码标准当前是否允许在父进程尝试构造原生 NVENC 编码器：
/// 尚未进行权威探测时默认返回 `true`；报告发布后严格按报告准入集合裁决。
pub fn is_native_nvenc_admitted_for(codec: VideoCodecKind) -> bool {
    let guard = native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    match *guard {
        None => true,
        Some(snapshot) => match codec {
            VideoCodecKind::H264 => snapshot.h264,
            VideoCodecKind::Hevc => snapshot.hevc,
            VideoCodecKind::Av1 => snapshot.av1,
        },
    }
}

/// 组合判断是否应实际尝试构造原生 NVENC：必须同时满足 DLL 可用与能力准入通过。
pub fn should_attempt_native_nvenc(codec: VideoCodecKind, dll_available: bool) -> bool {
    dll_available && is_native_nvenc_admitted_for(codec)
}

/// 仅在当前编码标准已通过原生 NVENC 能力准入时才执行构造闭包；未准入时返回 `None` 且零副作用调用闭包。
/// 设计原因：为工厂与零拷贝启动路径提供可注入、可测试的统一门控缝，避免重复散落判断条件。
pub fn try_create_native_nvenc_if_admitted<T>(
    codec: VideoCodecKind,
    create: impl FnOnce() -> T,
) -> Option<T> {
    is_native_nvenc_admitted_for(codec).then(create)
}
