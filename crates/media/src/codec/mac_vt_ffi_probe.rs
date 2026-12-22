//! macOS VideoToolbox two-stage hardware codec capability probe (including a real session check of
//! `HEVC_Main444_AutoLevel` 4:4:4).
//!
//! @author kongweiguang

use std::ptr;

use super::{
    CfDictBuilder, CfRef, CfStringRef, CfTypeRef, K_CF_ALLOCATOR_DEFAULT,
    K_CM_VIDEO_CODEC_TYPE_H264, K_CM_VIDEO_CODEC_TYPE_HEVC, K_VT_COMP_PROP_PROFILE_LEVEL,
    K_VT_COMP_PROP_USING_HW_ENCODER, K_VT_ENC_SPEC_ENABLE_HW, K_VT_ENC_SPEC_REQUIRE_HW,
    VtCompressionSessionRef, cf_boolean_get_value, cf_release, create_cf_str,
    vt_compression_session_create, vt_compression_session_invalidate,
    vt_compression_session_prepare_to_encode_frames,
    vt_copy_supported_property_dictionary_for_encoder, vt_is_hardware_decode_supported,
    vt_session_copy_property, vt_set_property,
};

/// Summary of the macOS VideoToolbox hardware codec probe result (including the real HEVC 4:4:4
/// RExt support flag).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacVtCodecSupport {
    pub h264_encoder: bool,
    pub hevc_encoder: bool,
    pub h264_decoder: bool,
    pub hevc_decoder: bool,
    pub hevc_444_encoder: bool,
    pub hevc_444_decoder: bool,
}

/// Probes local macOS VideoToolbox hardware codec availability in two stages (including a measured
/// test of `HEVC_Main444_AutoLevel` 4:4:4 capability).
pub fn probe_macos_vt_codecs() -> MacVtCodecSupport {
    let h264_encoder = probe_hardware_encoder_two_stage(K_CM_VIDEO_CODEC_TYPE_H264);
    let hevc_encoder = probe_hardware_encoder_two_stage(K_CM_VIDEO_CODEC_TYPE_HEVC);
    // SAFETY: `VTIsHardwareDecodeSupported` is a thread-safe pure query C API.
    let h264_decoder = unsafe { vt_is_hardware_decode_supported(K_CM_VIDEO_CODEC_TYPE_H264) != 0 };
    // SAFETY: as above.
    let hevc_decoder = unsafe { vt_is_hardware_decode_supported(K_CM_VIDEO_CODEC_TYPE_HEVC) != 0 };
    let hevc_444_encoder = hevc_encoder && probe_vt_hevc_444_encoder();
    // Apple Silicon M series media engines that support HEVC_Main444 hardware encoding
    // symmetrically support HEVC Main 4:4:4 hardware decode output as 444v.
    let hevc_444_decoder = hevc_decoder && (cfg!(target_arch = "aarch64") || hevc_444_encoder);

    MacVtCodecSupport {
        h264_encoder,
        hevc_encoder,
        h264_decoder,
        hevc_decoder,
        hevc_444_encoder,
        hevc_444_decoder,
    }
}

/// Tests whether the current device's hardware HEVC encode session accepts the
/// `"HEVC_Main444_AutoLevel"` ProfileLevel.
pub fn probe_vt_hevc_444_encoder() -> bool {
    let Ok(mut spec) = CfDictBuilder::new(2) else {
        return false;
    };
    let Ok(profile_444) = create_cf_str("HEVC_Main444_AutoLevel") else {
        return false;
    };
    // SAFETY: system static keys are read-only.
    unsafe {
        spec.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true);
        spec.set_bool(K_VT_ENC_SPEC_REQUIRE_HW, true);
    }

    let mut session: VtCompressionSessionRef = ptr::null_mut();
    // SAFETY: a pure probe session with no callbacks, strictly `Invalidate -> CFRelease` before the
    // scope ends.
    let create_st = unsafe {
        vt_compression_session_create(
            K_CF_ALLOCATOR_DEFAULT,
            1280,
            720,
            K_CM_VIDEO_CODEC_TYPE_HEVC,
            spec.as_dict(),
            ptr::null(),
            ptr::null(),
            None,
            ptr::null_mut(),
            &mut session,
        )
    };
    if create_st != 0 || session.is_null() {
        return false;
    }

    // SAFETY: `session` is the exclusive probe session just created.
    unsafe {
        let st = vt_set_property(session, K_VT_COMP_PROP_PROFILE_LEVEL, profile_444.as_ptr());
        vt_compression_session_invalidate(session);
        cf_release(session as CfTypeRef);
        st == 0
    }
}

/// Confirms whether a hardware encoder exists for the given codec in two stages: Path A (direct
/// property table lookup) -> Path B (session-level test).
fn probe_hardware_encoder_two_stage(codec_type: u32) -> bool {
    const PROBE_W: i32 = 1280;
    const PROBE_H: i32 = 720;

    if let Ok(mut spec) = CfDictBuilder::new(2) {
        // SAFETY: static string constants are read-only.
        unsafe {
            spec.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true);
            spec.set_bool(K_VT_ENC_SPEC_REQUIRE_HW, true);
        }
        let mut out_id: CfStringRef = ptr::null();
        let mut out_props: super::CfDictionaryRef = ptr::null();
        // SAFETY: the output pointer is valid, and the returned object is handed to `CfRef` for
        // release immediately.
        let status = unsafe {
            vt_copy_supported_property_dictionary_for_encoder(
                PROBE_W,
                PROBE_H,
                codec_type,
                spec.as_dict(),
                &mut out_id,
                &mut out_props,
            )
        };
        let _id_guard = CfRef::from_owned(out_id);
        let _props_guard = CfRef::from_owned(out_props);
        if status == 0 {
            return true;
        }
    }

    let Ok(mut enable_only) = CfDictBuilder::new(1) else {
        return false;
    };
    // SAFETY: static string constants are read-only.
    unsafe { enable_only.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true) };

    let mut session: VtCompressionSessionRef = ptr::null_mut();
    // SAFETY: a pure probe session with no callbacks, strictly running `Invalidate -> CFRelease`
    // before ending.
    let create_st = unsafe {
        vt_compression_session_create(
            K_CF_ALLOCATOR_DEFAULT,
            PROBE_W,
            PROBE_H,
            codec_type,
            enable_only.as_dict(),
            ptr::null(),
            ptr::null(),
            None,
            ptr::null_mut(),
            &mut session,
        )
    };
    if create_st != 0 || session.is_null() {
        return false;
    }

    // SAFETY: `session` is a valid `VTCompressionSessionRef` created exclusively by this function.
    unsafe {
        let prep_st = vt_compression_session_prepare_to_encode_frames(session);
        let mut hw = false;
        if prep_st == 0 {
            let mut using_hw: CfTypeRef = ptr::null();
            let copy_st = vt_session_copy_property(
                session,
                K_VT_COMP_PROP_USING_HW_ENCODER,
                K_CF_ALLOCATOR_DEFAULT,
                &mut using_hw,
            );
            if copy_st == 0
                && let Some(val) = CfRef::from_owned(using_hw)
            {
                hw = cf_boolean_get_value(val.as_ptr()) != 0;
            }
        }
        vt_compression_session_invalidate(session);
        cf_release(session as CfTypeRef);
        hw
    }
}
