//! NVIDIA NVENC v12.0 native C ABI binding layer that loads `nvEncodeAPI64.dll` dynamically at
//! runtime.
//!
//! The closed-source SDK is not linked statically (staying `GPL-3.0-or-later` friendly with zero
//! external DLL dependencies);
//! every struct size, field offset and bitfield mask matches MSVC x64 `nvEncodeAPI.h` (v12.0) byte
//! for byte.
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    mem::size_of,
    ptr,
    sync::{Mutex, OnceLock},
};

use nndesk_application::AppError;
use windows::core::GUID;

/// NVENC API v12.0 version number (`12 | (0 << 24)`).
pub const NVENCAPI_VERSION: u32 = 12;
/// NVENC infinite GOP length constant (keyframes are triggered on demand through `FORCEIDR`).
pub const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

/// NVENC struct version macro output constants (all exactly matching the v12.0 header).
pub const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = 0x7002_000C;
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = 0x7001_000C;
pub const NV_ENC_CAPS_PARAM_VER: u32 = 0x7001_000C;
pub const NV_ENC_PRESET_CONFIG_VER: u32 = 0xF004_000C;
pub const NV_ENC_CONFIG_VER: u32 = 0xF008_000C;
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = 0xF005_000C;
pub const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = 0xF001_000C;
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = 0x7001_000C;
pub const NV_ENC_REGISTER_RESOURCE_VER: u32 = 0x7004_000C;
pub const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = 0x7004_000C;
pub const NV_ENC_PIC_PARAMS_VER: u32 = 0xF006_000C;
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = 0x7002_000C;

/// NVENC status code: `NV_ENC_SUCCESS`.
pub const NV_ENC_SUCCESS: u32 = 0;

/// NVENC device/resource/buffer format and control enum constants.
pub const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_IMAGE: u32 = 0;

pub const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x1;
pub const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x1_0000;
pub const NV_ENC_BUFFER_FORMAT_AYUV: u32 = 0x400_0000;

pub const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
pub const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;

pub const NV_ENC_PARAMS_RC_VBR: u32 = 1;
pub const NV_ENC_PARAMS_RC_CBR: u32 = 2;
pub const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
pub const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 1;
pub const NV_ENC_TWO_PASS_FULL_RESOLUTION: u32 = 2;

pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
pub const NV_ENC_PIC_TYPE_IDR: u32 = 3;
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CABAC: u32 = 1;

/// NVENC capability query keys.
pub const NV_ENC_CAPS_SUPPORT_CABAC: u32 = 7;
pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub const NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE: u32 = 26;
pub const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;

/// VUI color space constants (BT.709 / BT.2020 PQ).
pub const NV_ENC_VUI_COLOR_PRIMARIES_BT709: u32 = 1;
pub const NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709: u32 = 1;
pub const NV_ENC_VUI_MATRIX_COEFFS_BT709: u32 = 1;

/// Codec, Profile and low-latency preset GUID constants.
pub const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
    0x6bc8_2762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
pub const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
    0x790c_dc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
