//! macOS CoreFoundation reference counting RAII guards (`CfRef` / `SendCvPixelBuffer`), dictionary
//! builders
//! and VideoToolbox session property writing helpers.
//!
//! @author kongweiguang

use std::ffi::c_void;

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

use super::{
    CfArrayRef, CfDictionaryRef, CfMutableDictionaryRef, CfStringRef, CfTypeRef, CvPixelBufferRef,
    K_CF_ALLOCATOR_DEFAULT, K_CF_BOOLEAN_FALSE, K_CF_BOOLEAN_TRUE, K_CF_NUMBER_FLOAT64_TYPE,
    K_CF_NUMBER_SINT32_TYPE, K_CF_NUMBER_SINT64_TYPE, K_CF_STRING_ENCODING_UTF8,
    K_CF_TYPE_ARRAY_CALL_BACKS, K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS,
    K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS, K_CM_VIDEO_CODEC_TYPE_H264, K_CM_VIDEO_CODEC_TYPE_HEVC,
    K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2, K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020,
    K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C, K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2,
    K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ,
    K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4, K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2,
    K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020, K_VT_COMP_PROP_DATA_RATE_LIMITS, OsStatus,
    cf_array_create, cf_dictionary_create_mutable, cf_dictionary_set_value, cf_number_create,
    cf_release, cf_retain, cf_string_create_with_bytes, vt_session_set_property,
};
use crate::codec::mac_vt_policy::{
    VtColorPrimaries, VtColorimetry, VtDataRateLimit, VtTransferFunction, VtYCbCrMatrix,
};

/// RAII guard of a reference-counted CoreFoundation object: supports `CFRetain` cloning and
/// automatic `CFRelease` on drop.
pub struct CfRef {
    ptr: CfTypeRef,
}

impl CfRef {
    /// Takes over a CoreFoundation pointer that already owns a `+1` reference (the Create/Copy
    /// rule).
    pub fn from_owned(ptr: CfTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self { ptr })
    }

    /// Runs `CFRetain` on a borrowed pointer (the Get rule) to obtain separate `+1` lifetime
    /// ownership.
    ///
    /// # Safety
    /// The caller must guarantee the non-null `ptr` points at a valid CoreFoundation object.
    pub unsafe fn retain_borrowed(ptr: CfTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is non-null and the caller guarantees it is a valid CoreFoundation
            // object; `CFRetain` increments the reference count atomically.
            let retained = unsafe { cf_retain(ptr) };
            (!retained.is_null()).then_some(Self { ptr: retained })
        }
    }

    /// Returns the underlying read-only pointer.
    pub fn as_ptr(&self) -> CfTypeRef {
        self.ptr
    }

    /// Returns the underlying mutable pointer (for `CVPixelBufferRef` / `CMBlockBufferRef` /
    /// `CMSampleBufferRef`).
    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.ptr as *mut c_void
    }
}

impl Clone for CfRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` is a CoreFoundation object validly held by this instance, and
        // `CFRetain` is thread-safe.
        let retained = unsafe { cf_retain(self.ptr) };
        Self { ptr: retained }
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` is a `+1` reference-counted object held exclusively by this guard.
            unsafe { cf_release(self.ptr) };
        }
    }
}

/// RAII handle of an `IOSurface`-backed `CVPixelBufferRef` passed safely across capture/encode
/// threads:
/// `CFRelease` fires immediately when a new frame overwrites it or a clone is released, strictly
/// preventing the ScreenCaptureKit buffer pool from being exhausted.
#[derive(Clone)]
pub struct SendCvPixelBuffer(CfRef);

// SAFETY: `CFRetain`/`CFRelease` on a CoreVideo `CVPixelBufferRef` (especially an
// `IOSurface`-backed buffer) are atomic operations,
// and after capture it is only handed across threads as read-only hardware encode input.
unsafe impl Send for SendCvPixelBuffer {}
unsafe impl Sync for SendCvPixelBuffer {}

impl SendCvPixelBuffer {
    /// Takes over a `CVPixelBufferRef` that already owns a `+1` reference.
    pub fn from_owned(ptr: CvPixelBufferRef) -> Option<Self> {
        CfRef::from_owned(ptr as CfTypeRef).map(Self)
    }

