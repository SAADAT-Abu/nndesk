//! Startup hardware codec capability probe and scoring: scans native NVENC, Windows Media
//! Foundation Hardware MFTs (NVENC / AMF / QSV),
//! macOS VideoToolbox and the OpenH264 software encode/decode fallback, producing an ordered
//! candidate list and the `CodecCapabilities` for the protocol v3 handshake.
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

/// Codec implementation backend identifier, for the factory to pick the best and the HUD to show
/// the hardware acceleration source faithfully.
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
    /// Returns whether this backend is a GPU hardware acceleration path.
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::OpenH264Software)
    }

    /// Returns a fixed priority score (native NVENC > VideoToolbox > MF/Linux NVENC > native
    /// D3D11VA > Linux VA-API / AMD AMF > Intel QSV > generic hardware MFT > software).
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

/// A single probed codec entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecDescriptor {
    pub codec: VideoCodecKind,
    pub backend: CodecBackendKind,
    pub friendly_name: String,
    pub is_hardware: bool,
    pub score: u16,
}

/// Cache of high-fidelity format capabilities already tested by the isolated probe, so when the
/// parent process calls `host_capabilities()`/`viewer_capabilities()`
/// it does not activate MFTs again or create D3D11 video devices in the main process and trigger
/// GPU driver crashes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreprobedFormatSupport {
    pub host_hdr10: bool,
    pub host_yuv444: bool,
    pub viewer_hdr10: bool,
    pub viewer_yuv444: bool,
}

/// Local codec capability probe report, covering both the encoder and decoder lists and the
/// negotiated capability summary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecProbeReport {
    pub encoders: Vec<CodecDescriptor>,
    pub decoders: Vec<CodecDescriptor>,
    pub capabilities: CodecCapabilities,
    #[serde(default)]
    pub preprobed_format_support: Option<PreprobedFormatSupport>,
}

