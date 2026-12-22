//! Low-level CoreAudio/CoreFoundation FFI, property reads/writes and stable device identity
//! resolution.
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_char, c_void},
    mem::size_of,
    ptr,
};

use super::super::{
    MacChannelValue, is_valid_core_audio_device_uid, parse_stream_configuration_channel_count,
};
use crate::error::InfraError;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
pub(super) const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = fourcc(b"dOut");
pub(super) const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE: u32 = fourcc(b"uidd");
pub(super) const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = fourcc(b"uid ");
pub(super) const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = fourcc(b"lnam");
pub(super) const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: u32 = fourcc(b"slay");
pub(super) const K_AUDIO_DEVICE_PROPERTY_MUTE: u32 = fourcc(b"mute");
pub(super) const K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR: u32 = fourcc(b"volm");
pub(super) const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = fourcc(b"glob");
pub(super) const K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT: u32 = fourcc(b"outp");
pub(super) const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
pub(super) const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

const fn fourcc(bytes: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*bytes)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct AudioBuffer {
    _m_number_channels: u32,
    _m_data_byte_size: u32,
    _m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    _m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(object_id: u32, address: *const AudioObjectPropertyAddress) -> u8;
    fn AudioObjectIsPropertySettable(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        out_is_settable: *mut u8,
    ) -> i32;
    fn AudioObjectGetPropertyDataSize(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);
}

pub(super) const fn address(selector: u32, scope: u32, element: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    }
}

/// Reads a `u32` device property.
pub(super) fn get_u32(device_id: u32, address: &AudioObjectPropertyAddress) -> Result<u32, i32> {
    let mut value: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the property address is a known 4-byte integer property, and the output buffer
    // matches the declared length.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            address,
            0,
            ptr::null(),
            &mut size,
            (&mut value as *mut u32).cast::<c_void>(),
        )
    };
    if rc == 0 && size == size_of::<u32>() as u32 {
        Ok(value)
    } else {
        Err(rc)
    }
}

/// Reads an `f32` device property.
pub(super) fn get_f32(device_id: u32, address: &AudioObjectPropertyAddress) -> Result<f32, i32> {
    let mut value: f32 = 0.0;
    let mut size = size_of::<f32>() as u32;
    // SAFETY: the property address is a known 4-byte float scalar property, and the output buffer
    // matches the declared length.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            address,
            0,
            ptr::null(),
            &mut size,
            (&mut value as *mut f32).cast::<c_void>(),
        )
    };
    if rc == 0 && size == size_of::<f32>() as u32 && value.is_finite() {
        Ok(value)
    } else {
        Err(rc)
    }
}

/// Converts a CFStringRef into a UTF-8 Rust string.
fn cf_string_to_string(cf: *const c_void) -> Option<String> {
    let mut buffer = [0i8; 512];
    // SAFETY: `cf` is a valid CFStringRef, and the buffer is owned exclusively by this stack frame
    // with its real length passed.
    let ok = unsafe {
        CFStringGetCString(
            cf,
            buffer.as_mut_ptr(),
            buffer.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: CFStringGetCString guarantees NUL termination on success.
    let cstr = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) };
    Some(cstr.to_string_lossy().into_owned())
}

/// Reads a global scope CFString property (device UID / name).
pub(super) fn get_cf_string_property(device_id: u32, selector: u32) -> Result<String, InfraError> {
    let addr = address(
        selector,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut cf: *const c_void = ptr::null();
    let mut size = size_of::<*const c_void>() as u32;
    // SAFETY: the output buffer is a CFStringRef pointer, with a size matching the property type.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut cf as *mut *const c_void).cast::<c_void>(),
        )
    };
    if rc != 0 || cf.is_null() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to read CoreAudio device property {selector:#x} (OSStatus={rc})"
            ),
        });
    }
    let text = cf_string_to_string(cf);
    // SAFETY: the CFString returned by the property read is owned by this function and must be
    // released after conversion.
    unsafe { CFRelease(cf) };
    text.ok_or_else(|| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("Failed to decode the text of CoreAudio device property {selector:#x}"),
    })
}

/// Reads the system default output device `AudioDeviceID`.
pub(super) fn default_output_device_id() -> Result<u32, InfraError> {
    let addr = address(
        K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut device_id: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: queries the default output device ID of the system root audio object, with a matching
    // output buffer size.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut device_id as *mut u32).cast::<c_void>(),
        )
    };
    if rc != 0 || device_id == 0 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to get the macOS default audio output device (OSStatus={rc}, device_id={device_id})"
            ),
        });
    }
    Ok(device_id)
}

