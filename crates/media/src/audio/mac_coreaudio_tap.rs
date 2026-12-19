//! macOS 14.2+ CoreAudio Process Tap 系统级音频采集器：
//! 通过 `CATapDescription` + `AudioHardwareCreateProcessTap` + 私有聚合设备 + 实时 IOProc 回调
//! 捕获全系统输出音频；IOProc 严格零锁、零堆分配、零 ObjC 调用，经单生产单消费（SPSC）
//! 无锁环形缓冲与 C `dispatch_semaphore` 向采集线程低延迟交付；低于 macOS 14.2 时诚实返回不可用。
//!
//! @author kongweiguang

pub use crate::audio::ring_buffer::{LockFreeAudioRingBuffer, SpscConsumer, SpscProducer};

/// CoreAudio Process Tap 最低系统版本要求（macOS 14.2）。
pub const COREAUDIO_TAP_MIN_VERSION: (u32, u32) = (14, 2);

/// 解析 `kern.osproductversion` 字符串（如 `"14.2.1"`、`"15.3"`）为 `(major, minor)`。
pub fn parse_macos_product_version(version_str: &str) -> Option<(u32, u32)> {
    let trimmed = version_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// 判断给定 macOS `(major, minor)` 版本是否满足 CoreAudio Process Tap（14.2+）要求。
pub const fn supports_coreaudio_process_tap(major: u32, minor: u32) -> bool {
    major > COREAUDIO_TAP_MIN_VERSION.0
        || (major == COREAUDIO_TAP_MIN_VERSION.0 && minor >= COREAUDIO_TAP_MIN_VERSION.1)
}

/// CoreAudio LinearPCM 格式标识 `'lpcm'`。
pub const MAC_LINEAR_PCM_FORMAT_ID: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatFlagIsFloat`。
pub const MAC_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsBigEndian`。
pub const MAC_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
/// `kAudioFormatFlagIsNonInterleaved`。
pub const MAC_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
/// 单个 Process Tap 允许的最大声道数（覆盖 7.1）。
pub const MAC_MAX_TAP_CHANNELS: usize = 8;

/// CoreAudio `AudioStreamBasicDescription` 的跨平台纯数据镜像（用于全平台确定性校验测试）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacCoreAudioStreamFormat {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
}

/// 严格校验 CoreAudio ASBD：必须为小端 Float32 LinearPCM、采样率与声道数合法、
/// 且每帧字节数与声道布局一致；返回 `(采样率, 声道数)`。
pub fn validate_coreaudio_stream_format(
    fmt: &MacCoreAudioStreamFormat,
) -> Result<(u32, usize), String> {
    if fmt.format_id != MAC_LINEAR_PCM_FORMAT_ID {
        return Err(format!(
            "CoreAudio 流格式非 LinearPCM（format_id=0x{:08x}）",
            fmt.format_id
        ));
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_FLOAT == 0 {
        return Err("CoreAudio 流格式非 Float32（缺少 IsFloat 标志）".to_owned());
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_BIG_ENDIAN != 0 {
        return Err("CoreAudio 流格式为大端浮点，当前采集端仅支持小端 Float32".to_owned());
    }
    if !fmt.sample_rate.is_finite() || !(8_000.0..=384_000.0).contains(&fmt.sample_rate) {
        return Err(format!("CoreAudio 采样率非法：{}", fmt.sample_rate));
    }
    let channels = fmt.channels_per_frame as usize;
    if channels == 0 || channels > MAC_MAX_TAP_CHANNELS {
        return Err(format!("CoreAudio 声道数非法：{channels}"));
    }
    if fmt.bits_per_channel != 32 {
        return Err(format!(
            "CoreAudio 位深必须为 32-bit Float，实际 {} bit",
            fmt.bits_per_channel
        ));
    }
    let non_interleaved = fmt.format_flags & MAC_FORMAT_FLAG_IS_NON_INTERLEAVED != 0;
    let expected_bytes_per_frame = if non_interleaved {
        4u32
    } else {
        (channels * 4) as u32
    };
    if fmt.bytes_per_frame != expected_bytes_per_frame {
        return Err(format!(
            "CoreAudio bytes_per_frame={} 与 {} 声道布局不匹配（期望 {}）",
            fmt.bytes_per_frame, channels, expected_bytes_per_frame
        ));
    }
    if fmt.frames_per_packet > 0
        && fmt.bytes_per_packet > 0
        && fmt.bytes_per_packet != fmt.frames_per_packet * fmt.bytes_per_frame
    {
        return Err(format!(
            "CoreAudio bytes_per_packet={} 与 frames_per_packet={} × bytes_per_frame={} 不一致",
            fmt.bytes_per_packet, fmt.frames_per_packet, fmt.bytes_per_frame
        ));
    }
    Ok((fmt.sample_rate.round() as u32, channels))
}

/// CoreAudio `AudioBuffer` 描述符的纯数据镜像（用于跨平台校验测试与回调期栈上校验）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacAudioBufferDescriptor {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub is_null: bool,
}

/// 经校验的 `AudioBufferList` 布局：单缓冲交错或多缓冲平面，均携带完整帧数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacAudioBufferLayout {
    Interleaved { frames: usize },
    Planar { frames: usize },
}

/// CoreAudio 缓冲校验错误。所有变体均为紧凑 `Copy`，实时 IOProc 拒绝畸形缓冲时不分配 String。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacAudioBufferError {
    EmptyList,
    InvalidExpectedChannels(usize),
    NullInterleaved,
    InterleavedChannelMismatch {
        actual: u32,
        expected: usize,
    },
    InterleavedPartialFrame {
        bytes: u32,
        frame_bytes: usize,
    },
    EmptyInterleaved,
    PlaneCountMismatch {
        actual: usize,
        expected: usize,
    },
    NullPlane {
        index: usize,
    },
    PlaneChannelMismatch {
        index: usize,
        actual: u32,
    },
    PlanePartialFrame {
        index: usize,
        bytes: u32,
    },
    EmptyPlane {
        index: usize,
    },
    PlaneFrameMismatch {
        index: usize,
        actual: usize,
        expected: usize,
    },
}

impl std::fmt::Display for MacAudioBufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyList => write!(f, "AudioBufferList 不含任何缓冲"),
            Self::InvalidExpectedChannels(ch) => write!(f, "期望声道数非法：{ch}"),
            Self::NullInterleaved => write!(f, "交错 AudioBuffer 数据指针为空"),
            Self::InterleavedChannelMismatch { actual, expected } => write!(
                f,
                "交错 AudioBuffer 声道数 {actual} 与期望 {expected} 不一致"
            ),
            Self::InterleavedPartialFrame { bytes, frame_bytes } => write!(
                f,
                "交错 AudioBuffer 字节数 {bytes} 不是完整帧（{frame_bytes} B）整数倍"
            ),
            Self::EmptyInterleaved => write!(f, "交错 AudioBuffer 为空缓冲"),
            Self::PlaneCountMismatch { actual, expected } => write!(
                f,
                "平面 AudioBuffer 数量 {actual} 与期望声道数 {expected} 不一致，禁止压缩拼接缺失声道"
            ),
            Self::NullPlane { index } => write!(f, "平面 AudioBuffer[{index}] 数据指针为空"),
            Self::PlaneChannelMismatch { index, actual } => {
                write!(f, "平面 AudioBuffer[{index}] 声道数必须为 1，实际 {actual}")
            }
            Self::PlanePartialFrame { index, bytes } => write!(
                f,
                "平面 AudioBuffer[{index}] 字节数 {bytes} 不是 f32 整数倍"
            ),
            Self::EmptyPlane { index } => write!(f, "平面 AudioBuffer[{index}] 为空缓冲"),
            Self::PlaneFrameMismatch {
                index,
                actual,
                expected,
            } => write!(
                f,
                "平面 AudioBuffer[{index}] 帧数 {actual} 与其它声道帧数 {expected} 不一致"
            ),
        }
    }
}

