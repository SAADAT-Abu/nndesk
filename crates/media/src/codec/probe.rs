//! 启动期硬件编解码能力探测与打分：扫描原生 NVENC、Windows Media Foundation Hardware MFT（NVENC / AMF / QSV）、
//! macOS VideoToolbox 及 OpenH264 软编解兜底，输出有序候选列表及协议 v3 握手用的 `CodecCapabilities`。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_domain::VideoCodecKind;
use nndesk_protocol::CodecCapabilities;
use serde::{Deserialize, Serialize};

#[cfg(windows)]
use crate::codec::probe_admission::{
    AdmittedMfEncoderInfo, admit_validated_hardware_encoders_dedup,
};
use crate::codec::{
    hw_guard::{
        is_hardware_codec_allowed, is_hardware_codec_disabled_by_cli,
        is_hardware_codec_disabled_by_env, is_hardware_codec_driver_fault_tripped,
        is_hardware_codec_user_enabled, platform_supports_hardware_codecs,
    },
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
};

/// 编解码实现后端标识，供工厂择优选择并在 HUD 中如实展示硬件加速来源。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CodecBackendKind {
    NvencNative,
    VideoToolbox,
    MfNvenc,
    LinuxNvencNative,
    D3d11vaNative,
    LinuxVaapi,
    MfAmf,
    MfQsv,
    MfGenericHardware,
    OpenH264Software,
}

impl CodecBackendKind {
    /// 判断该后端是否属于 GPU 硬件加速路径。
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::OpenH264Software)
    }

    /// 返回固定优先级分值（原生 NVENC > VideoToolbox > MF/Linux NVENC > 原生 D3D11VA > Linux VA-API / AMD AMF > Intel QSV > 通用硬件 MFT > 软编解）。
    pub const fn priority_score(self) -> u16 {
        match self {
            Self::NvencNative => 1100,
            Self::VideoToolbox => 1050,
            Self::MfNvenc => 1000,
            Self::LinuxNvencNative => 1000,
            Self::D3d11vaNative => 950,
            Self::LinuxVaapi => 900,
            Self::MfAmf => 900,
            Self::MfQsv => 850,
            Self::MfGenericHardware => 700,
            Self::OpenH264Software => 200,
        }
    }
}

/// 单个被探测到的编解码器条目。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecDescriptor {
    pub codec: VideoCodecKind,
    pub backend: CodecBackendKind,
    pub friendly_name: String,
    pub is_hardware: bool,
    pub score: u16,
}

/// 隔离探针已预实测的高保真格式能力缓存，避免父进程调用 `host_capabilities()`/`viewer_capabilities()`
/// 时在主进程内二次激活 MFT 或创建 D3D11 视频设备触发显卡驱动崩溃。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreprobedFormatSupport {
    pub host_hdr10: bool,
    pub host_yuv444: bool,
    pub viewer_hdr10: bool,
    pub viewer_yuv444: bool,
}

/// 本机编解码能力探测报告，同时覆盖编码器与解码器清单以及协商能力摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecProbeReport {
    pub encoders: Vec<CodecDescriptor>,
    pub decoders: Vec<CodecDescriptor>,
    pub capabilities: CodecCapabilities,
    #[serde(default)]
    pub preprobed_format_support: Option<PreprobedFormatSupport>,
}