/// Resolves a stable device UID exactly back to an `AudioDeviceID` through
/// `kAudioHardwarePropertyTranslateUIDToDevice`.
pub(super) fn translate_uid_to_device_id(uid: &str) -> Result<u32, InfraError> {
    if !is_valid_core_audio_device_uid(uid) {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "The device UID is empty or invalid; refusing to query the CoreAudio device"
                .to_owned(),
        });
    }
    let c_uid = CString::new(uid).map_err(|_| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "The device UID contains an illegal NUL byte".to_owned(),
    })?;
    // SAFETY: creates a UTF-8 CFString from a legal C string.
    let cf = unsafe {
        CFStringCreateWithCString(ptr::null(), c_uid.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    };
    if cf.is_null() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "Failed to create the CFString for the device UID".to_owned(),
        });
    }
    let addr = address(
        K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut device_id: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the qualifier passes a CFStringRef pointer, and the output buffer is an
    // AudioDeviceID.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            size_of::<*const c_void>() as u32,
            (&cf as *const *const c_void).cast::<c_void>(),
            &mut size,
            (&mut device_id as *mut u32).cast::<c_void>(),
        )
    };
    // SAFETY: releases the local CFString after the query completes.
    unsafe { CFRelease(cf) };
    if rc != 0 || device_id == 0 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to resolve the AudioDeviceID from the saved device UID ({uid}) (OSStatus={rc}); refusing to blindly change the current default output device"
            ),
        });
    }
    Ok(device_id)
}

/// Enumerates the real total output channel count through
/// `kAudioDevicePropertyStreamConfiguration`, replacing the historical hardcoded 0/1/2.
pub(super) fn output_channel_count(device_id: u32) -> Result<u32, InfraError> {
    let addr = address(
        K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
        K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut size: u32 = 0;
    // SAFETY: read-only query of the property data size.
    let rc = unsafe { AudioObjectGetPropertyDataSize(device_id, &addr, 0, ptr::null(), &mut size) };
    if rc != 0 || size < 4 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to query the CoreAudio StreamConfiguration size (OSStatus={rc}, size={size})"
            ),
        });
    }
    let mut bytes = vec![0u8; size as usize];
    let mut io_size = size;
    // SAFETY: the buffer length comes from the previous query, reading the output stream layout.
    let rc = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut io_size,
            bytes.as_mut_ptr().cast::<c_void>(),
        )
    };
    if rc != 0 || io_size < 4 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "Failed to read the CoreAudio StreamConfiguration (OSStatus={rc}, size={io_size})"
            ),
        });
    }
    let offset = std::mem::offset_of!(AudioBufferList, m_buffers);
    let stride = size_of::<AudioBuffer>();
    parse_stream_configuration_channel_count(&bytes, io_size as usize, offset, stride)
}

/// Returns whether an integer/float property on the given element is both readable and writable.
pub(super) fn property_readable_writable(device_id: u32, selector: u32, element: u32) -> bool {
    let addr = address(selector, K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT, element);
    // SAFETY: read-only property existence and settability check.
    if unsafe { AudioObjectHasProperty(device_id, &addr) } == 0 {
        return false;
    }
    let mut settable: u8 = 0;
    // SAFETY: the settability query only writes the local `settable`.
    let rc = unsafe { AudioObjectIsPropertySettable(device_id, &addr, &mut settable) };
    if rc != 0 || settable == 0 {
        return false;
    }
    if selector == K_AUDIO_DEVICE_PROPERTY_MUTE {
        get_u32(device_id, &addr).is_ok()
    } else {
        get_f32(device_id, &addr).is_ok()
    }
}

/// Writes back the mute flag or volume scalar value of a single element.
pub(super) fn write_channel(
    device_id: u32,
    element: u32,
    value: MacChannelValue,
) -> Result<(), InfraError> {
    match value {
        MacChannelValue::Mute(muted) => {
            let addr = address(
                K_AUDIO_DEVICE_PROPERTY_MUTE,
                K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            );
            let target: u32 = u32::from(muted);
            // SAFETY: writes the 4-byte mute flag, with matching address and buffer types.
            let rc = unsafe {
                AudioObjectSetPropertyData(
                    device_id,
                    &addr,
                    0,
                    ptr::null(),
                    size_of::<u32>() as u32,
                    (&target as *const u32).cast::<c_void>(),
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "CoreAudio failed to set mute (element={element}, muted={muted}) (OSStatus={rc})"
                    ),
                })
            }
        }
        MacChannelValue::VolumeScalar(volume) => {
            let addr = address(
                K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
                K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            );
            let target: f32 = volume.clamp(0.0, 1.0);
            // SAFETY: writes the 4-byte volume scalar, with matching address and buffer types.
            let rc = unsafe {
                AudioObjectSetPropertyData(
                    device_id,
                    &addr,
                    0,
                    ptr::null(),
                    size_of::<f32>() as u32,
                    (&target as *const f32).cast::<c_void>(),
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "CoreAudio failed to set the volume scalar (element={element}, volume={target:.4}) (OSStatus={rc})"
                    ),
                })
            }
        }
    }
}
