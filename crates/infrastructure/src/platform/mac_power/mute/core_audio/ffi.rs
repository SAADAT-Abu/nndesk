//! CoreAudio/CoreFoundation 底层 FFI、属性读写与稳定设备身份解析。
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

/// 读取一个 `u32` 设备属性。
pub(super) fn get_u32(device_id: u32, address: &AudioObjectPropertyAddress) -> Result<u32, i32> {
    let mut value: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: 属性地址来自已知 4 字节整型属性，输出缓冲区与声明长度匹配。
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

/// 读取一个 `f32` 设备属性。
pub(super) fn get_f32(device_id: u32, address: &AudioObjectPropertyAddress) -> Result<f32, i32> {
    let mut value: f32 = 0.0;
    let mut size = size_of::<f32>() as u32;
    // SAFETY: 属性地址来自已知 4 字节浮点标量属性，输出缓冲区与声明长度匹配。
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

/// 将 CFStringRef 转为 UTF-8 Rust 字符串。
fn cf_string_to_string(cf: *const c_void) -> Option<String> {
    let mut buffer = [0i8; 512];
    // SAFETY: `cf` 为有效 CFStringRef，缓冲区由本栈帧独占并传入真实长度。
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
    // SAFETY: CFStringGetCString 成功时保证以 NUL 结尾。
    let cstr = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) };
    Some(cstr.to_string_lossy().into_owned())
}

/// 读取全局作用域 CFString 属性（设备 UID / 名称）。
pub(super) fn get_cf_string_property(device_id: u32, selector: u32) -> Result<String, InfraError> {
    let addr = address(
        selector,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut cf: *const c_void = ptr::null();
    let mut size = size_of::<*const c_void>() as u32;
    // SAFETY: 输出缓冲区为 CFStringRef 指针，大小与属性类型一致。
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
            reason: format!("读取 CoreAudio 设备属性 {selector:#x} 失败（OSStatus={rc}）"),
        });
    }
    let text = cf_string_to_string(cf);
    // SAFETY: 属性读取返回的 CFString 由本函数拥有，转换后必须释放。
    unsafe { CFRelease(cf) };
    text.ok_or_else(|| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("CoreAudio 设备属性 {selector:#x} 文本解码失败"),
    })
}

/// 读取系统默认输出设备 `AudioDeviceID`。
pub(super) fn default_output_device_id() -> Result<u32, InfraError> {
    let addr = address(
        K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut device_id: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: 查询系统根音频对象的默认输出设备 ID，输出缓冲区大小匹配。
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
                "获取 macOS 默认音频输出设备失败（OSStatus={rc}, device_id={device_id}）"
            ),
        });
    }
    Ok(device_id)
}

/// 通过 `kAudioHardwarePropertyTranslateUIDToDevice` 将稳定设备 UID 精确解析回 `AudioDeviceID`。
pub(super) fn translate_uid_to_device_id(uid: &str) -> Result<u32, InfraError> {
    if !is_valid_core_audio_device_uid(uid) {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "设备 UID 为空或无效，拒绝查询 CoreAudio 设备".to_owned(),
        });
    }
    let c_uid = CString::new(uid).map_err(|_| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: "设备 UID 包含非法 NUL 字节".to_owned(),
    })?;
    // SAFETY: 由合法 C 字符串创建 UTF-8 CFString。
    let cf = unsafe {
        CFStringCreateWithCString(ptr::null(), c_uid.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    };
    if cf.is_null() {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: "创建设备 UID 的 CFString 失败".to_owned(),
        });
    }
    let addr = address(
        K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut device_id: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: qualifier 传入 CFStringRef 指针，输出缓冲区为 AudioDeviceID。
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
    // SAFETY: 查询完成后释放本地 CFString。
    unsafe { CFRelease(cf) };
    if rc != 0 || device_id == 0 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "按保存的设备 UID（{uid}）解析 AudioDeviceID 失败（OSStatus={rc}）；拒绝盲改当前默认输出设备"
            ),
        });
    }
    Ok(device_id)
}

/// 通过 `kAudioDevicePropertyStreamConfiguration` 枚举真实输出通道总数，替代历史硬编码 0/1/2。
pub(super) fn output_channel_count(device_id: u32) -> Result<u32, InfraError> {
    let addr = address(
        K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
        K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
        K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    );
    let mut size: u32 = 0;
    // SAFETY: 只读查询属性数据大小。
    let rc = unsafe { AudioObjectGetPropertyDataSize(device_id, &addr, 0, ptr::null(), &mut size) };
    if rc != 0 || size < 4 {
        return Err(InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!(
                "查询 CoreAudio StreamConfiguration 大小失败（OSStatus={rc}, size={size}）"
            ),
        });
    }
    let mut bytes = vec![0u8; size as usize];
    let mut io_size = size;
    // SAFETY: 缓冲区长度来自上一查询，读取输出流布局。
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
                "读取 CoreAudio StreamConfiguration 失败（OSStatus={rc}, size={io_size}）"
            ),
        });
    }
    let offset = std::mem::offset_of!(AudioBufferList, m_buffers);
    let stride = size_of::<AudioBuffer>();
    parse_stream_configuration_channel_count(&bytes, io_size as usize, offset, stride)
}

/// 判断指定元素上的整型/浮点属性是否同时可读且可写。
pub(super) fn property_readable_writable(device_id: u32, selector: u32, element: u32) -> bool {
    let addr = address(selector, K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT, element);
    // SAFETY: 只读属性存在性与可写性检查。
    if unsafe { AudioObjectHasProperty(device_id, &addr) } == 0 {
        return false;
    }
    let mut settable: u8 = 0;
    // SAFETY: 可写性查询只写本地 `settable`。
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

/// 写回单个元素的静音标志或音量标量值。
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
            // SAFETY: 写入 4 字节静音标志，地址与缓冲区类型匹配。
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
                        "CoreAudio 设置静音（element={element}, muted={muted}）失败（OSStatus={rc}）"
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
            // SAFETY: 写入 4 字节音量标量，地址与缓冲区类型匹配。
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
                        "CoreAudio 设置音量标量（element={element}, volume={target:.4}）失败（OSStatus={rc}）"
                    ),
                })
            }
        }
    }
}