impl CodecProbeReport {
    /// 返回指定视频标准下得分最高的编码器候选。
    pub fn best_encoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.encoders.iter().find(|entry| entry.codec == codec)
    }

    /// 返回指定视频标准下得分最高的解码器候选。
    pub fn best_decoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.decoders.iter().find(|entry| entry.codec == codec)
    }

    /// 判断本机是否具备任意硬件视频编码器。
    pub fn has_hardware_encoder(&self) -> bool {
        self.encoders.iter().any(|entry| entry.is_hardware)
    }

    /// 判断本机是否具备任意硬件视频解码器。
    pub fn has_hardware_decoder(&self) -> bool {
        self.decoders.iter().any(|entry| entry.is_hardware)
    }

    /// 返回作为被控端（编码侧）对外声明的协议能力清单，如实反映 NVENC / QSV / AMF 的 4:4:4 与 10-bit HDR10
    /// 真实硬件能力、互斥约束、真 Opus 支持及本机可用音频输出/输入设备列表。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.host_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// 供合成报告测试显式模拟目标平台；公开生产入口始终使用当前编译目标能力。
    #[doc(hidden)]
    pub fn host_capabilities_for_platform(&self, platform_supported: bool) -> CodecCapabilities {
        let mut caps = build_role_capabilities(&self.encoders);
        let can_capture_audio = crate::audio::has_audio_capture_endpoint();
        caps.supports_opus_audio = can_capture_audio;
        caps.supports_true_opus = can_capture_audio;
        caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
        caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();

        // 用户关闭/守护熔断硬件编解码必须覆盖预探测缓存，只保留真实软件描述，
        // 否则历史预探测报告会继续宣告 HEVC 或 HDR/4:4:4 等硬件专属能力。
        if !is_hardware_codec_allowed() || !platform_supported {
            let software: Vec<CodecDescriptor> = self
                .encoders
                .iter()
                .filter(|entry| !entry.is_hardware)
                .cloned()
                .collect();
            let mut sw_caps = build_role_capabilities(&software);
            sw_caps.supports_opus_audio = can_capture_audio;
            sw_caps.supports_true_opus = can_capture_audio;
            sw_caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
            sw_caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();
            sw_caps.yuv444_hdr_mutually_exclusive = true;
            return sw_caps;
        }

        let hevc_hw_encoder = self
            .encoders
            .iter()
            .any(|entry| entry.codec == VideoCodecKind::Hevc && entry.is_hardware);
        if let Some(pre) = self.preprobed_format_support {
            // 预探测高级格式仅对真实存在的硬件 HEVC 编码器生效，
            // H.264 4:4:4 或历史缓存均不得提升 HEVC HDR/4:4:4 能力。
            caps.supports_hdr10 |= pre.host_hdr10 && hevc_hw_encoder;
            caps.supports_yuv444 |= pre.host_yuv444 && hevc_hw_encoder;
            #[cfg(target_os = "macos")]
            if self
                .encoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::VideoToolbox)
            {
                caps.max_width = caps.max_width.max(5120);
                caps.max_height = caps.max_height.max(2880);
            }
            caps.yuv444_hdr_mutually_exclusive = true;
            return caps;
        }

        #[cfg(windows)]
        {
            let nv_caps = if self
                .encoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::NvencNative)
            {
                crate::codec::win_nvenc_native::probe_native_nvenc_capabilities()
            } else {
                None
            };
            let hevc_encoder_advertised = self
                .best_encoder(VideoCodecKind::Hevc)
                .is_some_and(|best| best.is_hardware);
            if hevc_encoder_advertised && let Some(nv) = nv_caps {
                // 高级色彩能力仅由已确认可用的 HEVC 编码后端声明，H.264 4:4:4 不提升 HEVC 能力。
                caps.supports_yuv444 |= nv.hevc_yuv444;
                caps.supports_hdr10 |= nv.hevc_10bit;
            }
            // 双卡环境下若原生 NVENC 已是对应格式首选硬件编码器，不再额外激活低优先级核显 MFT（如 AMD 核显），
            // 既避免核显能力误混入主独显声明，也彻底消除闲置核显老驱动拖崩主独显路径的隐患。
            let best_hevc = self.best_encoder(VideoCodecKind::Hevc);
            let hevc_uses_mf = best_hevc.is_some_and(|best| {
                best.is_hardware && best.backend != CodecBackendKind::NvencNative
            });
            if hevc_uses_mf {
                // 将格式证据绑定到实际准入的 MF 后端，避免多 GPU 主机把另一块显卡的 HDR/4:4:4 能力混入声明。
                let mf_hevc =
                    crate::codec::win_mf_probe::probe_hardware_encoder_format_support_for_backend(
                        VideoCodecKind::Hevc,
                        best_hevc.map(|best| best.backend),
                    );
                caps.supports_hdr10 |= mf_hevc.supports_p010;
                caps.supports_yuv444 |= mf_hevc.supports_ayuv;
            }
        }
        #[cfg(target_os = "macos")]
        {
            // macOS ScreenCaptureKit 当前为 8-bit SDR 采集路径，在端到端 10-bit P010 + BT.2020-PQ 色调映射闭环前
            // 诚实保持 `supports_hdr10 = false`，避免将 8-bit BT.709 帧错误标为 BT.2020-PQ 导致严重发灰偏色。
            if self
                .encoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::VideoToolbox)
            {
                caps.max_width = caps.max_width.max(5120);
                caps.max_height = caps.max_height.max(2880);
                let vt = crate::codec::mac_vt_ffi::probe_macos_vt_codecs();
                caps.supports_yuv444 |= vt.hevc_444_encoder;
            }
        }
        // D3D11 / VideoToolbox 硬件管线在 8-bit AYUV (4:4:4) 与 10-bit P010 (HDR10) 表面格式间严格互斥。
        caps.yuv444_hdr_mutually_exclusive = true;
        caps
    }

    /// 返回作为主控端（解码侧）对外声明的协议能力清单，仅包含本机真实可解码的视频格式（含 D3D11VA P010 / AYUV 实测）
    /// 与真 Opus 音频播放能力。
    pub fn viewer_capabilities(&self) -> CodecCapabilities {
        self.viewer_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// 解码侧与编码侧使用相同的显式平台注入约束，避免测试替身绕过真实公开入口。
    #[doc(hidden)]
    pub fn viewer_capabilities_for_platform(&self, platform_supported: bool) -> CodecCapabilities {
        let mut caps = build_role_capabilities(&self.decoders);
        caps.prefers_constrained_baseline =
            best_h264_decoder_requires_constrained_baseline(&self.decoders);
        let can_play_audio = crate::audio::has_audio_playback_endpoint();
        caps.supports_opus_audio = can_play_audio;
        caps.supports_true_opus = can_play_audio;
        caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
        caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();

        if !is_hardware_codec_allowed() || !platform_supported {
            let software: Vec<CodecDescriptor> = self
                .decoders
                .iter()
                .filter(|entry| !entry.is_hardware)
                .cloned()
                .collect();
            let mut sw_caps = build_role_capabilities(&software);
            sw_caps.prefers_constrained_baseline =
                best_h264_decoder_requires_constrained_baseline(&software);
            sw_caps.supports_opus_audio = can_play_audio;
            sw_caps.supports_true_opus = can_play_audio;
            sw_caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
            sw_caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();
            sw_caps.yuv444_hdr_mutually_exclusive = true;
            return sw_caps;
        }

        let hevc_hw_decoder = self
            .decoders
            .iter()
            .any(|entry| entry.codec == VideoCodecKind::Hevc && entry.is_hardware);
        if let Some(pre) = self.preprobed_format_support {
            caps.supports_hdr10 |= pre.viewer_hdr10 && hevc_hw_decoder;
            caps.supports_yuv444 |= pre.viewer_yuv444 && hevc_hw_decoder;
            #[cfg(target_os = "macos")]
            if self
                .decoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::VideoToolbox)
            {
                caps.max_width = caps.max_width.max(5120);
                caps.max_height = caps.max_height.max(2880);
            }
            caps.yuv444_hdr_mutually_exclusive = true;
            return caps;
        }

        #[cfg(windows)]
        {
            if self
                .decoders
                .iter()
                .any(|entry| entry.is_hardware && entry.codec == VideoCodecKind::Hevc)
            {
                let hevc_dec = crate::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                    VideoCodecKind::Hevc,
                );
                caps.supports_hdr10 |= hevc_dec.supports_p010;
                caps.supports_yuv444 |= hevc_dec.supports_ayuv;
            }
        }
        #[cfg(target_os = "macos")]
        {
            // 与编码侧保持一致：解码侧当前未做 PQ -> SDR 色调映射，不提前宣告 HDR10；同时放开至 5K 覆盖 16" MBP 与 Studio Display。
            if self
                .decoders
                .iter()
                .any(|entry| entry.backend == CodecBackendKind::VideoToolbox)
            {
                caps.max_width = caps.max_width.max(5120);
                caps.max_height = caps.max_height.max(2880);
                let vt = crate::codec::mac_vt_ffi::probe_macos_vt_codecs();
                caps.supports_yuv444 |= vt.hevc_444_decoder;
            }
        }
        caps.yuv444_hdr_mutually_exclusive = true;
        caps
    }
}