impl std::error::Error for MacAudioBufferError {}

/// 严格校验 `AudioBufferList` 中每个缓冲的声道数与字节大小：
/// 任何缺声道、空指针、非完整帧字节或平面帧数不一致都直接拒绝，绝不静默压缩掉缺失声道。
/// 错误值不持有堆内存，因此同一校验可安全用于实时 IOProc。
pub fn validate_audio_buffer_list(
    buffers: &[MacAudioBufferDescriptor],
    expected_channels: usize,
) -> Result<MacAudioBufferLayout, MacAudioBufferError> {
    if buffers.is_empty() {
        return Err(MacAudioBufferError::EmptyList);
    }
    if expected_channels == 0 || expected_channels > MAC_MAX_TAP_CHANNELS {
        return Err(MacAudioBufferError::InvalidExpectedChannels(
            expected_channels,
        ));
    }
    if buffers.len() == 1 {
        let buf = buffers[0];
        if buf.is_null {
            return Err(MacAudioBufferError::NullInterleaved);
        }
        if buf.number_channels as usize != expected_channels {
            return Err(MacAudioBufferError::InterleavedChannelMismatch {
                actual: buf.number_channels,
                expected: expected_channels,
            });
        }
        let frame_bytes = expected_channels * std::mem::size_of::<f32>();
        if !(buf.data_byte_size as usize).is_multiple_of(frame_bytes) {
            return Err(MacAudioBufferError::InterleavedPartialFrame {
                bytes: buf.data_byte_size,
                frame_bytes,
            });
        }
        let frames = buf.data_byte_size as usize / frame_bytes;
        if frames == 0 {
            return Err(MacAudioBufferError::EmptyInterleaved);
        }
        return Ok(MacAudioBufferLayout::Interleaved { frames });
    }

    if buffers.len() != expected_channels {
        return Err(MacAudioBufferError::PlaneCountMismatch {
            actual: buffers.len(),
            expected: expected_channels,
        });
    }
    let mut expected_frames: Option<usize> = None;
    for (idx, buf) in buffers.iter().enumerate() {
        if buf.is_null {
            return Err(MacAudioBufferError::NullPlane { index: idx });
        }
        if buf.number_channels != 1 {
            return Err(MacAudioBufferError::PlaneChannelMismatch {
                index: idx,
                actual: buf.number_channels,
            });
        }
        if !(buf.data_byte_size as usize).is_multiple_of(std::mem::size_of::<f32>()) {
            return Err(MacAudioBufferError::PlanePartialFrame {
                index: idx,
                bytes: buf.data_byte_size,
            });
        }
        let frames = buf.data_byte_size as usize / std::mem::size_of::<f32>();
        if frames == 0 {
            return Err(MacAudioBufferError::EmptyPlane { index: idx });
        }
        match expected_frames {
            None => expected_frames = Some(frames),
            Some(prev) if prev != frames => {
                return Err(MacAudioBufferError::PlaneFrameMismatch {
                    index: idx,
                    actual: frames,
                    expected: prev,
                });
            }
            Some(_) => {}
        }
    }
    Ok(MacAudioBufferLayout::Planar {
        frames: expected_frames.unwrap_or(0),
    })
}

/// 单调采样时钟时间戳发生器：按已发射采样帧数线性推进，彻底消除网络/调度唤醒抖动导致的突发墙钟时间戳。
#[derive(Clone, Copy, Debug)]
pub struct SampleClockTimestamp {
    epoch_us: u64,
    emitted_frames: u64,
    sample_rate: u32,
    last_timestamp_us: u64,
}

impl SampleClockTimestamp {
    /// 创建指定起始 epoch 与采样率的单调采样时钟。
    pub fn new(epoch_us: u64, sample_rate: u32) -> Self {
        Self {
            epoch_us,
            emitted_frames: 0,
            sample_rate: sample_rate.max(1),
            last_timestamp_us: epoch_us,
        }
    }

    /// 计算并推进下一段 `frames` 每声道帧对应的时间戳（微秒），保证严格单调不回退。
    pub fn next_timestamp(&mut self, frames: u64) -> u64 {
        let delta_us = self.emitted_frames.saturating_mul(1_000_000) / u64::from(self.sample_rate);
        let timestamp = self
            .epoch_us
            .saturating_add(delta_us)
            .max(self.last_timestamp_us);
        self.last_timestamp_us = timestamp;
        self.emitted_frames = self.emitted_frames.saturating_add(frames);
        timestamp
    }

    /// 不连续/重启后以当前墙钟重新锚定 epoch，同时保证新时间戳严格大于此前最后时间戳。
    pub fn resync(&mut self, now_us: u64) {
        let epoch = now_us.max(self.last_timestamp_us.saturating_add(1));
        self.epoch_us = epoch;
        self.emitted_frames = 0;
        self.last_timestamp_us = epoch;
    }

    /// 返回当前单调时钟 epoch（微秒）。
    pub const fn epoch_us(&self) -> u64 {
        self.epoch_us
    }

    /// 返回已发射的每声道采样帧数。
    pub const fn emitted_frames(&self) -> u64 {
        self.emitted_frames
    }
}

