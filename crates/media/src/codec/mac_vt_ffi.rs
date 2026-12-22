//! Pure Rust thin FFI bindings for macOS VideoToolbox / CoreMedia / CoreVideo / CoreFoundation:
//! no new third-party crates, linking system Frameworks directly, providing reference-count-safe
//! `CfRef` / `SendCvPixelBuffer`,
//! dictionary builders, writing the `0.5s` float window `DataRateLimits` property and color space
//! constant mapping.
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

#[path = "mac_vt_ffi_cf.rs"]
mod mac_vt_ffi_cf;
#[path = "mac_vt_ffi_pixel.rs"]
pub mod mac_vt_ffi_pixel;
#[path = "mac_vt_ffi_probe.rs"]
mod mac_vt_ffi_probe;
#[path = "mac_vt_sample.rs"]
pub(crate) mod mac_vt_sample;

use std::ffi::c_void;

pub(crate) use mac_vt_ffi_cf::vt_set_property;
pub use mac_vt_ffi_cf::{
    CfDictBuilder, CfRef, SendCvPixelBuffer, create_cf_f64, create_cf_i32, create_cf_i64,
    create_cf_str, vt_codec_type, vt_colorimetry_refs, vt_set_data_rate_limit, vt_set_i32_property,
    vt_set_named_i32_property,
};
pub use mac_vt_ffi_pixel::{
    VtDecodeScratchBuffers, convert_decoded_pixel_buffer_to_bgra, create_pixel_buffer_from_frame,
};
pub use mac_vt_ffi_probe::{MacVtCodecSupport, probe_macos_vt_codecs, probe_vt_hevc_444_encoder};

pub type OsStatus = i32;
pub type CfTypeRef = *const c_void;
pub type CfAllocatorRef = *const c_void;
pub type CfStringRef = *const c_void;
pub type CfBooleanRef = *const c_void;
pub type CfNumberRef = *const c_void;
pub type CfArrayRef = *const c_void;
pub type CfDictionaryRef = *const c_void;
pub type CfMutableDictionaryRef = *mut c_void;
pub type CvPixelBufferRef = *mut c_void;
pub type CmFormatDescriptionRef = *const c_void;
pub type CmBlockBufferRef = *mut c_void;
pub type CmSampleBufferRef = *mut c_void;
pub type VtCompressionSessionRef = *mut c_void;
pub type VtDecompressionSessionRef = *mut c_void;

// CoreFoundation number and string encoding constants.
pub const K_CF_NUMBER_SINT32_TYPE: isize = 3;
pub const K_CF_NUMBER_SINT64_TYPE: isize = 4;
pub const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

// CoreMedia video standard and CoreVideo pixel format FourCC constants (including two-plane 4:4:4
// `444v`/`444f` and 10-bit `P010`).
pub const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
pub const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
pub const K_CV_PIXEL_FORMAT_TYPE_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
pub const K_CV_PIXEL_FORMAT_TYPE_420V: u32 = u32::from_be_bytes(*b"420v");
pub const K_CV_PIXEL_FORMAT_TYPE_420F: u32 = u32::from_be_bytes(*b"420f");
pub const K_CV_PIXEL_FORMAT_TYPE_444V: u32 = u32::from_be_bytes(*b"444v");
pub const K_CV_PIXEL_FORMAT_TYPE_444F: u32 = u32::from_be_bytes(*b"444f");
pub const K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO: u32 = u32::from_be_bytes(*b"x420");
pub const K_CV_PIXEL_FORMAT_TYPE_P010_FULL: u32 = u32::from_be_bytes(*b"xf20");

pub const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
pub const K_VT_ENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;

/// CoreMedia `CMTime` ABI layout (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CmTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

/// CoreMedia invalid timestamp constant (bit-identical to `kCMTimeInvalid`).
pub const CM_TIME_INVALID: CmTime = CmTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

/// VideoToolbox encode output callback signature.
pub type VtCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
);

/// VideoToolbox decode output callback signature.
pub type VtDecompressionOutputCallback = unsafe extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    image_buffer: CvPixelBufferRef,
    presentation_timestamp: CmTime,
    presentation_duration: CmTime,
);