impl CodecProbeReport {
    /// Returns the highest scoring encoder candidate for the given video codec.
    pub fn best_encoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.encoders.iter().find(|entry| entry.codec == codec)
    }

    /// Returns the highest scoring decoder candidate for the given video codec.
    pub fn best_decoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.decoders.iter().find(|entry| entry.codec == codec)
    }

    /// Returns whether this machine has any hardware video encoder.
    pub fn has_hardware_encoder(&self) -> bool {
        self.encoders.iter().any(|entry| entry.is_hardware)
    }

    /// Returns whether this machine has any hardware video decoder.
    pub fn has_hardware_decoder(&self) -> bool {
        self.decoders.iter().any(|entry| entry.is_hardware)
    }

    /// Returns the protocol capability list declared as the host (encode side), faithfully
    /// reflecting the real 4:4:4 and 10-bit HDR10 hardware capabilities of NVENC / QSV / AMF,
    /// mutual exclusion constraints, real Opus support and the local available audio output/input
    /// device lists.
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.host_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// Lets composite report tests simulate the target platform explicitly; the public production
    /// entry always uses the current compile target's capabilities.
    #[doc(hidden)]
    pub fn host_capabilities_for_platform(&self, platform_supported: bool) -> CodecCapabilities {
        let mut caps = build_role_capabilities(&self.encoders);
        let can_capture_audio = crate::audio::has_audio_capture_endpoint();
        caps.supports_opus_audio = can_capture_audio;
        caps.supports_true_opus = can_capture_audio;
        caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
        caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();

        // When the user turns off hardware codecs or the guard's circuit breaker trips, the
        // pre-probed cache must be overridden, keeping only real software descriptions,
        // otherwise the historical pre-probe report would keep advertising hardware-only
        // capabilities such as HEVC or HDR/4:4:4.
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
            // Pre-probed advanced formats only take effect for hardware HEVC encoders that really
            // exist;
            // neither H.264 4:4:4 nor a historical cache may promote HEVC HDR/4:4:4 capabilities.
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
                // Advanced color capabilities are only declared by HEVC encode backends confirmed
                // usable, and H.264 4:4:4 does not promote HEVC capabilities.
                caps.supports_yuv444 |= nv.hevc_yuv444;
                caps.supports_hdr10 |= nv.hevc_10bit;
            }
            // On dual-GPU systems, if native NVENC is already the preferred hardware encoder for
            // the format, no lower-priority iGPU MFT (such as an AMD iGPU) is activated in
            // addition,
            // which keeps iGPU capabilities from mixing into the main dGPU declaration and fully
            // removes the risk of an idle iGPU's old driver crashing the main dGPU path.
            let best_hevc = self.best_encoder(VideoCodecKind::Hevc);
            let hevc_uses_mf = best_hevc.is_some_and(|best| {
                best.is_hardware && best.backend != CodecBackendKind::NvencNative
            });
            if hevc_uses_mf {
                // Binds format evidence to the MF backend actually admitted, so multi-GPU hosts do
                // not mix another GPU's HDR/4:4:4 capabilities into the declaration.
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
            // macOS ScreenCaptureKit is currently an 8-bit SDR capture path, so until an end-to-end
            // 10-bit P010 + BT.2020-PQ tone mapping loop exists
            // it honestly keeps `supports_hdr10 = false`, avoiding labelling 8-bit BT.709 frames as
            // BT.2020-PQ, which would make them badly grey and off-color.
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
        // D3D11 / VideoToolbox hardware pipelines are strictly mutually exclusive between the 8-bit
        // AYUV (4:4:4) and 10-bit P010 (HDR10) surface formats.
        caps.yuv444_hdr_mutually_exclusive = true;
        caps
    }

    /// Returns the protocol capability list declared as the controller (decode side), containing
    /// only video formats this machine can really decode (including measured D3D11VA P010 / AYUV)
    /// and real Opus audio playback capability.
    pub fn viewer_capabilities(&self) -> CodecCapabilities {
        self.viewer_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// The decode side uses the same explicit platform injection constraint as the encode side, so
    /// test doubles cannot bypass the real public entry.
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
            // Consistent with the encode side: the decode side does no PQ -> SDR tone mapping yet,
            // so it does not advertise HDR10 early; it is also opened up to 5K to cover the 16" MBP
            // and Studio Display.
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

/// Builds a pure OpenH264 software codec fallback report (touching no GPU driver/D3D11/MFT, while
/// still keeping the real local audio capabilities).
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

/// Only hardware descriptions that passed admission with a real baseline encoder are kept, so MFTs
/// that are "only registered and enumerable but cannot be activated/configured" are not advertised.
/// Non-hardware descriptions (the OpenH264 software fallback) are always kept, and validation
/// results are cached once per codec within this call.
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

/// Validates description authenticity by backend (deduplicated calls are already made by
/// `probe_admission`; kept only for reuse by the old path or standalone validation).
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

/// Validates with a real 1280x720 baseline config whether the native NVENC encoder can be activated
/// and matches the target codec.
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

/// Constructs `MfHardwareEncoder` at most once per codec and returns the real winning backend and
/// friendly name,
/// releasing the encoder immediately to trigger MFT draining before moving to the next codec,
/// avoiding repeated activation and draining costs.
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

/// Runs the local hardware and software codec capability probe, producing a `CodecProbeReport` in
/// descending priority order.
/// When the global hardware codec shield is disabled or the driver fault circuit breaker has
/// tripped, it returns a pure software codec report in 0ms, never touching the GPU driver.
pub fn probe_local_codecs() -> CodecProbeReport {
    if !is_hardware_codec_allowed() || !platform_supports_hardware_codecs() {
        let report = software_only_codec_probe_report();
        update_admitted_native_nvenc_codecs_from_report(&report);
        return report;
    }
    probe_local_codecs_with_stages(|_| {})
}

/// Side-effect-free in-process entry for recovery probes: ignores the old temporary
/// ProbeUnavailable, but respects the platform, environment, CLI, user and driver circuit breaker.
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

/// Existing probe entry with stage reporting, keeping the original NVENC publishing semantics.
pub(crate) fn probe_local_codecs_with_stages(on_stage: impl FnMut(&str)) -> CodecProbeReport {
    probe_local_codecs_with_stages_impl(on_stage, true)
}

/// In-process probe that does not publish NVENC, for generation-gated callers to commit later.
pub(crate) fn probe_local_codecs_with_stages_unpublished(
    on_stage: impl FnMut(&str),
) -> CodecProbeReport {
    probe_local_codecs_with_stages_impl(on_stage, false)
}

/// Underlying hardware codec probe implementation with a stage reporting callback, letting the
/// isolated probe child process pinpoint the stage of any native driver crash.
fn probe_local_codecs_with_stages_impl(
    mut on_stage: impl FnMut(&str),
    publish_admission: bool,
) -> CodecProbeReport {
    // Platform capability fails closed again before entering any backend, so the direct child
    // process entry or future callers cannot bypass the outer gate.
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
        // Deduplicated admission per codec: native NVENC and MF are each activated at most once,
        // avoiding repeated construction and draining for the same codec.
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

    // Linux has no VA-API/NVENC/NVDEC backend yet; no dynamic library or DRM scan runs here,
    // and the platform gate returns the OpenH264 software report directly, so "platform
    // unsupported" is not misreported as a hardware detection failure.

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

/// Recognizes the hardware vendor from the MFT friendly name and assigns the priority backend type.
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

/// Generates the bidirectional generic `CodecCapabilities` from the codec probe list: HEVC without
/// a software fallback is only advertised when encode and decode are **both available**.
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

/// Returns whether the highest scoring H.264 decoder in the given decoder list degrades to OpenH264
/// software decoding.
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

/// Builds the protocol capability declaration from the candidate list of a single role (encode side
/// only or decode side only).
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
