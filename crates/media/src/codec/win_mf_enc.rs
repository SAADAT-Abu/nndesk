//! Windows native Media Foundation hardware low-latency video encoder (H.264 / HEVC):
//! opens up the real 4K hardware resolution cap by default; on a hot rebuild it strictly drains and
//! destroys the old MFT session first (releasing RTWorkQ's hold on
//! `IMFDXGIDeviceManager`), then sets up the new session on the same reused `ID3D11Device`.
//!
//! @author kongweiguang

#[path = "win_mf_enc_session.rs"]
mod session;

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::ID3D11Device,
            Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010},
        },
        Media::MediaFoundation::{
            ICodecAPI, IMFActivate, IMFSample, IMFTransform, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        },
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_d3d11_vp::{D3d11VideoColorConverter, ReadbackStagingCache},
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, find_hardware_mfts,
            query_output_stream_requirements, unlock_and_query_async,
        },
        win_mf_d3d::{MfD3d11Context, try_attach_or_reuse_d3d11_manager},
        win_mf_tuning::{
            D3d11VideoScalingConverter, NegotiatedInputFormat,
            apply_low_latency_codec_api_with_hint, configure_encoder_types_with_hint,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};
pub use session::mf_enc_teardown_before_rebuild_count;
use session::{ActiveMftEncoderSession, record_mf_enc_rebuild_teardown};

/// Real 4K width cap allowed by default for hardware encoders.
pub const MF_HARDWARE_DEFAULT_MAX_WIDTH: u32 = 3840;
/// Real 4K height cap allowed by default for hardware encoders.
pub const MF_HARDWARE_DEFAULT_MAX_HEIGHT: u32 = 2160;