    /// Moves ownership of an existing `CfRef` (`CVPixelBuffer`) at zero cost, avoiding an extra
    /// `CFRetain`/`CFRelease` or `mem::forget`.
    pub fn from_cf_ref(cf: CfRef) -> Self {
        Self(cf)
    }

    /// Returns the underlying `CVPixelBufferRef` for `VTCompressionSessionEncodeFrame` or the Metal
    /// downscaler to consume.
    pub fn as_raw(&self) -> CvPixelBufferRef {
        self.0.as_mut_ptr()
    }
}

/// Lightweight `CFMutableDictionary` builder.
pub struct CfDictBuilder {
    dict: CfMutableDictionaryRef,
}

impl CfDictBuilder {
    /// Creates a mutable dictionary with the standard `kCFTypeDictionary*CallBacks`.
    pub fn new(capacity: isize) -> Result<Self, AppError> {
        // SAFETY: passes the standard system allocator and callback table addresses.
        let dict = unsafe {
            cf_dictionary_create_mutable(
                K_CF_ALLOCATOR_DEFAULT,
                capacity,
                (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
                (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
            )
        };
        if dict.is_null() {
            return Err(AppError::Media(
                "Failed to create CFMutableDictionary".to_owned(),
            ));
        }
        Ok(Self { dict })
    }

    /// Writes a raw `CFTypeRef` key/value (the dictionary `CFRetain`s internally).
    pub(crate) fn set_raw(&mut self, key: CfStringRef, value: CfTypeRef) {
        // SAFETY: `self.dict` and the key/value are all valid CoreFoundation objects.
        unsafe { cf_dictionary_set_value(self.dict, key, value) };
    }

    /// Writes a boolean key/value.
    pub fn set_bool(&mut self, key: CfStringRef, value: bool) {
        // SAFETY: read-only system boolean constants.
        let cf_bool = unsafe {
            if value {
                K_CF_BOOLEAN_TRUE
            } else {
                K_CF_BOOLEAN_FALSE
            }
        };
        self.set_raw(key, cf_bool);
    }

    /// Writes a 32-bit integer key/value.
    pub fn set_i32(&mut self, key: CfStringRef, value: i32) -> Result<(), AppError> {
        let num = create_cf_i32(value)?;
        self.set_raw(key, num.as_ptr());
        Ok(())
    }

    /// Returns the read-only dictionary pointer.
    pub fn as_dict(&self) -> CfDictionaryRef {
        self.dict as CfDictionaryRef
    }
}

impl Drop for CfDictBuilder {
    fn drop(&mut self) {
        if !self.dict.is_null() {
            // SAFETY: `self.dict` was created exclusively by this instance.
            unsafe { cf_release(self.dict as CfTypeRef) };
        }
    }
}

/// Builds a managed `CFNumber` (`SInt32`).
pub fn create_cf_i32(value: i32) -> Result<CfRef, AppError> {
    // SAFETY: the type matches the pointer width exactly.
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT32_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr)
        .ok_or_else(|| AppError::Media("Failed to create CFNumber(i32)".to_owned()))
}

/// Builds a managed `CFNumber` (`SInt64`).
pub fn create_cf_i64(value: i64) -> Result<CfRef, AppError> {
    // SAFETY: the type matches the pointer width exactly.
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr)
        .ok_or_else(|| AppError::Media("Failed to create CFNumber(i64)".to_owned()))
}

/// Builds a managed `CFNumber` (`Float64` / `f64`, for the `0.5s` `DataRateLimits` window).
pub fn create_cf_f64(value: f64) -> Result<CfRef, AppError> {
    // SAFETY: the type matches the IEEE-754 64-bit float width exactly.
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_FLOAT64_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr)
        .ok_or_else(|| AppError::Media("Failed to create CFNumber(f64)".to_owned()))
}