/// VideoToolbox decode callback registration struct (`VTDecompressionOutputCallbackRecord`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtDecompressionOutputCallbackRecord {
    pub decompression_output_callback: Option<VtDecompressionOutputCallback>,
    pub decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCFAllocatorDefault"]
    pub static K_CF_ALLOCATOR_DEFAULT: CfAllocatorRef;
    #[link_name = "kCFBooleanTrue"]
    pub static K_CF_BOOLEAN_TRUE: CfBooleanRef;
    #[link_name = "kCFBooleanFalse"]
    pub static K_CF_BOOLEAN_FALSE: CfBooleanRef;
    #[link_name = "kCFTypeDictionaryKeyCallBacks"]
    pub static K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS: u8;
    #[link_name = "kCFTypeDictionaryValueCallBacks"]
    pub static K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS: u8;
    #[link_name = "kCFTypeArrayCallBacks"]
    pub static K_CF_TYPE_ARRAY_CALL_BACKS: u8;

    #[link_name = "CFRetain"]
    pub fn cf_retain(cf: CfTypeRef) -> CfTypeRef;
    #[link_name = "CFRelease"]
    pub fn cf_release(cf: CfTypeRef);
    #[link_name = "CFBooleanGetValue"]
    pub fn cf_boolean_get_value(boolean: CfBooleanRef) -> u8;
    #[link_name = "CFNumberCreate"]
    pub fn cf_number_create(
        allocator: CfAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CfNumberRef;
    #[link_name = "CFStringCreateWithBytes"]
    pub fn cf_string_create_with_bytes(
        alloc: CfAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> CfStringRef;
    #[link_name = "CFDictionaryCreateMutable"]
    pub fn cf_dictionary_create_mutable(
        allocator: CfAllocatorRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CfMutableDictionaryRef;
    #[link_name = "CFDictionarySetValue"]
    pub fn cf_dictionary_set_value(
        the_dict: CfMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    #[link_name = "CFDictionaryGetValue"]
    pub fn cf_dictionary_get_value(the_dict: CfDictionaryRef, key: *const c_void) -> *const c_void;
    #[link_name = "CFArrayCreate"]
    pub fn cf_array_create(
        allocator: CfAllocatorRef,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CfArrayRef;
    #[link_name = "CFArrayGetCount"]
    pub fn cf_array_get_count(the_array: CfArrayRef) -> isize;
    #[link_name = "CFArrayGetValueAtIndex"]
    pub fn cf_array_get_value_at_index(the_array: CfArrayRef, idx: isize) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCVPixelBufferPixelFormatTypeKey"]
    pub static K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY: CfStringRef;
    #[link_name = "kCVPixelBufferIOSurfacePropertiesKey"]
    pub static K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_SMPTE_C"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_ITU_R_2020"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020: CfStringRef;
    #[link_name = "kCVImageBufferTransferFunction_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ"]
    pub static K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_601_4"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_2020"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020: CfStringRef;

    #[link_name = "CVPixelBufferCreate"]
    pub fn cv_pixel_buffer_create(
        allocator: CfAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CfDictionaryRef,
        pixel_buffer_out: *mut CvPixelBufferRef,
    ) -> i32;
    #[link_name = "CVPixelBufferLockBaseAddress"]
    pub fn cv_pixel_buffer_lock_base_address(pb: CvPixelBufferRef, lock_flags: u64) -> i32;
    #[link_name = "CVPixelBufferUnlockBaseAddress"]
    pub fn cv_pixel_buffer_unlock_base_address(pb: CvPixelBufferRef, unlock_flags: u64) -> i32;
    #[link_name = "CVPixelBufferGetWidth"]
    pub fn cv_pixel_buffer_get_width(pb: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetHeight"]
    pub fn cv_pixel_buffer_get_height(pb: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetPixelFormatType"]
    pub fn cv_pixel_buffer_get_pixel_format_type(pb: CvPixelBufferRef) -> u32;
    #[link_name = "CVPixelBufferGetPlaneCount"]
    pub fn cv_pixel_buffer_get_plane_count(pb: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetBaseAddress"]
    pub fn cv_pixel_buffer_get_base_address(pb: CvPixelBufferRef) -> *mut c_void;
    #[link_name = "CVPixelBufferGetBytesPerRow"]
    pub fn cv_pixel_buffer_get_bytes_per_row(pb: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetBaseAddressOfPlane"]
    pub fn cv_pixel_buffer_get_base_address_of_plane(
        pb: CvPixelBufferRef,
        plane: usize,
    ) -> *mut c_void;
    #[link_name = "CVPixelBufferGetBytesPerRowOfPlane"]
    pub fn cv_pixel_buffer_get_bytes_per_row_of_plane(pb: CvPixelBufferRef, plane: usize) -> usize;
    #[link_name = "CVPixelBufferGetHeightOfPlane"]
    pub fn cv_pixel_buffer_get_height_of_plane(pb: CvPixelBufferRef, plane: usize) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCMSampleAttachmentKey_NotSync"]
    pub static K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC: CfStringRef;

    #[link_name = "CMTimeMake"]
    pub fn cm_time_make(value: i64, timescale: i32) -> CmTime;
    #[link_name = "CMSampleBufferGetFormatDescription"]
    pub fn cm_sample_buffer_get_format_description(
        sbuf: CmSampleBufferRef,
    ) -> CmFormatDescriptionRef;
    #[link_name = "CMSampleBufferGetDataBuffer"]
    pub fn cm_sample_buffer_get_data_buffer(sbuf: CmSampleBufferRef) -> CmBlockBufferRef;
    #[link_name = "CMSampleBufferGetSampleAttachmentsArray"]
    pub fn cm_sample_buffer_get_sample_attachments_array(
        sbuf: CmSampleBufferRef,
        create: u8,
    ) -> CfArrayRef;
    #[link_name = "CMSampleBufferCreateReady"]
    pub fn cm_sample_buffer_create_ready(
        allocator: CfAllocatorRef,
        data_buffer: CmBlockBufferRef,
        format_description: CmFormatDescriptionRef,
        sample_count: isize,
        sample_timing_entry_count: isize,
        sample_timing_array: *const c_void,
        sample_size_entry_count: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CmSampleBufferRef,
    ) -> OsStatus;
    #[link_name = "CMFormatDescriptionGetMediaSubType"]
    pub fn cm_format_description_get_media_sub_type(desc: CmFormatDescriptionRef) -> u32;
    #[link_name = "CMVideoFormatDescriptionGetH264ParameterSetAtIndex"]
    pub fn cm_video_format_description_get_h264_parameter_set_at_index(
        video_desc: CmFormatDescriptionRef,
        idx: usize,
        ptr_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_len_out: *mut i32,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionGetHEVCParameterSetAtIndex"]
    pub fn cm_video_format_description_get_hevc_parameter_set_at_index(
        video_desc: CmFormatDescriptionRef,
        idx: usize,
        ptr_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_len_out: *mut i32,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionCreateFromH264ParameterSets"]
    pub fn cm_video_format_description_create_from_h264_parameter_sets(
        allocator: CfAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_len: i32,
        out: *mut CmFormatDescriptionRef,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionCreateFromHEVCParameterSets"]
    pub fn cm_video_format_description_create_from_hevc_parameter_sets(
        allocator: CfAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_len: i32,
        extensions: CfDictionaryRef,
        out: *mut CmFormatDescriptionRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferGetDataPointer"]
    pub fn cm_block_buffer_get_data_pointer(
        the_buffer: CmBlockBufferRef,
        offset: usize,
        len_at_offset_out: *mut usize,
        total_len_out: *mut usize,
        data_ptr_out: *mut *mut u8,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferCreateContiguous"]
    pub fn cm_block_buffer_create_contiguous(
        structure_allocator: CfAllocatorRef,
        source_buffer: CmBlockBufferRef,
        block_allocator: CfAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CmBlockBufferRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferCreateWithMemoryBlock"]
    pub fn cm_block_buffer_create_with_memory_block(
        structure_allocator: CfAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CfAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CmBlockBufferRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferReplaceDataBytes"]
    pub fn cm_block_buffer_replace_data_bytes(
        source_bytes: *const c_void,
        destination_buffer: CmBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OsStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder"]
    pub static K_VT_ENC_SPEC_ENABLE_HW: CfStringRef;
    #[link_name = "kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder"]
    pub static K_VT_ENC_SPEC_REQUIRE_HW: CfStringRef;
    #[link_name = "kVTVideoEncoderSpecification_EnableLowLatencyRateControl"]
    pub static K_VT_ENC_SPEC_ENABLE_LOW_LATENCY: CfStringRef;

    #[link_name = "kVTCompressionPropertyKey_RealTime"]
    pub static K_VT_COMP_PROP_REAL_TIME: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AllowFrameReordering"]
    pub static K_VT_COMP_PROP_ALLOW_FRAME_REORDERING: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality"]
    pub static K_VT_COMP_PROP_PRIORITIZE_SPEED: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AllowOpenGOP"]
    pub static K_VT_COMP_PROP_ALLOW_OPEN_GOP: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AllowTemporalCompression"]
    pub static K_VT_COMP_PROP_ALLOW_TEMPORAL_COMPRESSION: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_EnableLTR"]
    pub static K_VT_COMP_PROP_ENABLE_LTR: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ProfileLevel"]
    pub static K_VT_COMP_PROP_PROFILE_LEVEL: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AverageBitRate"]
    pub static K_VT_COMP_PROP_AVERAGE_BIT_RATE: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_DataRateLimits"]
    pub static K_VT_COMP_PROP_DATA_RATE_LIMITS: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ExpectedFrameRate"]
    pub static K_VT_COMP_PROP_EXPECTED_FRAME_RATE: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_MaxKeyFrameInterval"]
    pub static K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ColorPrimaries"]
    pub static K_VT_COMP_PROP_COLOR_PRIMARIES: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_TransferFunction"]
    pub static K_VT_COMP_PROP_TRANSFER_FUNCTION: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_YCbCrMatrix"]
    pub static K_VT_COMP_PROP_YCBCR_MATRIX: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder"]
    pub static K_VT_COMP_PROP_USING_HW_ENCODER: CfStringRef;
    #[link_name = "kVTEncodeFrameOptionKey_ForceKeyFrame"]
    pub static K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME: CfStringRef;

    #[link_name = "kVTProfileLevel_H264_High_AutoLevel"]
    pub static K_VT_PROFILE_H264_HIGH_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_H264_Baseline_AutoLevel"]
    pub static K_VT_PROFILE_H264_BASELINE_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_HEVC_Main_AutoLevel"]
    pub static K_VT_PROFILE_HEVC_MAIN_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_HEVC_Main10_AutoLevel"]
    pub static K_VT_PROFILE_HEVC_MAIN10_AUTO: CfStringRef;

    #[link_name = "kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder"]
    pub static K_VT_DEC_SPEC_ENABLE_HW: CfStringRef;
    #[link_name = "kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder"]
    pub static K_VT_DEC_SPEC_REQUIRE_HW: CfStringRef;
    #[link_name = "kVTDecompressionPropertyKey_RealTime"]
    pub static K_VT_DECOMP_PROP_REAL_TIME: CfStringRef;

    #[link_name = "VTCompressionSessionCreate"]
    pub fn vt_compression_session_create(
        allocator: CfAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CfDictionaryRef,
        source_image_buffer_attributes: CfDictionaryRef,
        compressed_data_allocator: CfAllocatorRef,
        output_callback: Option<VtCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VtCompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionPrepareToEncodeFrames"]
    pub fn vt_compression_session_prepare_to_encode_frames(
        session: VtCompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionEncodeFrame"]
    pub fn vt_compression_session_encode_frame(
        session: VtCompressionSessionRef,
        image_buffer: CvPixelBufferRef,
        pts: CmTime,
        duration: CmTime,
        frame_properties: CfDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionCompleteFrames"]
    pub fn vt_compression_session_complete_frames(
        session: VtCompressionSessionRef,
        until_pts: CmTime,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionInvalidate"]
    pub fn vt_compression_session_invalidate(session: VtCompressionSessionRef);
    #[link_name = "VTCopySupportedPropertyDictionaryForEncoder"]
    pub fn vt_copy_supported_property_dictionary_for_encoder(
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CfDictionaryRef,
        encoder_id_out: *mut CfStringRef,
        supported_properties_out: *mut CfDictionaryRef,
    ) -> OsStatus;
    #[link_name = "VTSessionSetProperty"]
    pub fn vt_session_set_property(
        session: *mut c_void,
        key: CfStringRef,
        val: CfTypeRef,
    ) -> OsStatus;
    #[link_name = "VTSessionCopyProperty"]
    pub fn vt_session_copy_property(
        session: *mut c_void,
        key: CfStringRef,
        allocator: CfAllocatorRef,
        property_value_out: *mut CfTypeRef,
    ) -> OsStatus;
    #[link_name = "VTIsHardwareDecodeSupported"]
    pub fn vt_is_hardware_decode_supported(codec_type: u32) -> u8;
    #[link_name = "VTDecompressionSessionCreate"]
    pub fn vt_decompression_session_create(
        allocator: CfAllocatorRef,
        video_format_description: CmFormatDescriptionRef,
        video_decoder_specification: CfDictionaryRef,
        destination_image_buffer_attributes: CfDictionaryRef,
        output_callback: *const VtDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VtDecompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionDecodeFrame"]
    pub fn vt_decompression_session_decode_frame(
        session: VtDecompressionSessionRef,
        sample_buffer: CmSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionWaitForAsynchronousFrames"]
    pub fn vt_decompression_session_wait_for_asynchronous_frames(
        session: VtDecompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionInvalidate"]
    pub fn vt_decompression_session_invalidate(session: VtDecompressionSessionRef);
}