pub const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = GUID::from_values(
    0xbfd6_f8e7,
    0x233c,
    0x4341,
    [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
);
pub const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID::from_values(
    0xe7cb_c309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID::from_values(
    0x7ac6_63cb,
    0xa598,
    0x4960,
    [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
);
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_values(
    0xb514_c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);
pub const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_values(
    0xfa4d_2b6c,
    0x3a5b,
    0x411a,
    [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
);
pub const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID::from_values(
    0x51ec_32b5,
    0x1b4c,
    0x453c,
    [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);
pub const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
    0xfc0a_8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);
pub const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_values(
    0x3685_0110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
pub const NV_ENC_PRESET_P4_GUID: GUID = GUID::from_values(
    0x90a7_b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
);

/// Zero-initialized NVENC C ABI struct container aligned to 8 bytes, providing bounds-checked exact
/// offset reads and writes.
#[repr(C, align(8))]
#[derive(Clone)]
pub struct NvEncBuf<const N: usize> {
    bytes: [u8; N],
}

impl<const N: usize> NvEncBuf<N> {
    /// Creates a zero-initialized ABI buffer with the given struct version number (at offset 0).
    pub fn with_version(version: u32) -> Self {
        let mut buf = Self { bytes: [0u8; N] };
        buf.write_u32(0, version);
        buf
    }

    /// Returns the immutable raw byte pointer for FFI calls to read.
    pub fn as_ptr(&self) -> *const c_void {
        self.bytes.as_ptr().cast()
    }

    /// Returns the mutable raw byte pointer for FFI calls to write.
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.bytes.as_mut_ptr().cast()
    }

    /// Returns a reference to the internal byte slice (for copying nested structs, such as
    /// `presetCfg`).
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns a reference to the internal mutable byte slice.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Writes a `u32` (little-endian) at byte offset `offset`.
    pub fn write_u32(&mut self, offset: usize, val: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// Reads a `u32` (little-endian) at byte offset `offset`.
    pub fn read_u32(&self, offset: usize) -> u32 {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&self.bytes[offset..offset + 4]);
        u32::from_le_bytes(raw)
    }

    /// Writes an `i32` (little-endian) at byte offset `offset`.
    pub fn write_i32(&mut self, offset: usize, val: i32) {
        self.bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// Writes a single byte `u8` at byte offset `offset`.
    pub fn write_u8(&mut self, offset: usize, val: u8) {
        self.bytes[offset] = val;
    }

    /// Writes a `u64` (little-endian) at byte offset `offset`.
    pub fn write_u64(&mut self, offset: usize, val: u64) {
        self.bytes[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    /// Writes a pointer value (8 bytes on x64) at byte offset `offset`.
    pub fn write_ptr(&mut self, offset: usize, val: *const c_void) {
        let addr = val as usize;
        let bytes = addr.to_ne_bytes();
        self.bytes[offset..offset + size_of::<usize>()].copy_from_slice(&bytes);
    }

    /// Reads a pointer value at byte offset `offset`.
    pub fn read_ptr(&self, offset: usize) -> *mut c_void {
        let mut raw = [0u8; size_of::<usize>()];
        raw.copy_from_slice(&self.bytes[offset..offset + size_of::<usize>()]);
        usize::from_ne_bytes(raw) as *mut c_void
    }

    /// Writes a Windows `GUID` (16 bytes) at byte offset `offset`.
    pub fn write_guid(&mut self, offset: usize, guid: GUID) {
        // SAFETY: `GUID` is a 16-byte plain data POD struct, so writing it byte-wise into
        // `bytes[offset..offset+16]` is safe.
        unsafe {
            ptr::copy_nonoverlapping(
                (&guid as *const GUID).cast::<u8>(),
                self.bytes.as_mut_ptr().add(offset),
                size_of::<GUID>(),
            );
        }
    }

    /// Updates the 32-bit bitfield word at `offset` by bit mask: clears the `mask` bits first, then
    /// ORs in `bits`.
    pub fn update_bits_u32(&mut self, offset: usize, mask: u32, bits: u32) {
        let cur = self.read_u32(offset);
        self.write_u32(offset, (cur & !mask) | (bits & mask));
    }
}

/// NVENC function pointer signature definitions.
pub type FnCreateInstance = unsafe extern "system" fn(*mut c_void) -> u32;
pub type FnOpenEncodeSessionEx = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> u32;
pub type FnGetEncodeGuidCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
pub type FnGetEncodeGuids = unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> u32;
pub type FnGetEncodeCaps =
    unsafe extern "system" fn(*mut c_void, GUID, *mut c_void, *mut c_int) -> u32;
pub type FnGetEncodePresetConfigEx =
    unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut c_void) -> u32;
pub type FnInitializeEncoder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnReconfigureEncoder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnCreateBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnDestroyBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnRegisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnMapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnEncodePicture = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnLockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;
pub type FnGetLastErrorString = unsafe extern "system" fn(*mut c_void) -> *const c_char;

/// Process-wide function table of the dynamically resolved `nvEncodeAPI64.dll` (a singleton loaded
/// only once, with zero extra external dependencies).
pub struct NvEncodeApi {
    pub driver_max_version: u32,
    create_instance: FnCreateInstance,
    instance_lock: Mutex<()>,
    pub open_encode_session_ex: FnOpenEncodeSessionEx,
    pub get_encode_guid_count: FnGetEncodeGuidCount,
    pub get_encode_guids: FnGetEncodeGuids,
    pub get_encode_caps: FnGetEncodeCaps,
    pub get_encode_preset_config_ex: FnGetEncodePresetConfigEx,
    pub initialize_encoder: FnInitializeEncoder,
    pub reconfigure_encoder: FnReconfigureEncoder,
    pub create_bitstream_buffer: FnCreateBitstreamBuffer,
    pub destroy_bitstream_buffer: FnDestroyBitstreamBuffer,
    pub register_resource: FnRegisterResource,
    pub unregister_resource: FnUnregisterResource,
    pub map_input_resource: FnMapInputResource,
    pub unmap_input_resource: FnUnmapInputResource,
    pub encode_picture: FnEncodePicture,
    pub lock_bitstream: FnLockBitstream,
    pub unlock_bitstream: FnUnlockBitstream,
    pub destroy_encoder: FnDestroyEncoder,
    pub get_last_error_string: Option<FnGetLastErrorString>,
}

// SAFETY: `NvEncodeApi` only stores DLL export function pointers resident for the process lifetime,
// safe to read across threads.
unsafe impl Send for NvEncodeApi {}
// SAFETY: as above, every function pointer is a read-only value that can be shared safely across
// threads.
unsafe impl Sync for NvEncodeApi {}

static NVENC_API: OnceLock<Result<NvEncodeApi, String>> = OnceLock::new();

impl NvEncodeApi {
    /// Re-declares the v12.0 function table version to `nvEncodeAPI64.dll`.
    ///
    /// Root cause: if a Windows Media Foundation NVIDIA MFT (`nvEncMFTEncoder.dll`) was ever
    /// activated in the same process,
    /// that MFT calls `NvEncodeAPICreateInstance` with the driver's highest version (such as
    /// v13.1), overwriting the DLL's global version state,
    /// so a later native v12.0 `nvEncOpenEncodeSessionEx` reports
    /// `NV_ENC_ERR_INVALID_VERSION (15)`;
    /// refreshing the v12.0 instance once under a lock before creating the session makes it fully
    /// immune to interference from mixed MFT calls.
    pub(crate) fn refresh_v12_instance(&self) {
        let _guard = self
            .instance_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fn_list = NvEncBuf::<2552>::with_version(NV_ENCODE_API_FUNCTION_LIST_VER);
        // SAFETY: the size and version of `fn_list` strictly match the v12.0 ABI.
        let _ = unsafe { (self.create_instance)(fn_list.as_mut_ptr()) };
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
}

/// Loads the local `nvEncodeAPI64.dll` dynamically and initializes the NVENC v12.0 function table
/// (cached per process).
pub fn load_nvenc_api() -> Result<&'static NvEncodeApi, AppError> {
    let cached = NVENC_API.get_or_init(load_nvenc_api_once);
    cached.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// Only probes whether `nvEncodeAPI64.dll` exists and supports NVENC v12.0+ (without creating a
/// hardware session).
pub fn is_native_nvenc_dll_available() -> bool {
    load_nvenc_api().is_ok()
}

/// Formats an NVENC error code and an optional driver diagnostic string into a clear `AppError`
/// (only called by the crate-internal FFI layer).
pub(crate) fn nvenc_err(
    api: &NvEncodeApi,
    session: *mut c_void,
    op: &str,
    status: u32,
) -> AppError {
    let detail = if !session.is_null()
        && let Some(get_err) = api.get_last_error_string
    {
        // SAFETY: `session` is non-null and created by `nvEncOpenEncodeSessionEx`, and the returned
        // pointer points at a C string inside the driver.
        let ptr = unsafe { get_err(session) };
        if ptr.is_null() {
            String::new()
        } else {
            // SAFETY: a non-null NUL-terminated driver error string.
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .trim_start_matches(':')
                .trim()
                .to_owned()
        }
    } else {
        String::new()
    };
    let name = nvenc_status_name(status);
    if detail.is_empty() {
        AppError::Media(format!("NVENC {op} failed: {name} ({status})"))
    } else {
        AppError::Media(format!("NVENC {op} failed: {name} ({status}) - {detail}"))
    }
}

/// Translates common NVENC status codes into readable symbol names.
pub fn nvenc_status_name(status: u32) -> &'static str {
    match status {
        0 => "NV_ENC_SUCCESS",
        1 => "NV_ENC_ERR_NO_ENCODE_DEVICE",
        2 => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
        3 => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
        4 => "NV_ENC_ERR_INVALID_DEVICE",
        5 => "NV_ENC_ERR_DEVICE_NOT_EXIST",
        6 => "NV_ENC_ERR_INVALID_PTR",
        7 => "NV_ENC_ERR_INVALID_EVENT",
        8 => "NV_ENC_ERR_INVALID_PARAM",
        9 => "NV_ENC_ERR_INVALID_CALL",
        10 => "NV_ENC_ERR_OUT_OF_MEMORY",
        11 => "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
        12 => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        15 => "NV_ENC_ERR_INVALID_VERSION",
        16 => "NV_ENC_ERR_MAP_FAILED",
        17 => "NV_ENC_ERR_NEED_MORE_INPUT",
        18 => "NV_ENC_ERR_ENCODER_BUSY",
        20 => "NV_ENC_ERR_GENERIC",
        23 => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
        24 => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
        25 => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
        _ => "NV_ENC_ERR_UNKNOWN",
    }
}

/// Runs the single DLL load and `NvEncodeAPICreateInstance` function table extraction.
fn load_nvenc_api_once() -> Result<NvEncodeApi, String> {
    if !cfg!(target_arch = "x86_64") {
        return Err("Native NVENC FFI only supports the Windows x86_64 architecture".to_owned());
    }
    let dll_name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
    // SAFETY: loads the `nvEncodeAPI64.dll` that ships with the NVIDIA driver in the system
    // directory (resident until process exit, never unloaded).
    let module = unsafe { LoadLibraryW(dll_name.as_ptr()) };
    if module.is_null() {
        return Err(
            "nvEncodeAPI64.dll not detected (not an NVIDIA GPU or no driver installed)".to_owned(),
        );
    }

    type FnGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> u32;

    let max_ver_ptr = load_symbol(module, c"NvEncodeAPIGetMaxSupportedVersion")?;
    let create_ptr = load_symbol(module, c"NvEncodeAPICreateInstance")?;
    // SAFETY: symbol names strictly match the official exported function prototypes of the NVIDIA
    // NVENC DLL.
    let get_max_ver: FnGetMaxSupportedVersion = unsafe { std::mem::transmute(max_ver_ptr) };
    let create_instance: FnCreateInstance = unsafe { std::mem::transmute(create_ptr) };

    let mut max_ver = 0u32;
    // SAFETY: queries the highest NVENC API version the driver supports (encoded as
    // `(major << 4) | minor`).
    let ver_status = unsafe { get_max_ver(&mut max_ver) };
    if ver_status != NV_ENC_SUCCESS {
        return Err(format!(
            "NvEncodeAPIGetMaxSupportedVersion failed: {ver_status}"
        ));
    }
    let major = max_ver >> 4;
    if major < 12 {
        return Err(format!(
            "The NVIDIA driver's highest NVENC version {major}.{} is lower than the required 12.0; falling back to the MF hardware encoder automatically",
            max_ver & 0x0F
        ));
    }

    // Exact size of `NV_ENCODE_API_FUNCTION_LIST` is 2552 bytes (MSVC x64).
    let mut fn_list = NvEncBuf::<2552>::with_version(NV_ENCODE_API_FUNCTION_LIST_VER);
    // SAFETY: the `NV_ENCODE_API_FUNCTION_LIST` passed with the exact version and size gets its
    // function pointer table filled by the driver.
    let status = unsafe { create_instance(fn_list.as_mut_ptr()) };
    if status != NV_ENC_SUCCESS {
        return Err(format!("NvEncodeAPICreateInstance failed: {status}"));
    }

    let load_fn = |off: usize, name: &str| -> Result<*const c_void, String> {
        let p = fn_list.read_ptr(off) as *const c_void;
        if p.is_null() {
            Err(format!(
                "The NVENC function table is missing a required entry: {name}"
            ))
        } else {
            Ok(p)
        }
    };

    // SAFETY: every offset was verified by measurement against MSVC x64 `nvEncodeAPI.h` v12.0, and
    // non-null pointers are converted to the matching `extern "system"` function pointers.
    unsafe {
        let get_err_ptr = fn_list.read_ptr(304) as *const c_void;
        Ok(NvEncodeApi {
            driver_max_version: max_ver,
            create_instance,
            instance_lock: Mutex::new(()),
            get_encode_guid_count: std::mem::transmute::<*const c_void, FnGetEncodeGuidCount>(
                load_fn(16, "nvEncGetEncodeGUIDCount")?,
            ),
            get_encode_guids: std::mem::transmute::<*const c_void, FnGetEncodeGuids>(load_fn(
                40,
                "nvEncGetEncodeGUIDs",
            )?),
            get_encode_caps: std::mem::transmute::<*const c_void, FnGetEncodeCaps>(load_fn(
                64,
                "nvEncGetEncodeCaps",
            )?),
            initialize_encoder: std::mem::transmute::<*const c_void, FnInitializeEncoder>(load_fn(
                96,
                "nvEncInitializeEncoder",
            )?),
            create_bitstream_buffer: std::mem::transmute::<*const c_void, FnCreateBitstreamBuffer>(
                load_fn(120, "nvEncCreateBitstreamBuffer")?,
            ),
            destroy_bitstream_buffer: std::mem::transmute::<*const c_void, FnDestroyBitstreamBuffer>(
                load_fn(128, "nvEncDestroyBitstreamBuffer")?,
            ),
            encode_picture: std::mem::transmute::<*const c_void, FnEncodePicture>(load_fn(
                136,
                "nvEncEncodePicture",
            )?),
            lock_bitstream: std::mem::transmute::<*const c_void, FnLockBitstream>(load_fn(
                144,
                "nvEncLockBitstream",
            )?),
            unlock_bitstream: std::mem::transmute::<*const c_void, FnUnlockBitstream>(load_fn(
                152,
                "nvEncUnlockBitstream",
            )?),
            map_input_resource: std::mem::transmute::<*const c_void, FnMapInputResource>(load_fn(
                208,
                "nvEncMapInputResource",
            )?),
            unmap_input_resource: std::mem::transmute::<*const c_void, FnUnmapInputResource>(
                load_fn(216, "nvEncUnmapInputResource")?,
            ),
            destroy_encoder: std::mem::transmute::<*const c_void, FnDestroyEncoder>(load_fn(
                224,
                "nvEncDestroyEncoder",
            )?),
            open_encode_session_ex: std::mem::transmute::<*const c_void, FnOpenEncodeSessionEx>(
                load_fn(240, "nvEncOpenEncodeSessionEx")?,
            ),
            register_resource: std::mem::transmute::<*const c_void, FnRegisterResource>(load_fn(
                248,
                "nvEncRegisterResource",
            )?),
            unregister_resource: std::mem::transmute::<*const c_void, FnUnregisterResource>(
                load_fn(256, "nvEncUnregisterResource")?,
            ),
            reconfigure_encoder: std::mem::transmute::<*const c_void, FnReconfigureEncoder>(
                load_fn(264, "nvEncReconfigureEncoder")?,
            ),
            get_last_error_string: if get_err_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*const c_void, FnGetLastErrorString>(
                    get_err_ptr,
                ))
            },
            get_encode_preset_config_ex: std::mem::transmute::<
                *const c_void,
                FnGetEncodePresetConfigEx,
            >(load_fn(
                320,
                "nvEncGetEncodePresetConfigEx",
            )?),
        })
    }
}

/// Resolves the address of the given ASCII export symbol from the loaded DLL module.
fn load_symbol(module: *mut c_void, name: &CStr) -> Result<*const c_void, String> {
    // SAFETY: `module` was returned successfully by `LoadLibraryW`, and `name` is a valid
    // NUL-terminated C string.
    let ptr = unsafe { GetProcAddress(module, name.as_ptr()) };
    if ptr.is_null() {
        Err(format!(
            "nvEncodeAPI64.dll is missing the exported symbol {:?}",
            name.to_string_lossy()
        ))
    } else {
        Ok(ptr)
    }
}