/// 构造纯 OpenH264 软件编解码兜底报告（零显卡驱动/D3D11/MFT 触碰，仍保留真实本机音频能力）。
pub fn software_only_codec_probe_report() -> CodecProbeReport {
    let encoders = vec![CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    }];
    let decoders = vec![CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Decoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    }];
    let mut capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    let can_cap = crate::audio::has_audio_capture_endpoint();
    let can_play = crate::audio::has_audio_playback_endpoint();
    capabilities.supports_opus_audio = can_cap && can_play;
    capabilities.supports_true_opus = can_cap && can_play;
    capabilities.audio_output_devices = crate::audio::enumerate_audio_output_devices();
    capabilities.audio_input_devices = crate::audio::enumerate_audio_input_devices();
    CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: Some(PreprobedFormatSupport::default()),
    }
}

/// 仅保留通过真实基线编码器准入验证的硬件描述，避免“仅注册可枚举但无法激活/配置”的 MFT 被宣告。
/// 非硬件描述（OpenH264 软兜底）始终保留，验证结果按编码标准在本次调用内只缓存一次。
pub fn admit_validated_hardware_encoders(
    descriptors: Vec<CodecDescriptor>,
    mut validate: impl FnMut(VideoCodecKind) -> bool,
) -> Vec<CodecDescriptor> {
    let mut hevc_ok: Option<bool> = None;
    let mut h264_ok: Option<bool> = None;
    descriptors
        .into_iter()
        .filter(|descriptor| {
            if !descriptor.is_hardware {
                return true;
            }
            match descriptor.codec {
                VideoCodecKind::Hevc => {
                    *hevc_ok.get_or_insert_with(|| validate(VideoCodecKind::Hevc))
                }
                VideoCodecKind::H264 => {
                    *h264_ok.get_or_insert_with(|| validate(VideoCodecKind::H264))
                }
                VideoCodecKind::Av1 => false,
            }
        })
        .collect()
}