/// 将多路非交错（Planar）浮点声道切片零堆分配地交织写入无锁 SPSC 环形缓冲：
/// 用于 CoreAudio Process Tap 聚合设备返回 `number_buffers >= 2` 平面缓冲时避免丢右声道或变调；
/// 仅按完整帧原子提交，环形缓冲空间不足时立即停止并返回实际写入样本数（调用方据此标记不连续）。
pub fn push_planar_audio_to_ring(ring: &mut SpscProducer, planes: &[&[f32]]) -> usize {
    let channel_count = planes.len();
    if channel_count == 0 {
        return 0;
    }
    if channel_count == 1 {
        return ring.push_slice_frames(planes[0], 1);
    }
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 {
        return 0;
    }

    const STACK_SAMPLES: usize = 512;
    let frames_per_chunk = (STACK_SAMPLES / channel_count).max(1);
    let mut stack_buf = [0.0f32; STACK_SAMPLES];
    let mut written_total = 0usize;
    let mut frame_offset = 0usize;

    while frame_offset < frames {
        let batch_frames = (frames - frame_offset).min(frames_per_chunk);
        let mut cursor = 0usize;
        for f in 0..batch_frames {
            for plane in planes {
                stack_buf[cursor] = plane[frame_offset + f];
                cursor += 1;
            }
        }
        let written = ring.push_slice_frames(&stack_buf[..cursor], channel_count);
        written_total += written;
        if written < cursor {
            // 环形缓冲已满：保留已提交的完整帧，立即停止避免写入半帧/错位声道。
            break;
        }
        frame_offset += batch_frames;
    }
    written_total
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        ffi::{CString, c_char, c_void},
        mem, ptr,
        sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use nndesk_application::{
        AppError,
        ports::media::{AudioCapturer, AudioFrame},
    };
    use tracing::{info, warn};

    use super::{
        LockFreeAudioRingBuffer, MAC_MAX_TAP_CHANNELS, MacAudioBufferDescriptor,
        MacAudioBufferLayout, MacCoreAudioStreamFormat, SampleClockTimestamp, SpscConsumer,
        SpscProducer, parse_macos_product_version, push_planar_audio_to_ring,
        supports_coreaudio_process_tap, validate_audio_buffer_list,
        validate_coreaudio_stream_format,
    };
    use crate::audio::{
        OPUS_AUDIO_FRAME_MS, OPUS_FRAME_SAMPLES_PER_CHANNEL, OpusAudioEncoder,
        STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, samples_per_frame,
    };

    type OsStatus = i32;
    type AudioObjectId = u32;
    type AudioDeviceIoProcId = *mut c_void;
    type DispatchSemaphore = *mut c_void;
    type CfTypeRef = *const c_void;
    type CfStringRef = *const c_void;
    type CfDictionaryRef = *const c_void;
    type CfMutableDictionaryRef = *mut c_void;
    type CfArrayRef = *const c_void;

    const K_AUDIO_OBJECT_UNKNOWN: AudioObjectId = 0;
    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectId = 1;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
    const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT: u32 =
        u32::from_be_bytes(*b"id2p");
    const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = u32::from_be_bytes(*b"nsrt");
    const K_AUDIO_DEVICE_PROPERTY_BUFFER_FRAME_SIZE: u32 = u32::from_be_bytes(*b"fsiz");
    const K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT: u32 = u32::from_be_bytes(*b"sfmt");
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
    const NSEC_PER_MSEC: i64 = 1_000_000;
    const DISPATCH_TIME_NOW: u64 = 0;

    /// 全局递增计数器，保证同一进程内多个聚合设备拥有唯一 UID。
    static TAP_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioBuffer {
        number_channels: u32,
        data_byte_size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList {
        number_buffers: u32,
        buffers: [AudioBuffer; 1],
    }

    #[repr(C)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    type AudioDeviceIoProc = unsafe extern "C" fn(
        device: AudioObjectId,
        now: *const c_void,
        input_data: *const AudioBufferList,
        input_time: *const c_void,
        output_data: *mut AudioBufferList,
        output_time: *const c_void,
        client_data: *mut c_void,
    ) -> OsStatus;

    type FnCreateProcessTap = unsafe extern "C" fn(*mut c_void, *mut AudioObjectId) -> OsStatus;
    type FnDestroyProcessTap = unsafe extern "C" fn(AudioObjectId) -> OsStatus;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "kCFAllocatorDefault"]
        static K_CF_ALLOCATOR_DEFAULT: *const c_void;
        #[link_name = "kCFBooleanTrue"]
        static K_CF_BOOLEAN_TRUE: CfTypeRef;
        #[link_name = "kCFTypeDictionaryKeyCallBacks"]
        static K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS: u8;
        #[link_name = "kCFTypeDictionaryValueCallBacks"]
        static K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS: u8;
        #[link_name = "kCFTypeArrayCallBacks"]
        static K_CF_TYPE_ARRAY_CALL_BACKS: u8;

        #[link_name = "CFRelease"]
        fn cf_release(cf: CfTypeRef);
        #[link_name = "CFStringCreateWithCString"]
        fn cf_string_create_with_c_string(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CfStringRef;
        #[link_name = "CFDictionaryCreateMutable"]
        fn cf_dictionary_create_mutable(
            allocator: *const c_void,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CfMutableDictionaryRef;
        #[link_name = "CFDictionarySetValue"]
        fn cf_dictionary_set_value(
            dict: CfMutableDictionaryRef,
            key: *const c_void,
            value: *const c_void,
        );
        #[link_name = "CFArrayCreate"]
        fn cf_array_create(
            allocator: *const c_void,
            values: *const *const c_void,
            num_values: isize,
            callbacks: *const c_void,
        ) -> CfArrayRef;
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "AudioHardwareCreateAggregateDevice"]
        fn audio_hardware_create_aggregate_device(
            description: CfDictionaryRef,
            out_device_id: *mut AudioObjectId,
        ) -> OsStatus;
        #[link_name = "AudioHardwareDestroyAggregateDevice"]
        fn audio_hardware_destroy_aggregate_device(device_id: AudioObjectId) -> OsStatus;
        #[link_name = "AudioObjectGetPropertyData"]
        fn audio_object_get_property_data(
            object_id: AudioObjectId,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OsStatus;
        #[link_name = "AudioObjectSetPropertyData"]
        fn audio_object_set_property_data(
            object_id: AudioObjectId,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> OsStatus;
        #[link_name = "AudioDeviceCreateIOProcID"]
        fn audio_device_create_io_proc_id(
            device: AudioObjectId,
            proc_fn: AudioDeviceIoProc,
            client_data: *mut c_void,
            out_io_proc_id: *mut AudioDeviceIoProcId,
        ) -> OsStatus;
        #[link_name = "AudioDeviceDestroyIOProcID"]
        fn audio_device_destroy_io_proc_id(
            device: AudioObjectId,
            io_proc_id: AudioDeviceIoProcId,
        ) -> OsStatus;
        #[link_name = "AudioDeviceStart"]
        fn audio_device_start(device: AudioObjectId, proc_id: AudioDeviceIoProcId) -> OsStatus;
        #[link_name = "AudioDeviceStop"]
        fn audio_device_stop(device: AudioObjectId, proc_id: AudioDeviceIoProcId) -> OsStatus;
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        #[link_name = "objc_getClass"]
        fn objc_get_class(name: *const c_char) -> *mut c_void;
        #[link_name = "sel_registerName"]
        fn sel_register_name(name: *const c_char) -> *mut c_void;
        #[link_name = "objc_msgSend"]
        fn objc_msg_send();
        #[link_name = "objc_autoreleasePoolPush"]
        fn objc_autorelease_pool_push() -> *mut c_void;
        #[link_name = "objc_autoreleasePoolPop"]
        fn objc_autorelease_pool_pop(pool: *mut c_void);
    }

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> i32;
        fn dispatch_semaphore_create(value: isize) -> DispatchSemaphore;
        fn dispatch_semaphore_signal(dsema: DispatchSemaphore) -> isize;
        fn dispatch_semaphore_wait(dsema: DispatchSemaphore, timeout: u64) -> isize;
        fn dispatch_time(when: u64, delta: i64) -> u64;
        fn dispatch_release(object: *mut c_void);
    }

    /// 动态解析 macOS 14.2+ `AudioHardwareCreateProcessTap` / `DestroyProcessTap` 函数指针。
    struct ProcessTapApi {
        create: FnCreateProcessTap,
        destroy: FnDestroyProcessTap,
    }

    /// 实时 IOProc 回调共享上下文：仅包含无锁环形缓冲、期望声道数、不连续标记、合并唤醒标志与 C 信号量，
    /// 严禁互斥锁与堆分配。
    struct TapCallbackContext {
        producer: SpscProducer,
        semaphore: DispatchSemaphore,
        expected_channels: usize,
        discontinuity: AtomicBool,
        /// 信号量合并门控：确保每次挂起仅最多累积 1 次 `dispatch_semaphore_signal`，杜绝信号量漂移导致忙等自旋。
        wakeup_signaled: AtomicBool,
    }

    /// 检测当前 macOS 版本（>= 14.2）与 CoreAudio Process Tap 运行时符号是否齐备。
    pub fn is_coreaudio_tap_available() -> bool {
        let Some((major, minor)) = query_macos_product_version() else {
            return false;
        };
        if !supports_coreaudio_process_tap(major, minor) {
            return false;
        }
        resolve_process_tap_api().is_some()
            && !unsafe { objc_get_class(c"CATapDescription".as_ptr()) }.is_null()
    }

    /// macOS 14.2+ CoreAudio Process Tap 系统音频采集器。
    pub struct MacCoreAudioTapCapturer {
        tap_api: ProcessTapApi,
        tap_object_id: AudioObjectId,
        aggregate_device_id: AudioObjectId,
        io_proc_id: AudioDeviceIoProcId,
        /// 字段声明顺序保证 `Drop` 中显式停止销毁 IOProc 后才释放本堆上下文。
        callback_ctx: Box<TapCallbackContext>,
        ring_consumer: SpscConsumer,
        resampler: StatefulResampler,
        encoder: OpusAudioEncoder,
        seq: AtomicU32,
        sample_clock: SampleClockTimestamp,
        discontinuity_events: u64,
        drain_scratch: Vec<f32>,
        resampled_scratch: Vec<f32>,
        pending: Vec<f32>,
        payload_scratch: Vec<u8>,
    }

    // SAFETY: 实时写入端仅通过无锁 SPSC 环形缓冲与 GCD 信号量交互，`MacCoreAudioTapCapturer` 由单一采集线程独占。
    unsafe impl Send for MacCoreAudioTapCapturer {}

    impl MacCoreAudioTapCapturer {
        /// 初始化并启动 CoreAudio Process Tap 实时系统环回音频采集；
        /// 低于 macOS 14.2 或缺少音频录制权限时诚实返回明确错误。
        pub fn new_system_loopback() -> Result<Self, AppError> {
            let version = query_macos_product_version();
            match version {
                Some((major, minor)) if supports_coreaudio_process_tap(major, minor) => {}
                Some((major, minor)) => {
                    return Err(AppError::Media(format!(
                        "macOS {major}.{minor} 不支持 CoreAudio Process Tap（需 macOS 14.2 及以上）"
                    )));
                }
                None => {
                    return Err(AppError::Media(
                        "无法读取 macOS 系统版本，拒绝启用 CoreAudio Process Tap".to_owned(),
                    ));
                }
            }

            let tap_api = resolve_process_tap_api().ok_or_else(|| {
                AppError::Media(
                    "运行时未找到 AudioHardwareCreateProcessTap 符号（需 macOS 14.2+）".to_owned(),
                )
            })?;

            let (tap_object_id, tap_uid_cf) = create_global_stereo_process_tap(&tap_api)?;
            let aggregate_device_id = match create_tap_aggregate_device(tap_uid_cf) {
                Ok(dev) => dev,
                Err(err) => {
                    // SAFETY: 清理已创建的 Process Tap 与 UID 字符串。
                    unsafe {
                        cf_release(tap_uid_cf);
                        let _ = (tap_api.destroy)(tap_object_id);
                    }
                    return Err(err);
                }
            };
            // SAFETY: 聚合设备创建完成后即可释放临时 UID 字符串。
            unsafe { cf_release(tap_uid_cf) };

            configure_aggregate_device(aggregate_device_id);
            // 在创建/启动 IOProc 之前完成全部可失败资源初始化（ASBD 校验、Opus 编码器、重采样器与 scratch），
            // 避免编码器初始化失败时留下已激活的 IOProc 回调上下文或泄漏聚合设备资源。
            let (device_sample_rate, device_channels) =
                match query_aggregate_device_format(aggregate_device_id) {
                    Ok(fmt) => fmt,
                    Err(err) => {
                        unsafe {
                            let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                            let _ = (tap_api.destroy)(tap_object_id);
                        }
                        return Err(err);
                    }
                };
            let frame_samples = samples_per_frame(
                STREAM_AUDIO_SAMPLE_RATE,
                STREAM_AUDIO_CHANNELS,
                OPUS_AUDIO_FRAME_MS,
            );
            let encoder = match OpusAudioEncoder::new_system_stereo() {
                Ok(encoder) => encoder,
                Err(err) => {
                    unsafe {
                        let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                        let _ = (tap_api.destroy)(tap_object_id);
                    }
                    return Err(err);
                }
            };
            let resampler = StatefulResampler::new(
                device_sample_rate,
                device_channels,
                STREAM_AUDIO_SAMPLE_RATE,
                usize::from(STREAM_AUDIO_CHANNELS),
            );
            let drain_scratch = Vec::with_capacity(frame_samples * 4);
            let resampled_scratch = Vec::with_capacity(frame_samples * 4);
            let pending = Vec::with_capacity(frame_samples * 8);
            let payload_scratch = Vec::with_capacity(256);

            // 预分配 16384 个 f32 样本（约 170ms @ 48kHz 双声道）无锁环形缓冲。
            let semaphore = unsafe { dispatch_semaphore_create(0) };
            if semaphore.is_null() {
                unsafe {
                    let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(AppError::Media(
                    "创建音频回调 dispatch_semaphore 失败".to_owned(),
                ));
            }

            let (ring_producer, ring_consumer) =
                LockFreeAudioRingBuffer::with_min_capacity(16_384).split();
            let mut callback_ctx = Box::new(TapCallbackContext {
                producer: ring_producer,
                semaphore,
                expected_channels: device_channels,
                discontinuity: AtomicBool::new(false),
                wakeup_signaled: AtomicBool::new(false),
            });
            let ctx_ptr = (&raw mut *callback_ctx).cast::<c_void>();

            let mut io_proc_id: AudioDeviceIoProcId = ptr::null_mut();
            // SAFETY: `ctx_ptr` 指向堆稳定的 `TapCallbackContext`，析构时先 Stop+Destroy 再释放。
            let create_io_st = unsafe {
                audio_device_create_io_proc_id(
                    aggregate_device_id,
                    coreaudio_tap_io_proc,
                    ctx_ptr,
                    &mut io_proc_id,
                )
            };
            if create_io_st != 0 || io_proc_id.is_null() {
                unsafe {
                    dispatch_release(semaphore);
                    let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(AppError::Media(format!(
                    "AudioDeviceCreateIOProcID 失败：OSStatus={create_io_st}"
                )));
            }

            let start_st = unsafe { audio_device_start(aggregate_device_id, io_proc_id) };
            if start_st != 0 {
                unsafe {
                    let _ = audio_device_destroy_io_proc_id(aggregate_device_id, io_proc_id);
                    dispatch_release(semaphore);
                    let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(AppError::PermissionDenied(format!(
                    "启动 CoreAudio Process Tap 失败（OSStatus={start_st}），请检查系统音频录制权限"
                )));
            }

            info!(
                device_sample_rate,
                device_channels,
                tap_object_id,
                aggregate_device_id,
                "macOS CoreAudio Process Tap 实时系统音频采集已启动"
            );

            Ok(Self {
                tap_api,
                tap_object_id,
                aggregate_device_id,
                io_proc_id,
                callback_ctx,
                ring_consumer,
                resampler,
                encoder,
                seq: AtomicU32::new(1),
                sample_clock: SampleClockTimestamp::new(
                    now_unix_micros(),
                    STREAM_AUDIO_SAMPLE_RATE,
                ),
                discontinuity_events: 0,
                drain_scratch,
                resampled_scratch,
                pending,
                payload_scratch,
            })
        }

        /// 返回采集期间检测到的环形缓冲溢出/缓冲格式不连续事件计数。
        pub const fn discontinuity_events(&self) -> u64 {
            self.discontinuity_events
        }

        /// 将无锁环形缓冲中可用样本批量取出并有状态重采样至 48kHz 双声道暂存队列；
        /// 检测到溢出或非法缓冲导致的不连续时重置重采样器与暂存队列并重新锚定单调采样时钟，绝不拼接破碎音频。
        fn drain_ring_into_pending(&mut self) {
            let callback_discontinuity = self
                .callback_ctx
                .discontinuity
                .swap(false, Ordering::AcqRel);
            let dropped_samples = self.ring_consumer.take_dropped_samples();
            if callback_discontinuity || dropped_samples > 0 {
                self.discontinuity_events = self.discontinuity_events.saturating_add(1);
                self.resampler.reset();
                self.pending.clear();
                self.sample_clock.resync(now_unix_micros());
            }
            self.drain_scratch.clear();
            // 按完整交错帧批量出队：避免多声道下 4096 样本切分产生半帧，
            // 导致重采样器在 chunk 边界丢尾或声道错位。
            let channels = self.callback_ctx.expected_channels.max(1);
            let max_samples = (4096 / channels * channels).max(channels);
            let popped = self
                .ring_consumer
                .pop_into(&mut self.drain_scratch, max_samples);
            if popped == 0 {
                return;
            }
            self.resampler
                .process(&self.drain_scratch, &mut self.resampled_scratch);
            self.pending.extend_from_slice(&self.resampled_scratch);
        }
    }

    impl Drop for MacCoreAudioTapCapturer {
        fn drop(&mut self) {
            // 严格按创建逆序销毁，确保 IOProc 完全停止后再释放 `callback_ctx`。
            unsafe {
                if !self.io_proc_id.is_null() && self.aggregate_device_id != K_AUDIO_OBJECT_UNKNOWN
                {
                    let _ = audio_device_stop(self.aggregate_device_id, self.io_proc_id);
                    let _ =
                        audio_device_destroy_io_proc_id(self.aggregate_device_id, self.io_proc_id);
                    self.io_proc_id = ptr::null_mut();
                }
                if self.aggregate_device_id != K_AUDIO_OBJECT_UNKNOWN {
                    let _ = audio_hardware_destroy_aggregate_device(self.aggregate_device_id);
                    self.aggregate_device_id = K_AUDIO_OBJECT_UNKNOWN;
                }
                if self.tap_object_id != K_AUDIO_OBJECT_UNKNOWN {
                    let _ = (self.tap_api.destroy)(self.tap_object_id);
                    self.tap_object_id = K_AUDIO_OBJECT_UNKNOWN;
                }
                if !self.callback_ctx.semaphore.is_null() {
                    dispatch_semaphore_signal(self.callback_ctx.semaphore);
                    dispatch_release(self.callback_ctx.semaphore);
                    self.callback_ctx.semaphore = ptr::null_mut();
                }
            }
        }
    }

    impl AudioCapturer for MacCoreAudioTapCapturer {
        fn sample_rate(&self) -> u32 {
            STREAM_AUDIO_SAMPLE_RATE
        }

        fn channels(&self) -> u8 {
            STREAM_AUDIO_CHANNELS
        }

        fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
            let frame_samples = samples_per_frame(
                STREAM_AUDIO_SAMPLE_RATE,
                STREAM_AUDIO_CHANNELS,
                OPUS_AUDIO_FRAME_MS,
            );

            self.drain_ring_into_pending();
            if self.pending.len() < frame_samples && timeout_ms > 0 {
                // 先复位唤醒合并标志再复查环形缓冲，消除“检查空 -> 生产者写入并忽略发信号 -> 消费者挂起”的丢唤醒竞态。
                self.callback_ctx
                    .wakeup_signaled
                    .store(false, Ordering::Release);
                self.drain_ring_into_pending();
                if self.pending.len() < frame_samples {
                    // SAFETY: 信号量在 `MacCoreAudioTapCapturer` 存活期间有效。
                    unsafe {
                        let deadline = dispatch_time(
                            DISPATCH_TIME_NOW,
                            i64::from(timeout_ms).saturating_mul(NSEC_PER_MSEC),
                        );
                        dispatch_semaphore_wait(self.callback_ctx.semaphore, deadline);
                    }
                    self.callback_ctx
                        .wakeup_signaled
                        .store(false, Ordering::Release);
                    self.drain_ring_into_pending();
                }
            }

            if self.pending.len() < frame_samples {
                return Ok(None);
            }

            self.encoder
                .encode_10ms_frame(&self.pending[..frame_samples], &mut self.payload_scratch)?;
            self.pending.drain(..frame_samples);
            let timestamp_us = self
                .sample_clock
                .next_timestamp(OPUS_FRAME_SAMPLES_PER_CHANNEL as u64);
            Ok(Some(AudioFrame {
                seq: self.seq.fetch_add(1, Ordering::Relaxed),
                timestamp_us,
                sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                channels: STREAM_AUDIO_CHANNELS,
                frame_ms: OPUS_AUDIO_FRAME_MS,
                payload: self.payload_scratch.clone(),
            }))
        }
    }

    /// CoreAudio 实时 IOProc 回调：零锁、零堆分配、零 ObjC 调用；
    /// 同时兼容交错单缓冲（`number_buffers == 1`）与非交错多缓冲（`number_buffers >= 2`）平面浮点 PCM。
    unsafe extern "C" fn coreaudio_tap_io_proc(
        _device: AudioObjectId,
        _now: *const c_void,
        input_data: *const AudioBufferList,
        _input_time: *const c_void,
        _output_data: *mut AudioBufferList,
        _output_time: *const c_void,
        client_data: *mut c_void,
    ) -> OsStatus {
        if client_data.is_null() {
            return 0;
        }
        // SAFETY: `client_data` 指向 `TapCallbackContext`，生命周期严格长于 IOProc 运行期。
        let ctx = unsafe { &mut *client_data.cast::<TapCallbackContext>() };
        if !input_data.is_null() {
            // 直接从原始分配指针读取头部，并用同一起始指针加字段偏移取得柔性数组成员，
            // 不经过 `&list.buffers[0]`，避免严格 provenance 下越界引用。
            let num_buffers =
                unsafe { std::ptr::addr_of!((*input_data).number_buffers).read() } as usize;
            if num_buffers == 0 || num_buffers > MAC_MAX_TAP_CHANNELS {
                ctx.discontinuity.store(true, Ordering::Release);
            } else {
                // 先在栈上提取每个 AudioBuffer 的声道数与字节大小并严格校验：
                // 缺声道、空指针、半帧字节或平面帧数不一致都拒绝，绝不静默压缩声道或截断。
                let mut descs = [MacAudioBufferDescriptor {
                    number_channels: 0,
                    data_byte_size: 0,
                    is_null: true,
                }; MAC_MAX_TAP_CHANNELS];
                let mut ptrs: [*const f32; MAC_MAX_TAP_CHANNELS] =
                    [ptr::null(); MAC_MAX_TAP_CHANNELS];
                let buf_ptr = unsafe {
                    input_data
                        .cast::<u8>()
                        .add(std::mem::offset_of!(AudioBufferList, buffers))
                        .cast::<AudioBuffer>()
                };
                for idx in 0..num_buffers {
                    let buf = unsafe { buf_ptr.add(idx).read() };
                    descs[idx] = MacAudioBufferDescriptor {
                        number_channels: buf.number_channels,
                        data_byte_size: buf.data_byte_size,
                        is_null: buf.data.is_null(),
                    };
                    ptrs[idx] = buf.data.cast::<f32>();
                }
                match validate_audio_buffer_list(&descs[..num_buffers], ctx.expected_channels) {
                    Ok(MacAudioBufferLayout::Interleaved { frames }) => {
                        let count = frames * ctx.expected_channels;
                        // SAFETY: 校验已确认指针非空且 data_byte_size 精确覆盖 frames × channels × 4 字节。
                        let slice = unsafe { std::slice::from_raw_parts(ptrs[0], count) };
                        let written = ctx.producer.push_slice_frames(slice, ctx.expected_channels);
                        if written != count {
                            ctx.discontinuity.store(true, Ordering::Release);
                        }
                    }
                    Ok(MacAudioBufferLayout::Planar { frames }) => {
                        let mut planes: [&[f32]; MAC_MAX_TAP_CHANNELS] =
                            [&[]; MAC_MAX_TAP_CHANNELS];
                        for idx in 0..num_buffers {
                            // SAFETY: 校验已确认每个平面缓冲均为单声道、非空且帧数一致。
                            planes[idx] = unsafe { std::slice::from_raw_parts(ptrs[idx], frames) };
                        }
                        let written =
                            push_planar_audio_to_ring(&mut ctx.producer, &planes[..num_buffers]);
                        let expected = frames * ctx.expected_channels;
                        if written != expected {
                            ctx.discontinuity.store(true, Ordering::Release);
                        }
                    }
                    Err(_) => {
                        ctx.discontinuity.store(true, Ordering::Release);
                    }
                }
            }
        }
        if !ctx.semaphore.is_null()
            && ctx
                .wakeup_signaled
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            unsafe {
                dispatch_semaphore_signal(ctx.semaphore);
            }
        }
        0
    }

    /// 通过 `sysctlbyname("kern.osproductversion")` 纯 C 读取当前 macOS 版本号，避开 ObjC 结构体返回值 ABI 差异。
    fn query_macos_product_version() -> Option<(u32, u32)> {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: `buf` 有效且 `len` 准确给出缓冲上限。
        let rc = unsafe {
            sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast::<c_void>(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len == 0 {
            return None;
        }
        let end = buf[..len.min(buf.len())]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(len.min(buf.len()));
        let text = std::str::from_utf8(&buf[..end]).ok()?;
        parse_macos_product_version(text)
    }

    /// 通过 `dlsym` 动态查找 macOS 14.2+ Process Tap 导出符号，避免在低版本 macOS 启动期 dyld 报错。
    fn resolve_process_tap_api() -> Option<ProcessTapApi> {
        // SAFETY: `dlsym(RTLD_DEFAULT, ...)` 为标准 POSIX 符号查询；符号类型与 Apple CoreAudio 头文件精确匹配。
        unsafe {
            let create_sym = dlsym(RTLD_DEFAULT, c"AudioHardwareCreateProcessTap".as_ptr());
            let destroy_sym = dlsym(RTLD_DEFAULT, c"AudioHardwareDestroyProcessTap".as_ptr());
            if create_sym.is_null() || destroy_sym.is_null() {
                return None;
            }
            Some(ProcessTapApi {
                create: mem::transmute::<*mut c_void, FnCreateProcessTap>(create_sym),
                destroy: mem::transmute::<*mut c_void, FnDestroyProcessTap>(destroy_sym),
            })
        }
    }

    /// 查询当前进程在 CoreAudio HAL 中的 `AudioObjectID`，用于从全局系统声音 Tap 排除自身进程防双向语音回声。
    fn lookup_current_process_audio_object() -> Option<AudioObjectId> {
        let pid = std::process::id() as i32;
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut proc_obj: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
        let mut size = mem::size_of::<AudioObjectId>() as u32;
        // SAFETY: `pid` 与 `proc_obj` 均为栈上有效标量，符合 CoreAudio `id2p` 属性查询契约。
        let status = unsafe {
            audio_object_get_property_data(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                mem::size_of::<i32>() as u32,
                (&raw const pid).cast::<c_void>(),
                &mut size,
                (&raw mut proc_obj).cast::<c_void>(),
            )
        };
        if status == 0 && proc_obj != K_AUDIO_OBJECT_UNKNOWN {
            Some(proc_obj)
        } else {
            None
        }
    }

    /// 通过 ObjC 运行时 FFI 创建全局立体声 `CATapDescription`（自动排除自身进程防回声）并调用 `AudioHardwareCreateProcessTap`，
    /// 返回 `(tap_object_id, owned_tap_uid_cfstring)`；外层包裹显式 autorelease pool 防止后台线程对象泄漏。
    fn create_global_stereo_process_tap(
        api: &ProcessTapApi,
    ) -> Result<(AudioObjectId, CfStringRef), AppError> {
        // SAFETY: 所有 selector 签名均仅涉及指针与标量整数参数/返回值，在 arm64 与 x86_64 上均统一走 `objc_msgSend`。
        unsafe {
            let pool = objc_autorelease_pool_push();
            let result = create_global_stereo_process_tap_inner(api);
            objc_autorelease_pool_pop(pool);
            result
        }
    }

    /// 在已建立的 autorelease pool 内装配 `CATapDescription` 并创建 Process Tap。
    unsafe fn create_global_stereo_process_tap_inner(
        api: &ProcessTapApi,
    ) -> Result<(AudioObjectId, CfStringRef), AppError> {
        // SAFETY: 所有 selector 签名均仅涉及指针与标量整数参数/返回值，在 arm64 与 x86_64 上均统一走 `objc_msgSend`。
        unsafe {
            type Msg0 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
            type Msg1Ptr =
                unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
            type Msg1U32 = unsafe extern "C" fn(*mut c_void, *mut c_void, u32) -> *mut c_void;
            type Msg1VoidPtr = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
            type Msg1Bool = unsafe extern "C" fn(*mut c_void, *mut c_void, u8);
            type Msg1Isize = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);
            type MsgRelease = unsafe extern "C" fn(*mut c_void, *mut c_void);

            let send_ptr = objc_msg_send as *const ();
            let msg_0 = mem::transmute::<*const (), Msg0>(send_ptr);
            let msg_1_ptr = mem::transmute::<*const (), Msg1Ptr>(send_ptr);
            let msg_1_u32 = mem::transmute::<*const (), Msg1U32>(send_ptr);
            let msg_1_void_ptr = mem::transmute::<*const (), Msg1VoidPtr>(send_ptr);
            let msg_1_bool = mem::transmute::<*const (), Msg1Bool>(send_ptr);
            let msg_1_isize = mem::transmute::<*const (), Msg1Isize>(send_ptr);
            let msg_release = mem::transmute::<*const (), MsgRelease>(send_ptr);

            let cls_ns_array = objc_get_class(c"NSArray".as_ptr());
            let cls_ns_number = objc_get_class(c"NSNumber".as_ptr());
            let cls_ns_uuid = objc_get_class(c"NSUUID".as_ptr());
            let cls_tap_desc = objc_get_class(c"CATapDescription".as_ptr());
            if cls_ns_array.is_null() || cls_ns_uuid.is_null() || cls_tap_desc.is_null() {
                return Err(AppError::Media(
                    "未找到 CoreAudio CATapDescription ObjC 类（需 macOS 14.2+）".to_owned(),
                ));
            }

            let sel_alloc = sel_register_name(c"alloc".as_ptr());
            let sel_init = sel_register_name(c"init".as_ptr());
            let sel_release = sel_register_name(c"release".as_ptr());
            let sel_retain = sel_register_name(c"retain".as_ptr());
            let sel_array = sel_register_name(c"array".as_ptr());
            let sel_array_with_object = sel_register_name(c"arrayWithObject:".as_ptr());
            let sel_number_with_u32 = sel_register_name(c"numberWithUnsignedInt:".as_ptr());
            let sel_init_global =
                sel_register_name(c"initStereoGlobalTapButExcludeProcesses:".as_ptr());
            let sel_set_uuid = sel_register_name(c"setUUID:".as_ptr());
            let sel_set_private = sel_register_name(c"setPrivate:".as_ptr());
            let sel_set_mute = sel_register_name(c"setMuteBehavior:".as_ptr());
            let sel_uuid_string = sel_register_name(c"UUIDString".as_ptr());

            let exclude_array = if !cls_ns_number.is_null()
                && let Some(self_obj) = lookup_current_process_audio_object()
            {
                let num = msg_1_u32(cls_ns_number, sel_number_with_u32, self_obj);
                if !num.is_null() {
                    msg_1_ptr(cls_ns_array, sel_array_with_object, num)
                } else {
                    msg_0(cls_ns_array, sel_array)
                }
            } else {
                msg_0(cls_ns_array, sel_array)
            };
            let tap_alloc = msg_0(cls_tap_desc, sel_alloc);
            let tap_desc = msg_1_ptr(tap_alloc, sel_init_global, exclude_array);
            if tap_desc.is_null() {
                return Err(AppError::Media("初始化 CATapDescription 失败".to_owned()));
            }

            let uuid_alloc = msg_0(cls_ns_uuid, sel_alloc);
            let uuid = msg_0(uuid_alloc, sel_init);
            if uuid.is_null() {
                msg_release(tap_desc, sel_release);
                return Err(AppError::Media("创建 NSUUID 失败".to_owned()));
            }

            msg_1_void_ptr(tap_desc, sel_set_uuid, uuid);
            msg_1_bool(tap_desc, sel_set_private, 1);
            // `CATapUnmuted = 0`：保持本机扬声器正常发声同时镜像采集系统音频。
            msg_1_isize(tap_desc, sel_set_mute, 0);

            let uid_ns = msg_0(uuid, sel_uuid_string);
            let owned_uid = if uid_ns.is_null() {
                ptr::null()
            } else {
                msg_0(uid_ns, sel_retain) as CfStringRef
            };

            let mut tap_id: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
            let status = (api.create)(tap_desc, &mut tap_id);

            msg_release(uuid, sel_release);
            msg_release(tap_desc, sel_release);

            if status != 0 || tap_id == K_AUDIO_OBJECT_UNKNOWN || owned_uid.is_null() {
                if !owned_uid.is_null() {
                    cf_release(owned_uid);
                }
                return Err(AppError::PermissionDenied(format!(
                    "AudioHardwareCreateProcessTap 失败（OSStatus={status}），请检查系统音频录制权限"
                )));
            }
            Ok((tap_id, owned_uid))
        }
    }

    /// 将 Process Tap 挂载至私有 CoreAudio 聚合设备并开启时钟漂移补偿。
    fn create_tap_aggregate_device(tap_uid: CfStringRef) -> Result<AudioObjectId, AppError> {
        let seq = TAP_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let agg_name = make_cf_string(&format!("NNDesk Audio Tap {pid}-{seq}"))?;
        let agg_uid = make_cf_string(&format!("com.nndesk.coreaudio.tap.{pid}.{seq}"))?;

        let k_uid = make_cf_string("uid")?;
        let k_name = make_cf_string("name")?;
        let k_drift = make_cf_string("drift")?;
        let k_taps = make_cf_string("taps")?;
        let k_tap_autostart = make_cf_string("tapautostart")?;
        let k_private = make_cf_string("private")?;

        // SAFETY: 所有 CoreFoundation 字典/数组/字符串在返回前严格配对 `CFRelease`。
        unsafe {
            let sub_tap = cf_dictionary_create_mutable(
                K_CF_ALLOCATOR_DEFAULT,
                2,
                (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
                (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
            );
            let agg_props = cf_dictionary_create_mutable(
                K_CF_ALLOCATOR_DEFAULT,
                5,
                (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
                (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
            );
            if sub_tap.is_null() || agg_props.is_null() {
                if !sub_tap.is_null() {
                    cf_release(sub_tap as CfTypeRef);
                }
                if !agg_props.is_null() {
                    cf_release(agg_props as CfTypeRef);
                }
                release_cf_strings(&[
                    agg_name,
                    agg_uid,
                    k_uid,
                    k_name,
                    k_drift,
                    k_taps,
                    k_tap_autostart,
                    k_private,
                ]);
                return Err(AppError::Media("创建聚合设备属性字典失败".to_owned()));
            }

            cf_dictionary_set_value(sub_tap, k_uid, tap_uid);
            cf_dictionary_set_value(sub_tap, k_drift, K_CF_BOOLEAN_TRUE);

            let tap_elem: CfTypeRef = sub_tap as CfTypeRef;
            let tap_list = cf_array_create(
                K_CF_ALLOCATOR_DEFAULT,
                &tap_elem,
                1,
                (&raw const K_CF_TYPE_ARRAY_CALL_BACKS).cast::<c_void>(),
            );
            if tap_list.is_null() {
                cf_release(sub_tap as CfTypeRef);
                cf_release(agg_props as CfTypeRef);
                release_cf_strings(&[
                    agg_name,
                    agg_uid,
                    k_uid,
                    k_name,
                    k_drift,
                    k_taps,
                    k_tap_autostart,
                    k_private,
                ]);
                return Err(AppError::Media("创建聚合设备 tap 列表失败".to_owned()));
            }

            cf_dictionary_set_value(agg_props, k_name, agg_name);
            cf_dictionary_set_value(agg_props, k_uid, agg_uid);
            cf_dictionary_set_value(agg_props, k_taps, tap_list);
            // `kAudioAggregateDeviceTapAutoStartKey = true`：确保 `AudioDeviceStart` 自动拉起关联 Process Tap，避免静默全零帧。
            cf_dictionary_set_value(agg_props, k_tap_autostart, K_CF_BOOLEAN_TRUE);
            cf_dictionary_set_value(agg_props, k_private, K_CF_BOOLEAN_TRUE);

            let mut device_id: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
            let status = audio_hardware_create_aggregate_device(
                agg_props as CfDictionaryRef,
                &mut device_id,
            );

            cf_release(tap_list);
            cf_release(sub_tap as CfTypeRef);
            cf_release(agg_props as CfTypeRef);
            release_cf_strings(&[
                agg_name,
                agg_uid,
                k_uid,
                k_name,
                k_drift,
                k_taps,
                k_tap_autostart,
                k_private,
            ]);

            if status != 0 || device_id == K_AUDIO_OBJECT_UNKNOWN {
                return Err(AppError::Media(format!(
                    "AudioHardwareCreateAggregateDevice 失败：OSStatus={status}"
                )));
            }
            Ok(device_id)
        }
    }

    /// 尝试将聚合设备采样率配置为 48kHz、缓冲帧长配置为 240 帧（5ms），不强求失败即中止。
    fn configure_aggregate_device(device_id: AudioObjectId) {
        // SAFETY: 标准 CoreAudio 属性写入调用。
        unsafe {
            let sr_addr = AudioObjectPropertyAddress {
                selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
                scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            let target_sr = f64::from(STREAM_AUDIO_SAMPLE_RATE);
            let sr_st = audio_object_set_property_data(
                device_id,
                &sr_addr,
                0,
                ptr::null(),
                mem::size_of::<f64>() as u32,
                (&raw const target_sr).cast::<c_void>(),
            );
            if sr_st != 0 {
                warn!(
                    status = sr_st,
                    "配置聚合设备采样率 48kHz 未被接受，将使用重采样适配"
                );
            }

            let bs_addr = AudioObjectPropertyAddress {
                selector: K_AUDIO_DEVICE_PROPERTY_BUFFER_FRAME_SIZE,
                scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            let target_frames: u32 = 240;
            let bs_st = audio_object_set_property_data(
                device_id,
                &bs_addr,
                0,
                ptr::null(),
                mem::size_of::<u32>() as u32,
                (&raw const target_frames).cast::<c_void>(),
            );
            if bs_st != 0 {
                warn!(
                    status = bs_st,
                    "配置聚合设备 240 帧缓冲大小未被接受，沿用默认值"
                );
            }
        }
    }

    /// 读取并严格校验聚合设备输入 `AudioStreamBasicDescription`（`'sfmt'`）：
    /// 必须为小端 Float32 LinearPCM、采样率与声道数合法且帧布局一致，非法格式直接报错拒绝启用。
    fn query_aggregate_device_format(device_id: AudioObjectId) -> Result<(u32, usize), AppError> {
        let fmt_addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
            scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut asbd: AudioStreamBasicDescription = unsafe { mem::zeroed() };
        let mut size = mem::size_of::<AudioStreamBasicDescription>() as u32;
        // SAFETY: `asbd` 为栈上定长 ASBD，`size` 精确给出输出缓冲字节数。
        let status = unsafe {
            audio_object_get_property_data(
                device_id,
                &fmt_addr,
                0,
                ptr::null(),
                &mut size,
                (&raw mut asbd).cast::<c_void>(),
            )
        };
        if status != 0 || (size as usize) < mem::size_of::<AudioStreamBasicDescription>() {
            return Err(AppError::Media(format!(
                "读取聚合设备输入 AudioStreamBasicDescription 失败：OSStatus={status}, size={size}"
            )));
        }
        let fmt = MacCoreAudioStreamFormat {
            sample_rate: asbd.sample_rate,
            format_id: asbd.format_id,
            format_flags: asbd.format_flags,
            bytes_per_packet: asbd.bytes_per_packet,
            frames_per_packet: asbd.frames_per_packet,
            bytes_per_frame: asbd.bytes_per_frame,
            channels_per_frame: asbd.channels_per_frame,
            bits_per_channel: asbd.bits_per_channel,
        };
        validate_coreaudio_stream_format(&fmt)
            .map_err(|msg| AppError::Media(format!("聚合设备输入音频格式非法：{msg}")))
    }

    /// 由 Rust 字符串创建托管 `CFStringRef`（调用方需配对 `cf_release`）。
    fn make_cf_string(text: &str) -> Result<CfStringRef, AppError> {
        let cstr = CString::new(text)
            .map_err(|_| AppError::Media("CFString 文本包含非法 NUL 字节".to_owned()))?;
        // SAFETY: `cstr` 以 NUL 结尾且为合法 UTF-8。
        let cf = unsafe {
            cf_string_create_with_c_string(
                K_CF_ALLOCATOR_DEFAULT,
                cstr.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if cf.is_null() {
            return Err(AppError::Media("CFStringCreateWithCString 失败".to_owned()));
        }
        Ok(cf)
    }

    /// 批量释放一组非空 `CFStringRef`。
    unsafe fn release_cf_strings(items: &[CfStringRef]) {
        for &item in items {
            if !item.is_null() {
                // SAFETY: 由调用方保证每项均为本模块创建的有效 `CFStringRef`。
                unsafe { cf_release(item) };
            }
        }
    }

    /// 返回当前 UNIX 微秒时间戳。
    fn now_unix_micros() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
    }
}

#[cfg(target_os = "macos")]
pub use platform::{MacCoreAudioTapCapturer, is_coreaudio_tap_available};