/// Builds a managed `CFString` from a UTF-8 string (for setting `"HEVC_Main444_AutoLevel"` and
/// `"ThroughputMode"` dynamically across SDK versions).
pub fn create_cf_str(text: &str) -> Result<CfRef, AppError> {
    // SAFETY: `text.as_ptr()` and `text.len()` form a valid UTF-8 byte sequence.
    let ptr = unsafe {
        cf_string_create_with_bytes(
            K_CF_ALLOCATOR_DEFAULT,
            text.as_ptr(),
            text.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfRef::from_owned(ptr)
        .ok_or_else(|| AppError::Media(format!("Failed to create CFString({text})")))
}

/// Maps the domain `VideoCodecKind` to a CoreMedia FourCC.
pub const fn vt_codec_type(codec: VideoCodecKind) -> Option<u32> {
    match codec {
        VideoCodecKind::H264 => Some(K_CM_VIDEO_CODEC_TYPE_H264),
        VideoCodecKind::Hevc => Some(K_CM_VIDEO_CODEC_TYPE_HEVC),
        VideoCodecKind::Av1 => None,
    }
}

/// Writes a `CFTypeRef` property on a VideoToolbox session.
pub(crate) fn vt_set_property(
    session: *mut c_void,
    key: CfStringRef,
    value: CfTypeRef,
) -> OsStatus {
    // SAFETY: the caller guarantees the session and key/value handles are valid.
    unsafe { vt_session_set_property(session, key, value) }
}

/// Writes an `i32` property on a VideoToolbox session.
pub fn vt_set_i32_property(session: *mut c_void, key: CfStringRef, value: i32) -> OsStatus {
    create_cf_i32(value).map_or(-1, |num| vt_set_property(session, key, num.as_ptr()))
}

/// Writes an `i32` property on a VideoToolbox session by a dynamic string key name (such as the
/// best-effort `"ThroughputMode" = 5`).
pub fn vt_set_named_i32_property(session: *mut c_void, key_name: &str, value: i32) -> OsStatus {
    let (Ok(key), Ok(num)) = (create_cf_str(key_name), create_cf_i32(value)) else {
        return -1;
    };
    vt_set_property(session, key.as_ptr(), num.as_ptr())
}

/// Configures the sliding window burst cap `DataRateLimits = [window_bytes, window_seconds]` for an
/// encode session (`0.5s` / `1.35x`).
pub fn vt_set_data_rate_limit(session: *mut c_void, limit: VtDataRateLimit) -> OsStatus {
    let (Ok(bytes_num), Ok(secs_num)) = (
        create_cf_i64(limit.window_bytes),
        create_cf_f64(limit.window_seconds),
    ) else {
        return -1;
    };
    let values = [bytes_num.as_ptr(), secs_num.as_ptr()];
    // SAFETY: `values` holds 2 valid `CFNumberRef`s, and the callback table is the standard system
    // `kCFTypeArrayCallBacks`.
    let arr_ptr: CfArrayRef = unsafe {
        cf_array_create(
            K_CF_ALLOCATOR_DEFAULT,
            values.as_ptr(),
            2,
            (&raw const K_CF_TYPE_ARRAY_CALL_BACKS).cast::<c_void>(),
        )
    };
    let Some(array) = CfRef::from_owned(arr_ptr) else {
        return -1;
    };
    // SAFETY: system static property key constants are read-only.
    let key = unsafe { K_VT_COMP_PROP_DATA_RATE_LIMITS };
    vt_set_property(session, key, array.as_ptr())
}

/// Maps the policy layer `VtColorimetry` to the three CoreVideo VUI constant pointers
/// `(primaries, transfer, matrix)`.
pub fn vt_colorimetry_refs(colorimetry: VtColorimetry) -> (CfStringRef, CfStringRef, CfStringRef) {
    // SAFETY: read-only system framework static constants.
    unsafe {
        let primaries = match colorimetry.primaries {
            VtColorPrimaries::ItuR709 => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2,
            VtColorPrimaries::SmpteC => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C,
            VtColorPrimaries::ItuR2020 => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020,
        };
        let transfer = match colorimetry.transfer {
            VtTransferFunction::ItuR709 => K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2,
            VtTransferFunction::SmpteSt2084Pq => {
                K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ
            }
        };
        let matrix = match colorimetry.matrix {
            VtYCbCrMatrix::ItuR709 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2,
            VtYCbCrMatrix::ItuR601 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4,
            VtYCbCrMatrix::ItuR2020 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020,
        };
        (primaries, transfer, matrix)
    }
}