/// 按后端验证描述真实性（已由 `probe_admission` 去重调用，仅保留供旧路径或独立验证复用）。
#[cfg(all(feature = "desktop", windows))]
fn baseline_admission_encoder_config() -> nndesk_application::ports::media::EncoderConfig {
    nndesk_application::ports::media::EncoderConfig {
        width: 1280,
        height: 720,
        target_fps: 30,
        bitrate_kbps: 2_000,
        chroma: nndesk_domain::ChromaSubsampling::Yuv420,
        color_depth: nndesk_domain::ColorDepth::Bit8,
        intra_refresh: false,
    }
}

/// 使用真实 1280×720 基线配置验证原生 NVENC 编码器能否激活并匹配目标编码标准。
#[cfg(all(feature = "desktop", windows))]
fn validate_native_nvenc_baseline_for(codec: VideoCodecKind) -> bool {
    let started = Instant::now();
    let result = match crate::codec::win_nvenc_native::NvencNativeEncoder::new(
        codec,
        baseline_admission_encoder_config(),
    ) {
        Ok(encoder) => {
            let valid = nndesk_application::ports::media::VideoEncoder::is_hardware(&encoder)
                && nndesk_application::ports::media::VideoEncoder::kind(&encoder) == codec;
            drop(encoder);
            valid
        }
        Err(_) => false,
    };
    tracing::debug!(
        ?codec,
        elapsed_ms = started.elapsed().as_millis() as u64,
        admitted = result,
        "原生 NVENC 基线准入完成"
    );
    result
}