/// Windows Media Foundation hardware video encoder (supporting H.264 and HEVC on NVENC / AMF /
/// QSV).
pub struct MfHardwareEncoder {
    pub(crate) session: Option<ActiveMftEncoderSession>,
    pub(crate) vp_converter: Option<D3d11VideoColorConverter>,
    pub(crate) vp_scaler: Option<D3d11VideoScalingConverter>,
    pub(crate) readback_staging: ReadbackStagingCache,
    pub(crate) codec_api: Option<ICodecAPI>,
    pub(crate) d3d11: Option<MfD3d11Context>,
    pub(crate) codec: VideoCodecKind,
    pub(crate) backend: CodecBackendKind,
    pub(crate) friendly_name: String,
    pub(crate) config: EncoderConfig,
    pub(crate) h264_profile_hint: H264ProfileHint,
    pub(crate) max_width: u32,
    pub(crate) max_height: u32,
    pub(crate) explicit_cap_set: bool,
    pub(crate) negotiated: NegotiatedInputFormat,
    pub(crate) vram_input_disabled: bool,
    pub(crate) provides_output_samples: bool,
    pub(crate) output_sample_size: u32,
    pub(crate) nv12_scratch: Vec<u8>,
    pub(crate) alt_format_scratch: Vec<u8>,
    pub(crate) scaled_cpu_scratch: Vec<u8>,
    pub(crate) fallback_pool: FrameBufferPool,
    pub(crate) force_next_keyframe: bool,
    pub(crate) next_sample_time_100ns: i64,
    pub(crate) param_cache: ParameterSetCache,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareEncoder` is held exclusively by a single encode thread and initialized in a
// multithreaded COM apartment.
unsafe impl Send for MfHardwareEncoder {}

impl MfHardwareEncoder {
    /// Activates the local highest scoring hardware MFT encoder in priority order and completes the
    /// ultra-low-latency configuration.
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// Activates the hardware MFT encoder with the given `H264ProfileHint`.
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        Self::new_internal(codec, config, h264_profile_hint, None)
    }

    /// Enumerates local hardware encode MFT candidates and activates them by priority, supporting
    /// reuse of an existing `MfD3d11Context` to avoid creating devices repeatedly.
    fn new_internal(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        reused_d3d11: Option<MfD3d11Context>,
    ) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, true)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "No Media Foundation hardware encoder supporting {codec:?} was detected on this computer"
            )));
        }
        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
                config.clone(),
                h264_profile_hint,
                reused_d3d11.clone(),
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    warn!("尝试激活硬件编码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "All {codec:?} hardware encoder candidates failed to initialize: {last_error}"
        )))
    }

    /// Returns the H.264 profile hint currently in effect.
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// Returns the current negotiated encode resolution cap `(max_width, max_height)`.
    pub fn resolution_cap(&self) -> (u32, u32) {
        (self.max_width, self.max_height)
    }

    /// Explicitly limits the negotiated resolution cap.
    pub fn set_resolution_cap(&mut self, max_width: u32, max_height: u32) {
        self.max_width = max_width.max(2) & !1;
        self.max_height = max_height.max(2) & !1;
        self.explicit_cap_set = true;
    }

    /// Computes the resolution clamp cap in effect for the current input size.
    pub(crate) fn effective_resolution_cap(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        if self.explicit_cap_set {
            (self.max_width, self.max_height)
        } else {
            (
                self.max_width
                    .max(MF_HARDWARE_DEFAULT_MAX_WIDTH)
                    .max(src_w.min(4096))
                    & !1,
                self.max_height
                    .max(MF_HARDWARE_DEFAULT_MAX_HEIGHT)
                    .max(src_h.min(4096))
                    & !1,
            )
        }
    }

    /// Returns the vendor backend type of the currently active hardware encoder.
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// Returns the current hardware MFT friendly name.
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// Returns the `ID3D11Device` bound to the current hardware MFT.
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.d3d11.as_ref().map(|ctx| &ctx.device)
    }

    /// Returns whether the current hardware encoder can accept same-device VRAM texture zero-copy
    /// input.
    pub fn supports_vram_input(&self) -> bool {
        self.d3d11.is_some()
            && !self.vram_input_disabled
            && matches!(
                self.negotiated.dxgi_format,
                DXGI_FORMAT_NV12 | DXGI_FORMAT_P010
            )
    }

    /// Returns the input surface format metadata the current hardware encoder finally negotiated.
    pub fn negotiated_format(&self) -> NegotiatedInputFormat {
        self.negotiated
    }

    /// Drains and fully shuts down the currently active MFT session first and flushes the D3D11
    /// context, guaranteeing the new session never fights the old one for the device manager.
    fn teardown_session_before_rebuild(&mut self, count_for_rebuild: bool) {
        self.codec_api = None;
        self.vp_converter = None;
        self.vp_scaler = None;
        if let Some(old_session) = self.session.take() {
            old_session.drain_and_shutdown(self.provides_output_samples, self.output_sample_size);
            if let Some(d3d) = &self.d3d11 {
                // SAFETY: after draining and shutting down the old MFT, flushes the D3D11 immediate
                // context, ensuring old surface references are fully cleared.
                unsafe {
                    d3d.context.ClearState();
                    d3d.context.Flush();
                }
            }
            if count_for_rebuild {
                record_mf_enc_rebuild_teardown();
            }
        }
    }

    /// The rebuilt encoder instance inherits the original resolution cap and monotonic timestamp
    /// and atomically replaces the current instance.
    fn apply_rebuilt_caps(
        &mut self,
        mut rebuilt: Self,
        cap_w: u32,
        cap_h: u32,
        explicit_cap: bool,
        preserved_time: i64,
    ) {
        if explicit_cap {
            (
                rebuilt.max_width,
                rebuilt.max_height,
                rebuilt.explicit_cap_set,
            ) = (cap_w, cap_h, true);
        } else {
            rebuilt.max_width = cap_w.max(MF_HARDWARE_DEFAULT_MAX_WIDTH);
            rebuilt.max_height = cap_h.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT);
            rebuilt.explicit_cap_set = false;
        }
        rebuilt.next_sample_time_100ns = preserved_time;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
    }

    /// Hot rebuilds the underlying MFT smoothly for a new input target size.
    pub(crate) fn reconfigure_preserving_cap(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> Result<(), AppError> {
        let mut next_cfg = self.config.clone();
        (next_cfg.width, next_cfg.height) = (target_w.max(2) & !1, target_h.max(2) & !1);
        self.rebuild_with_config(next_cfg)
    }

    /// Strictly drains and destroys the old MFT session first, then sets up the new session on the
    /// same reused `MfD3d11Context` (`ID3D11Device`).
    pub(crate) fn rebuild_with_config(&mut self, next_cfg: EncoderConfig) -> Result<(), AppError> {
        let (cap_w, cap_h) = (
            self.max_width.max(next_cfg.width) & !1,
            self.max_height.max(next_cfg.height) & !1,
        );
        let (explicit_cap, hint, preserved_time) = (
            self.explicit_cap_set,
            self.h264_profile_hint,
            self.next_sample_time_100ns,
        );
        let (prev_cfg, reused_d3d) = (self.config.clone(), self.d3d11.clone());

        self.teardown_session_before_rebuild(true);
        let created = Self::new_internal(self.codec, next_cfg.clone(), hint, reused_d3d.clone())
            .or_else(|_| Self::new_internal(self.codec, next_cfg, hint, None));
        match created {
            Ok(rebuilt) => {
                self.apply_rebuilt_caps(rebuilt, cap_w, cap_h, explicit_cap, preserved_time);
                Ok(())
            }
            Err(err) => {
                if let Ok(restored) = Self::new_internal(self.codec, prev_cfg, hint, reused_d3d) {
                    self.apply_rebuilt_caps(restored, cap_w, cap_h, explicit_cap, preserved_time);
                }
                Err(err)
            }
        }
    }

    /// After consecutive encode errors or a GPU device loss, destroys the old MFT session first,
    /// then rebuilds a brand-new D3D11 context and session.
    pub(crate) fn reset_hardware_session(&mut self) -> Result<(), AppError> {
        let (cap_w, cap_h) = (
            self.max_width.max(self.config.width) & !1,
            self.max_height.max(self.config.height) & !1,
        );
        let (explicit_cap, hint, preserved_time, cfg) = (
            self.explicit_cap_set,
            self.h264_profile_hint,
            self.next_sample_time_100ns,
            self.config.clone(),
        );
        // Uses the old D3D11 context to explicitly clear and flush the MFT/GPU pipeline first, then
        // releases the old device and rebuilds a brand-new session.
        self.teardown_session_before_rebuild(true);
        self.d3d11 = None;
        let rebuilt = Self::new_internal(self.codec, cfg, hint, None)?;
        self.apply_rebuilt_caps(rebuilt, cap_w, cap_h, explicit_cap, preserved_time);
        Ok(())
    }

    /// Activates a single candidate hardware encode MFT, attaches or reuses the D3D11 manager and
    /// configures low-latency parameters and the input/output media types.
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        reused_d3d11: Option<MfD3d11Context>,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: activates the COM hardware MFT, handed to `ActivatedMftGuard` immediately for
        // leak protection.
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) failed: {err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);
        let is_async = unlock_and_query_async(&transform)?;
        let d3d11 = try_attach_or_reuse_d3d11_manager(&transform, backend, reused_d3d11);
        let codec_api = transform.cast::<ICodecAPI>().ok();

        if let Some(api) = &codec_api {
            apply_low_latency_codec_api_with_hint(
                api,
                codec,
                &config,
                NegotiatedInputFormat::nv12(),
                h264_profile_hint,
            );
        }
        let negotiated =
            configure_encoder_types_with_hint(&transform, codec, &config, h264_profile_hint)?;
        if let Some(api) = &codec_api {
            apply_low_latency_codec_api_with_hint(
                api,
                codec,
                &config,
                negotiated,
                h264_profile_hint,
            );
        }

        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;
        // SAFETY: notifies the MFT to preallocate internal resources and start the stream.
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        let max_width = config.width.max(MF_HARDWARE_DEFAULT_MAX_WIDTH) & !1;
        let max_height = config.height.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT) & !1;
        debug!(?codec, ?backend, name = %friendly_name, width = config.width, height = config.height, "MF 硬件编码器启动完成");

        Ok(Self {
            session: Some(ActiveMftEncoderSession {
                events,
                transform,
                activate: guard.into_inner(),
            }),
            vp_converter: None,
            vp_scaler: None,
            readback_staging: ReadbackStagingCache::new(),
            codec_api,
            d3d11,
            codec,
            backend,
            friendly_name,
            config,
            h264_profile_hint,
            max_width,
            max_height,
            explicit_cap_set: false,
            negotiated,
            vram_input_disabled: false,
            provides_output_samples,
            output_sample_size,
            nv12_scratch: Vec::new(),
            alt_format_scratch: Vec::new(),
            scaled_cpu_scratch: Vec::new(),
            fallback_pool: FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES),
            force_next_keyframe: true,
            next_sample_time_100ns: 0,
            param_cache: ParameterSetCache::new(),
            _runtime: runtime,
        })
    }

    /// Pushes a single `IMFSample` into the hardware encoder.
    pub(crate) fn feed_input_sample(&mut self, sample: &IMFSample) -> Result<(), AppError> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AppError::Media("The MF encoding session is not ready".to_owned()))?;
        session.feed_input_sample(
            sample,
            &mut self.provides_output_samples,
            &mut self.output_sample_size,
        )
    }

    /// Pulls the output bitstream from the hardware encoder.
    pub(crate) fn pull_encoded_output(
        &mut self,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool), AppError> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AppError::Media("The MF encoding session is not ready".to_owned()))?;
        session.pull_encoded_output(
            &mut self.provides_output_samples,
            &mut self.output_sample_size,
            out,
        )
    }
}

impl Drop for MfHardwareEncoder {
    /// Drains and shuts down the underlying MFT session before drop, fully releasing RTWorkQ's hold
    /// on the D3D11 device manager.
    fn drop(&mut self) {
        self.teardown_session_before_rebuild(false);
    }
}
