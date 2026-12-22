//! NNDesk production-grade ultra-low-latency audio/video capture, SIMD color conversion,
//! hardware/software codec, audio and keyboard/mouse input engine.
//! In `--no-default-features` (non-`desktop`) mode it compiles as 100% pure Rust with zero C/C++,
//! exporting
//! `codec::annex_b` (`ParameterSetCache` and so on),
//! `audio::{opus_codec, jitter_buffer, ring_buffer, resampler}` and basic PCM conversion.
//!
//! @author kongweiguang

pub mod audio;
#[cfg(feature = "desktop")]
pub mod capture;
pub mod codec;
#[cfg(feature = "desktop")]
pub mod color;
#[cfg(feature = "desktop")]
pub mod frame_pool;
#[cfg(feature = "desktop")]
pub mod input;
#[cfg(feature = "desktop")]
pub mod pipeline;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_d3dcompiler;

#[cfg(all(feature = "desktop", windows))]
pub use audio::win_wasapi_notify::{
    WasapiDefaultDeviceWatcher, is_wasapi_device_invalidated_error,
};
pub use audio::{
    AdaptiveJitterBuffer, AudioHotRebindTracker, DEFAULT_AUDIO_FRAME_MS,
    DEFAULT_AUDIO_REBIND_BACKOFF, JitterBufferStats, JitterPacketDecoder, LockFreeAudioRingBuffer,
    MIC_AUDIO_CHANNELS, OPUS_AUDIO_FRAME_MS, OpusAudioDecoder, OpusAudioEncoder, RingStats,
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, SpscConsumer, SpscProducer, StatefulResampler,
    build_pcm_audio_frame, decode_pcm16_le_to_f32, encode_f32_to_pcm16_le, resample_and_remix_f32,
    samples_per_frame,
};
#[cfg(feature = "desktop")]
pub use audio::{
    AudioRenderReferenceTap, CpalMicrophoneCapturer, PairedVirtualMicRoute, VirtualAudioFamily,
    capture::{AudioCapturerFactory, CpalAudioCapturer},
    classify_virtual_audio_family, default_playback_reference_tap, enumerate_audio_input_devices,
    enumerate_audio_output_devices, enumerate_paired_virtual_mic_devices,
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
    is_stream_device_invalidated, is_virtual_mic_render_endpoint_name,
    player::CpalAudioPlayer,
    probe_paired_virtual_mic, probe_virtual_mic_render_device, resolve_paired_virtual_mic_devices,
};
#[cfg(feature = "desktop")]
pub use capture::hdr_policy::{
    DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW,
    HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
    SRGB_LINEAR_THRESHOLD, evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params,
    is_hdr10_dxgi_color_space, linear_scrgb_to_srgb_channel, sdr_white_level_to_inv_scale,
    should_mark_hdr_tonemap_unavailable, tonemap_scrgb_pixel_to_bgra8, wide_device_name_eq,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use capture::mac_sck::{
    MacSckScreenCapturer, MacZeroCopyFrame, MacZeroCopyOutcome, global_active_filter_epoch,
    set_global_excluded_windows,
};
#[cfg(feature = "desktop")]
pub use capture::win_desktop_wake::{
    CaptureRetryBudget, HRESULT_DXGI_ERROR_ACCESS_LOST, HRESULT_DXGI_ERROR_INVALID_CALL,
    HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    HRESULT_DXGI_ERROR_UNSUPPORTED, HRESULT_E_ACCESSDENIED,
    is_deterministic_dxgi_unsupported_hresult, is_recoverable_dxgi_capture_hresult,
    is_transient_dxgi_capture_hresult, is_windows_remote_session, should_trigger_wake_pulse,
    startup_capture_retry_budget, sync_current_thread_to_input_desktop, wake_windows_display,
};
#[cfg(feature = "desktop")]
pub use capture::{
    CaptureBackendKind, CaptureFactory, HostCaptureAndInput, MS_BASIC_RENDER_DEVICE_ID,
    MS_BASIC_RENDER_VENDOR_ID, compute_display_scale_percent, is_dxgi_capture_unsupported_error,
    is_microsoft_basic_render_adapter, is_virtual_display_device_string,
    normalize_display_scale_percent, normalize_monitor_model_name,
    should_fallback_windows_dxgi_to_gdi, should_include_dxgi_adapter_output,
};
#[cfg(all(feature = "desktop", windows))]
pub use capture::{
    win_dxgi::{
        select_dxgi_output_index, should_defer_dxgi_startup_recovery,
        should_defer_dxgi_startup_recovery_for_hresult,
    },
    win_dxgi_gpu::{
        D3d11CaptureDeviceTier, GPU_COPY_TEXTURE_RING_SLOTS, GpuCaptureOutcome, GpuCapturedFrame,
        GpuCopyTextureCache, d3d11_capture_device_creation_tiers,
        d3d11_capture_feature_level_values,
    },
    win_gdi::{WinGdiScreenCapturer, enumerate_gdi_displays},
};
pub use codec::annex_b::{
    ANNEX_B_START_CODE, AccessUnitSummary, AnnexBNal, ParameterSetCache, ParameterSetUpdate,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use codec::mac_vt_enc::{
    MacVtEncoder, MacVtZeroCopyEncoder, ZeroCopyEncodedOutput, ZeroCopyEncoderWakeFn,
};
#[cfg(feature = "desktop")]
pub use codec::{
    AdmittedMfEncoderInfo, CODEC_PROBE_CHILD_ENV_VAR, CODEC_PROBE_CLI_FLAG,
    CODEC_PROBE_STAGE_PREFIX, CodecBackendKind, CodecDescriptor, CodecProbeReport,
    DEFAULT_CODEC_PROBE_TIMEOUT, DISABLE_HW_CODEC_ENV_VAR, DecoderFactory,
    DeferredCodecProbeOutcome, EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate,
    EncoderFactory, EncoderFallbackReason, EncoderSelectionOverride, EncoderSelectionRequest,
    HW_CODEC_GUARD_FILENAME, HardwareCodecFaultRecord, HardwareCodecGuardState,
    IsolatedCodecProbeOutcome, PreprobedFormatSupport, SelectedEncoder,
    admit_validated_hardware_encoders, admit_validated_hardware_encoders_dedup,
    apply_effective_format_to_negotiation, build_capabilities_from_descriptors,
    clear_admitted_native_nvenc_codecs, clear_driver_fault_record,
    clear_hardware_codec_probe_unavailable, codec_display_name, current_gpu_driver_fingerprint,
    current_guard_state_snapshot, describe_fallback_reason, describe_probe_exit_code,
    driver_fault_guard_path, format_exit_code_hex, hardware_codec_block_reason,
    is_codec_probe_child_args, is_genuine_native_crash_exit_code, is_genuine_native_crash_record,
    is_hardware_codec_allowed, is_hardware_codec_disabled_by_cli,
    is_hardware_codec_disabled_by_env, is_hardware_codec_driver_fault_tripped,
    is_hardware_codec_probe_unavailable, is_hardware_codec_user_enabled, is_mf_hardware_backend,
    is_native_nvenc_admitted_for, load_driver_fault_record, maybe_run_codec_probe_child_from_args,
    parse_last_probe_stage, parse_truthy_env_flag, plan_encoder_candidates,
    platform_supports_hardware_codecs, platform_supports_hardware_codecs_for_os,
    probe_local_codecs, probe_local_codecs_isolated, probe_local_codecs_isolated_deferred,
    probe_local_codecs_isolated_with_executable,
    probe_local_codecs_isolated_with_executable_for_platform, probe_local_codecs_unpublished,
    publish_deferred_codec_probe_outcome, resolve_effective_guard_state,
    run_codec_probe_child_and_exit_if_matched, save_driver_fault_record,
    score_dxgi_hardware_adapter_candidate, select_encoder, set_guard_state_snapshot,
    set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_probe_unavailable, set_hardware_codec_user_enabled,
    should_attempt_native_nvenc, should_reuse_driver_fault_record, should_try_native_nvenc,
    software_only_codec_probe_report, try_create_native_nvenc_if_admitted,
    try_native_nvenc_if_admitted, try_short_circuit_isolated_probe_for_platform,
    update_admitted_native_nvenc_codecs_from_report,
};
#[cfg(all(feature = "desktop", windows))]
pub use codec::{
    win_d3d11_ayuv_shader::D3d11AyuvToBgraConverter,
    win_d3d11_shader::{
        D3d11Yuv444ShaderConverter, create_ayuv_render_target_texture, create_ayuv_rtv,
    },
    win_d3d11_vp::{
        D3d11VideoColorConverter, create_dxgi_surface_sample, readback_texture_to_captured_frame,
        texture_belongs_to_device,
    },
    win_d3d11va_hevc::{
        D3d11vaHevcProbe, WinD3d11vaHevcDecoder, is_dxgi_device_lost_hresult,
        probe_d3d11va_hevc_support,
    },
    win_mf_dec::MfHardwareDecoder,
    win_mf_dec_format::{
        DecoderPixelFormat, StreamFormatHint, choose_best_decoder_output_index,
        preferred_decoder_output_order, sniff_packet_stream_format,
    },
    win_mf_enc::{
        MF_HARDWARE_DEFAULT_MAX_HEIGHT, MF_HARDWARE_DEFAULT_MAX_WIDTH, MfHardwareEncoder,
        mf_enc_teardown_before_rebuild_count,
    },
    win_mf_tuning::{
        HardwareFormatSupport, NegotiatedInputFormat, probe_hardware_encoder_format_support,
    },
    win_nvenc_ffi::is_native_nvenc_dll_available,
    win_nvenc_native::{
        NativeNvencCapabilities, NvencNativeEncoder, nvenc_teardown_before_rebuild_count,
        probe_native_nvenc_capabilities,
    },
};
#[cfg(feature = "desktop")]
pub use color::{
    AyuvLayout, ColorSpace, I420Layout, Nv12Layout, P010Layout, Yuv444Layout, ayuv_to_bgra_into,
    bgra_to_i420_into, bgra_to_nv12_into, bgra_to_yuv444_into, i420_planes_to_bgra_into,
    i420_to_bgra_into, i420_to_nv12_into, nv12_planes_to_bgra_into,
    nv12_planes_to_bgra_into_with_scratch, nv12_to_bgra_into, nv12_to_i420_into, p010_to_bgra_into,
    yuv444_to_bgra_into,
};
#[cfg(feature = "desktop")]
pub use frame_pool::{
    AtomicLatestFrameSlot, DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, FramePoolStats,
    FrameSurface, GpuSurfaceBackend, LatestSlotStats, PooledBuffer,
};
#[cfg(all(feature = "desktop", windows))]
pub use input::win_sendinput_worker::{WinSendInputWorker, shared_win_sendinput_worker};
#[cfg(feature = "desktop")]
pub use input::{
    CursorStateTracker, DesktopRect, HardwareScancode, InputInjectorFactory, VirtualDesktopBounds,
    decode_hardware_scancode, hid_usage_to_ps2_scancode, map_normalized_to_virtual_desktop,
};
pub use nndesk_application::ports::media::{
    AudioCapturer, AudioFrame, AudioPlayer, CaptureOutcome, CapturedFrame, CursorInfo,
    CursorObservation, DecodedFrame, DirtyRect, DisplayInfo, EncodedFrame, EncodedPacketMeta,
    EncoderConfig, InputInjector, PixelFormat, ScreenCapturer, VideoDecoder, VideoEncoder,
    VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
};
pub use nndesk_domain::CursorCaptureMode;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use pipeline::mac_vram_host::MacEncodeBackpressureProbe;
#[cfg(feature = "desktop")]
pub use pipeline::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary, CursorMailbox,
    DECODER_REBUILD_ERROR_THRESHOLD, DEFAULT_STILL_KEEPALIVE_INTERVAL, DecoderRebuilder,
    ENCODER_RECOVERY_MIN_INTERVAL, ENCODER_RUNTIME_FAILURE_THRESHOLD, EncoderFailureKind,
    EncoderFailureTracker, HostCursorCommandHandle, HostEncodeBackpressureHook, HostEncoderFailure,
    HostEncoderRecoveryReceiver, HostFatalExitReceiver, HostMediaConfig, HostMediaRunner,
    HostMediaStats, HostPipelineCommand, STILL_FRAME_REFINEMENT_COUNT,
    STILL_FRAME_REFINEMENT_INTERVAL, STILL_REFINEMENT_CONVERGED_BYTES, StillPacingTracker,
    UnchangedEncodeAction, VIEWER_IDR_STALL_RETRY_INTERVAL, ViewerIdrNeededCallback,
    ViewerMediaRunner, ViewerMediaStats, cursor_observation_from_info,
};

/// Returns the media layer's default recommended streaming config (balanced 60fps HEVC/H.264 mode),
/// convenient for the composition root to initialize probes.
pub fn default_stream_profile() -> nndesk_domain::StreamProfile {
    nndesk_domain::StreamProfile::balanced()
}