/// 每个编码标准最多构造一次 `MfHardwareEncoder` 并返回真实胜出后端与友好名，
/// 立即释放编码器以触发 MFT 排空，再进入下一编码标准，避免重复激活与重复排空开销。
#[cfg(all(feature = "desktop", windows))]
fn probe_mf_hardware_baseline_for(codec: VideoCodecKind) -> Option<AdmittedMfEncoderInfo> {
    let started = Instant::now();
    let result = match crate::codec::win_mf_enc::MfHardwareEncoder::new(
        codec,
        baseline_admission_encoder_config(),
    ) {
        Ok(encoder) => {
            let valid = nndesk_application::ports::media::VideoEncoder::is_hardware(&encoder)
                && nndesk_application::ports::media::VideoEncoder::kind(&encoder) == codec;
            let info = valid
                .then(|| AdmittedMfEncoderInfo::new(encoder.backend(), encoder.friendly_name()));
            drop(encoder);
            info
        }
        Err(_) => None,
    };
    tracing::debug!(
        ?codec,
        backend = ?result.as_ref().map(|info| info.backend),
        elapsed_ms = started.elapsed().as_millis() as u64,
        admitted = result.is_some(),
        "MF 硬件编码器基线准入完成"
    );
    result
}

/// 执行本机硬件与软件编解码能力探测，并按优先级降序生成 `CodecProbeReport`。
/// 当全局硬件编解码护盾处于禁用或驱动异常熔断态时，立即 0ms 返回纯软件编解码报告，绝不触碰显卡驱动。
pub fn probe_local_codecs() -> CodecProbeReport {
    if !is_hardware_codec_allowed() || !platform_supports_hardware_codecs() {
        let report = software_only_codec_probe_report();
        update_admitted_native_nvenc_codecs_from_report(&report);
        return report;
    }
    probe_local_codecs_with_stages(|_| {})
}

/// 恢复探测用的无副作用进程内入口：忽略旧的临时 ProbeUnavailable，但尊重平台、环境、CLI、用户和驱动熔断。
pub fn probe_local_codecs_unpublished() -> CodecProbeReport {
    if !platform_supports_hardware_codecs()
        || is_hardware_codec_disabled_by_env()
        || is_hardware_codec_disabled_by_cli()
        || !is_hardware_codec_user_enabled()
        || is_hardware_codec_driver_fault_tripped()
    {
        return software_only_codec_probe_report();
    }
    probe_local_codecs_with_stages_unpublished(|_| {})
}

/// 带阶段上报的既有探测入口，保持原有 NVENC 发布语义。
pub(crate) fn probe_local_codecs_with_stages(on_stage: impl FnMut(&str)) -> CodecProbeReport {
    probe_local_codecs_with_stages_impl(on_stage, true)
}

/// 不发布 NVENC 的进程内探测，供代次门控调用方延后提交。
pub(crate) fn probe_local_codecs_with_stages_unpublished(
    on_stage: impl FnMut(&str),
) -> CodecProbeReport {
    probe_local_codecs_with_stages_impl(on_stage, false)
}

/// 带阶段上报回调的底层硬件编解码探测实现，供隔离探针子进程精确定位任意原生驱动崩溃阶段。
fn probe_local_codecs_with_stages_impl(
    mut on_stage: impl FnMut(&str),
    publish_admission: bool,
) -> CodecProbeReport {
    // 平台能力在进入任何后端前再次fail-closed，防止直接子进程入口或未来调用方绕过外层门控。
    if !platform_supports_hardware_codecs() {
        let report = software_only_codec_probe_report();
        if publish_admission {
            update_admitted_native_nvenc_codecs_from_report(&report);
        }
        return report;
    }
    let probe_started = Instant::now();
    let mut last_stage_at = probe_started;
    let mut mark_stage = |stage: &str| {
        let now = Instant::now();
        tracing::debug!(
            stage,
            phase_ms = now.duration_since(last_stage_at).as_millis() as u64,
            total_ms = now.duration_since(probe_started).as_millis() as u64,
            "硬件编解码探测阶段开始"
        );
        last_stage_at = now;
        on_stage(stage);
    };

    let mut encoders = Vec::new();
    let mut decoders = Vec::new();

    #[cfg(windows)]
    {
        mark_stage("nvenc_native");
        if let Some(nv_caps) = crate::codec::win_nvenc_native::probe_native_nvenc_capabilities() {
            if nv_caps.supports_hevc {
                encoders.push(CodecDescriptor {
                    codec: VideoCodecKind::Hevc,
                    backend: CodecBackendKind::NvencNative,
                    friendly_name: "NVIDIA Native NVENC HEVC (D3D11)".to_owned(),
                    is_hardware: true,
                    score: CodecBackendKind::NvencNative.priority_score(),
                });
            }
            if nv_caps.supports_h264 {
                encoders.push(CodecDescriptor {
                    codec: VideoCodecKind::H264,
                    backend: CodecBackendKind::NvencNative,
                    friendly_name: "NVIDIA Native NVENC H.264 (D3D11)".to_owned(),
                    is_hardware: true,
                    score: CodecBackendKind::NvencNative.priority_score(),
                });
            }
        }
        mark_stage("mf_enumerate");
        if let Ok((hw_enc, hw_dec)) = crate::codec::win_mf_common::enumerate_hardware_mfts() {
            encoders.extend(hw_enc);
            decoders.extend(hw_dec);
        }
        mark_stage("hardware_encoder_admission");
        // 按编码标准去重准入：原生 NVENC 与 MF 各自最多激活一次，避免同编码标准重复构造与排空。
        encoders = admit_validated_hardware_encoders_dedup(
            encoders,
            validate_native_nvenc_baseline_for,
            probe_mf_hardware_baseline_for,
        );
        mark_stage("d3d11va_hevc_probe");
        let d3d_hevc = crate::codec::win_d3d11va_hevc::probe_d3d11va_hevc_support();
        if d3d_hevc.main_nv12 || d3d_hevc.main_444_ayuv {
            decoders.push(CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::D3d11vaNative,
                friendly_name: if d3d_hevc.main_444_ayuv {
                    "Windows Native D3D11VA HEVC Hardware Decoder (Main + 4:4:4 RExt)".to_owned()
                } else {
                    "Windows Native D3D11VA HEVC Hardware Decoder (Main)".to_owned()
                },
                is_hardware: true,
                score: CodecBackendKind::D3d11vaNative.priority_score(),
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        mark_stage("macos_videotoolbox");
        let vt = crate::codec::mac_vt_ffi::probe_macos_vt_codecs();
        let vt_score = CodecBackendKind::VideoToolbox.priority_score();
        if vt.hevc_encoder {
            encoders.push(CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox HEVC Hardware Encoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.h264_encoder {
            encoders.push(CodecDescriptor {
                codec: VideoCodecKind::H264,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox H.264 Hardware Encoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.hevc_decoder {
            decoders.push(CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox HEVC Hardware Decoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
        if vt.h264_decoder {
            decoders.push(CodecDescriptor {
                codec: VideoCodecKind::H264,
                backend: CodecBackendKind::VideoToolbox,
                friendly_name: "Apple VideoToolbox H.264 Hardware Decoder".to_owned(),
                is_hardware: true,
                score: vt_score,
            });
        }
    }

    // Linux 暂未实现 VA-API/NVENC/NVDEC 后端；不在此执行动态库或 DRM 扫描，
    // 由平台门控直接返回 OpenH264 软件报告，避免把「平台不支持」误报为硬件检测失败。

    encoders.push(CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    });
    decoders.push(CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Decoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    });

    encoders.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });
    decoders.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
    });

    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    let mut report = CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: None,
    };
    mark_stage("host_encoder_format_probe");
    let host_caps = report.host_capabilities();
    mark_stage("viewer_decoder_format_probe");
    let viewer_caps = report.viewer_capabilities();
    report.preprobed_format_support = Some(PreprobedFormatSupport {
        host_hdr10: host_caps.supports_hdr10,
        host_yuv444: host_caps.supports_yuv444,
        viewer_hdr10: viewer_caps.supports_hdr10,
        viewer_yuv444: viewer_caps.supports_yuv444,
    });
    report.capabilities.supports_hdr10 = host_caps.supports_hdr10 && viewer_caps.supports_hdr10;
    report.capabilities.supports_yuv444 = host_caps.supports_yuv444 && viewer_caps.supports_yuv444;
    report.capabilities.yuv444_hdr_mutually_exclusive =
        host_caps.yuv444_hdr_mutually_exclusive || viewer_caps.yuv444_hdr_mutually_exclusive;
    report.capabilities.supports_opus_audio =
        host_caps.supports_opus_audio && viewer_caps.supports_opus_audio;
    report.capabilities.supports_true_opus =
        host_caps.supports_true_opus && viewer_caps.supports_true_opus;
    report.capabilities.audio_output_devices = host_caps.audio_output_devices;
    report.capabilities.audio_input_devices = host_caps.audio_input_devices;
    mark_stage("done");
    if publish_admission {
        update_admitted_native_nvenc_codecs_from_report(&report);
    }
    report
}

/// 根据 MFT 友好名称识别硬件厂商并分配优先级后端类型。
pub fn classify_mft_backend(friendly_name: &str) -> CodecBackendKind {
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") || lower.contains("nvdec") {
        CodecBackendKind::MfNvenc
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("amf") {
        CodecBackendKind::MfAmf
    } else if lower.contains("intel") || lower.contains("quicksync") || lower.contains("qsv") {
        CodecBackendKind::MfQsv
    } else {
        CodecBackendKind::MfGenericHardware
    }
}

/// 由编解码探测列表生成双向通用 `CodecCapabilities`：无软兜底的 HEVC 仅在编码与解码**同时可用**时宣告。
pub fn build_capabilities_from_descriptors(
    encoders: &[CodecDescriptor],
    decoders: &[CodecDescriptor],
) -> CodecCapabilities {
    let mut supported_codecs = Vec::new();
    let has_hevc_enc = encoders.iter().any(|e| e.codec == VideoCodecKind::Hevc);
    let has_hevc_dec = decoders.iter().any(|d| d.codec == VideoCodecKind::Hevc);
    if has_hevc_enc && has_hevc_dec {
        supported_codecs.push(VideoCodecKind::Hevc);
    }
    supported_codecs.push(VideoCodecKind::H264);

    let has_hw = encoders.iter().any(|e| e.is_hardware) && decoders.iter().any(|d| d.is_hardware);
    CodecCapabilities {
        supported_codecs,
        supports_yuv444: false,
        supports_hdr10: false,
        yuv444_hdr_mutually_exclusive: true,
        max_width: if has_hw { 3840 } else { 1920 },
        max_height: if has_hw { 2160 } else { 1080 },
        max_fps: if has_hw { 144 } else { 60 },
        supports_virtual_display: false,
        supports_opus_audio: false,
        supports_true_opus: false,
        prefers_constrained_baseline: best_h264_decoder_requires_constrained_baseline(decoders),
        audio_output_devices: Vec::new(),
        audio_input_devices: Vec::new(),
    }
}

/// 判断给定解码器列表中得分最高的 H.264 解码器是否退化为 OpenH264 软件解码。
fn best_h264_decoder_requires_constrained_baseline(decoders: &[CodecDescriptor]) -> bool {
    let best_h264 = decoders
        .iter()
        .filter(|entry| entry.codec == VideoCodecKind::H264)
        .max_by_key(|entry| entry.score);
    match best_h264 {
        Some(desc) => desc.backend == CodecBackendKind::OpenH264Software || !desc.is_hardware,
        None => true,
    }
}

/// 按单一角色（纯编码侧或纯解码侧）的候选列表构造协议能力声明。
fn build_role_capabilities(descriptors: &[CodecDescriptor]) -> CodecCapabilities {
    let mut supported_codecs = Vec::new();
    if descriptors.iter().any(|d| d.codec == VideoCodecKind::Hevc) {
        supported_codecs.push(VideoCodecKind::Hevc);
    }
    supported_codecs.push(VideoCodecKind::H264);
    let has_hw = descriptors.iter().any(|d| d.is_hardware);
    CodecCapabilities {
        supported_codecs,
        supports_yuv444: false,
        supports_hdr10: false,
        yuv444_hdr_mutually_exclusive: true,
        max_width: if has_hw { 3840 } else { 1920 },
        max_height: if has_hw { 2160 } else { 1080 },
        max_fps: if has_hw { 144 } else { 60 },
        supports_virtual_display: false,
        supports_opus_audio: false,
        supports_true_opus: false,
        prefers_constrained_baseline: !has_hw,
        audio_output_devices: Vec::new(),
        audio_input_devices: Vec::new(),
    }
}
