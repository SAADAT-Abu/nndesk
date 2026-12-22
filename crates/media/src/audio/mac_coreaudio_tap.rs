//! macOS 14.2+ CoreAudio Process Tap system-wide audio capturer:
//! captures system-wide output audio through `CATapDescription` + `AudioHardwareCreateProcessTap` +
//! a private aggregate device + a real-time IOProc callback;
//! the IOProc is strictly lock-free, heap-allocation-free and ObjC-call-free, delivering with low
//! latency to the capture thread through a single-producer single-consumer (SPSC)
//! lock-free ring buffer and a C `dispatch_semaphore`; below macOS 14.2 it honestly returns
//! unavailable.
//!
//! @author kongweiguang

pub use crate::audio::ring_buffer::{LockFreeAudioRingBuffer, SpscConsumer, SpscProducer};

/// Minimum system version required by CoreAudio Process Tap (macOS 14.2).
pub const COREAUDIO_TAP_MIN_VERSION: (u32, u32) = (14, 2);

/// Parses the `kern.osproductversion` string (such as `"14.2.1"`, `"15.3"`) into `(major, minor)`.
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

/// Returns whether a given macOS `(major, minor)` version meets the CoreAudio Process Tap (14.2+)
/// requirement.
pub const fn supports_coreaudio_process_tap(major: u32, minor: u32) -> bool {
    major > COREAUDIO_TAP_MIN_VERSION.0
        || (major == COREAUDIO_TAP_MIN_VERSION.0 && minor >= COREAUDIO_TAP_MIN_VERSION.1)
}

/// CoreAudio LinearPCM format identifier `'lpcm'`.
pub const MAC_LINEAR_PCM_FORMAT_ID: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatFlagIsFloat`.
pub const MAC_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsBigEndian`.
pub const MAC_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
/// `kAudioFormatFlagIsNonInterleaved`.
pub const MAC_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
/// Maximum channel count allowed for a single Process Tap (covering 7.1).
pub const MAC_MAX_TAP_CHANNELS: usize = 8;

/// Cross-platform plain data mirror of CoreAudio `AudioStreamBasicDescription` (for deterministic
/// validation tests on every platform).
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

/// Strictly validates the CoreAudio ASBD: it must be little-endian Float32 LinearPCM with valid
/// sample rate and channel count,
/// and bytes per frame consistent with the channel layout; returns `(sample rate, channel count)`.
pub fn validate_coreaudio_stream_format(
    fmt: &MacCoreAudioStreamFormat,
) -> Result<(u32, usize), String> {
    if fmt.format_id != MAC_LINEAR_PCM_FORMAT_ID {
        return Err(format!(
            "The CoreAudio stream format is not LinearPCM (format_id=0x{:08x})",
            fmt.format_id
        ));
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_FLOAT == 0 {
        return Err(
            "The CoreAudio stream format is not Float32 (missing the IsFloat flag)".to_owned(),
        );
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_BIG_ENDIAN != 0 {
        return Err("The CoreAudio stream format is big-endian float; the capturer only supports little-endian Float32".to_owned());
    }
    if !fmt.sample_rate.is_finite() || !(8_000.0..=384_000.0).contains(&fmt.sample_rate) {
        return Err(format!(
            "Invalid CoreAudio sample rate: {}",
            fmt.sample_rate
        ));
    }
    let channels = fmt.channels_per_frame as usize;
    if channels == 0 || channels > MAC_MAX_TAP_CHANNELS {
        return Err(format!("Invalid CoreAudio channel count: {channels}"));
    }
    if fmt.bits_per_channel != 32 {
        return Err(format!(
            "CoreAudio bit depth must be 32-bit Float, actual {} bit",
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
            "CoreAudio bytes_per_frame={} does not match the {} channel layout (expected {})",
            fmt.bytes_per_frame, channels, expected_bytes_per_frame
        ));
    }
    if fmt.frames_per_packet > 0
        && fmt.bytes_per_packet > 0
        && fmt.bytes_per_packet != fmt.frames_per_packet * fmt.bytes_per_frame
    {
        return Err(format!(
            "CoreAudio bytes_per_packet={} does not equal frames_per_packet={} × bytes_per_frame={}",
            fmt.bytes_per_packet, fmt.frames_per_packet, fmt.bytes_per_frame
        ));
    }
    Ok((fmt.sample_rate.round() as u32, channels))
}

/// Plain data mirror of the CoreAudio `AudioBuffer` descriptor (for cross-platform validation tests
/// and on-stack validation during callbacks).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacAudioBufferDescriptor {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub is_null: bool,
}

/// Validated `AudioBufferList` layout: a single interleaved buffer or multiple planar buffers, both
/// carrying the full frame count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacAudioBufferLayout {
    Interleaved { frames: usize },
    Planar { frames: usize },
}

/// CoreAudio buffer validation errors. Every variant is a compact `Copy`, so the real-time IOProc
/// does not allocate a String when refusing malformed buffers.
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
            Self::EmptyList => write!(f, "The AudioBufferList contains no buffers"),
            Self::InvalidExpectedChannels(ch) => write!(f, "Invalid expected channel count: {ch}"),
            Self::NullInterleaved => write!(f, "The interleaved AudioBuffer data pointer is null"),
            Self::InterleavedChannelMismatch { actual, expected } => write!(
                f,
                "The interleaved AudioBuffer channel count {actual} does not match the expected {expected}"
            ),
            Self::InterleavedPartialFrame { bytes, frame_bytes } => write!(
                f,
                "The interleaved AudioBuffer byte count {bytes} is not a whole multiple of a frame ({frame_bytes} B)"
            ),
            Self::EmptyInterleaved => write!(f, "The interleaved AudioBuffer is empty"),
            Self::PlaneCountMismatch { actual, expected } => write!(
                f,
                "The planar AudioBuffer count {actual} does not match the expected channel count {expected}; refusing to compress and splice missing channels"
            ),
            Self::NullPlane { index } => {
                write!(f, "The planar AudioBuffer[{index}] data pointer is null")
            }
            Self::PlaneChannelMismatch { index, actual } => {
                write!(
                    f,
                    "The planar AudioBuffer[{index}] channel count must be 1, actual {actual}"
                )
            }
            Self::PlanePartialFrame { index, bytes } => write!(
                f,
                "The planar AudioBuffer[{index}] byte count {bytes} is not a multiple of f32"
            ),
            Self::EmptyPlane { index } => write!(f, "The planar AudioBuffer[{index}] is empty"),
            Self::PlaneFrameMismatch {
                index,
                actual,
                expected,
            } => write!(
                f,
                "The planar AudioBuffer[{index}] frame count {actual} does not match the other channels' frame count {expected}"
            ),
        }
    }
}

impl std::error::Error for MacAudioBufferError {}

/// Strictly validates the channel count and byte size of each buffer in an `AudioBufferList`:
/// any missing channel, null pointer, bytes that are not whole frames or inconsistent planar frame
/// counts are refused directly, never silently squashing away missing channels.
/// Error values hold no heap memory, so the same validation can be used safely in the real-time
/// IOProc.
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

/// Monotonic sample clock timestamp generator: advances linearly by the number of sample frames
/// emitted, fully removing burst wall clock timestamps caused by network/scheduling wakeup jitter.
#[derive(Clone, Copy, Debug)]
pub struct SampleClockTimestamp {
    epoch_us: u64,
    emitted_frames: u64,
    sample_rate: u32,
    last_timestamp_us: u64,
}

impl SampleClockTimestamp {
    /// Creates a monotonic sample clock with the given start epoch and sample rate.
    pub fn new(epoch_us: u64, sample_rate: u32) -> Self {
        Self {
            epoch_us,
            emitted_frames: 0,
            sample_rate: sample_rate.max(1),
            last_timestamp_us: epoch_us,
        }
    }

    /// Computes and advances the timestamp (microseconds) of the next `frames` per-channel frames,
    /// guaranteed strictly monotonic and never going backwards.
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

    /// After a discontinuity/restart, re-anchors the epoch at the current wall clock, while
    /// guaranteeing the new timestamp is strictly greater than the last one.
    pub fn resync(&mut self, now_us: u64) {
        let epoch = now_us.max(self.last_timestamp_us.saturating_add(1));
        self.epoch_us = epoch;
        self.emitted_frames = 0;
        self.last_timestamp_us = epoch;
    }

    /// Returns the current monotonic clock epoch (microseconds).
    pub const fn epoch_us(&self) -> u64 {
        self.epoch_us
    }

    /// Returns the per-channel sample frames emitted.
    pub const fn emitted_frames(&self) -> u64 {
        self.emitted_frames
    }
}

/// Interleaves multiple non-interleaved (planar) float channel slices into the lock-free SPSC ring
/// buffer with zero heap allocation:
/// used when the CoreAudio Process Tap aggregate device returns `number_buffers >= 2` planar
/// buffers, to avoid losing the right channel or shifting pitch;
/// commits atomically in whole frames only, stopping immediately when the ring buffer runs out of
/// space and returning the samples actually written (the caller marks a discontinuity from that).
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
            // The ring buffer is full: keep the whole frames already committed and stop immediately
            // to avoid writing half frames/misaligned channels.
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

    /// Global increasing counter, guaranteeing multiple aggregate devices in the same process have
    /// unique UIDs.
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

    /// Dynamically resolves the macOS 14.2+ `AudioHardwareCreateProcessTap` / `DestroyProcessTap`
    /// function pointers.
    struct ProcessTapApi {
        create: FnCreateProcessTap,
        destroy: FnDestroyProcessTap,
    }

    /// Shared context of the real-time IOProc callback: holds only the lock-free ring buffer,
    /// expected channel count, discontinuity marker, coalesced wakeup flag and C semaphore,
    /// with mutexes and heap allocation strictly forbidden.
    struct TapCallbackContext {
        producer: SpscProducer,
        semaphore: DispatchSemaphore,
        expected_channels: usize,
        discontinuity: AtomicBool,
        /// Semaphore coalescing gate: ensures at most 1 `dispatch_semaphore_signal` accumulates per
        /// suspension, preventing semaphore drift from causing busy spinning.
        wakeup_signaled: AtomicBool,
    }

    /// Detects whether the current macOS version (>= 14.2) and the CoreAudio Process Tap runtime
    /// symbols are all present.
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

    /// macOS 14.2+ CoreAudio Process Tap system audio capturer.
    pub struct MacCoreAudioTapCapturer {
        tap_api: ProcessTapApi,
        tap_object_id: AudioObjectId,
        aggregate_device_id: AudioObjectId,
        io_proc_id: AudioDeviceIoProcId,
        /// The field declaration order guarantees that `Drop` explicitly stops and destroys the
        /// IOProc before releasing this heap context.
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

    // SAFETY: the real-time writer only interacts through the lock-free SPSC ring buffer and a GCD
    // semaphore, and `MacCoreAudioTapCapturer` is owned exclusively by a single capture thread.
    unsafe impl Send for MacCoreAudioTapCapturer {}

    impl MacCoreAudioTapCapturer {
        /// Initializes and starts CoreAudio Process Tap real-time system loopback audio capture;
        /// honestly returns an explicit error below macOS 14.2 or without audio recording
        /// permission.
        pub fn new_system_loopback() -> Result<Self, AppError> {
            let version = query_macos_product_version();
            match version {
                Some((major, minor)) if supports_coreaudio_process_tap(major, minor) => {}
                Some((major, minor)) => {
                    return Err(AppError::Media(format!(
                        "macOS {major}.{minor} does not support CoreAudio Process Tap (macOS 14.2 or later required)"
                    )));
                }
                None => {
                    return Err(AppError::Media(
                        "Cannot read the macOS system version; refusing to enable CoreAudio Process Tap".to_owned(),
                    ));
                }
            }

            let tap_api = resolve_process_tap_api().ok_or_else(|| {
                AppError::Media(
                    "The AudioHardwareCreateProcessTap symbol was not found at runtime (macOS 14.2+ required)".to_owned(),
                )
            })?;

            let (tap_object_id, tap_uid_cf) = create_global_stereo_process_tap(&tap_api)?;
            let aggregate_device_id = match create_tap_aggregate_device(tap_uid_cf) {
                Ok(dev) => dev,
                Err(err) => {
                    // SAFETY: cleans up the created Process Tap and UID string.
                    unsafe {
                        cf_release(tap_uid_cf);
                        let _ = (tap_api.destroy)(tap_object_id);
                    }
                    return Err(err);
                }
            };
            // SAFETY: the temporary UID string can be released once the aggregate device is
            // created.
            unsafe { cf_release(tap_uid_cf) };

            configure_aggregate_device(aggregate_device_id);
            // All fallible resource initialization (ASBD validation, Opus encoder, resampler and
            // scratch) finishes before the IOProc is created/started,
            // so an encoder initialization failure cannot leave an activated IOProc callback
            // context or leak aggregate device resources.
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

            // Preallocates a lock-free ring buffer of 16384 f32 samples (about 170ms @ 48kHz
            // stereo).
            let semaphore = unsafe { dispatch_semaphore_create(0) };
            if semaphore.is_null() {
                unsafe {
                    let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(AppError::Media(
                    "Failed to create the audio callback dispatch_semaphore".to_owned(),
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
            // SAFETY: `ctx_ptr` points to a heap-stable `TapCallbackContext`, and on drop it is
            // Stopped+Destroyed before being released.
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
                    "AudioDeviceCreateIOProcID failed: OSStatus={create_io_st}"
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
                    "Failed to start the CoreAudio Process Tap (OSStatus={start_st}). Check the system audio recording permission"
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

        /// Returns the count of ring buffer overflow/buffer format discontinuity events detected
        /// during capture.
        pub const fn discontinuity_events(&self) -> u64 {
            self.discontinuity_events
        }

        /// Takes the available samples out of the lock-free ring buffer in batches and resamples
        /// them statefully into the 48kHz stereo staging queue;
        /// on a discontinuity caused by overflow or illegal buffers, it resets the resampler and
        /// staging queue and re-anchors the monotonic sample clock, never splicing broken audio.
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
            // Dequeues in batches of whole interleaved frames: avoids 4096-sample splits producing
            // half frames with multiple channels,
            // which would make the resampler lose the tail or misalign channels at chunk
            // boundaries.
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
            // Destroys strictly in reverse creation order, ensuring the IOProc has fully stopped
            // before `callback_ctx` is released.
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
                // Resets the wakeup coalescing flag before rechecking the ring buffer, removing the
                // lost wakeup race "check empty -> producer writes and skips the signal -> consumer
                // suspends".
                self.callback_ctx
                    .wakeup_signaled
                    .store(false, Ordering::Release);
                self.drain_ring_into_pending();
                if self.pending.len() < frame_samples {
                    // SAFETY: the semaphore is valid while `MacCoreAudioTapCapturer` is alive.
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

    /// CoreAudio real-time IOProc callback: lock-free, heap-allocation-free and ObjC-call-free;
    /// compatible with both an interleaved single buffer (`number_buffers == 1`) and
    /// non-interleaved multiple planar float PCM buffers (`number_buffers >= 2`).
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
        // SAFETY: `client_data` points to `TapCallbackContext`, whose lifetime is strictly longer
        // than the IOProc's running period.
        let ctx = unsafe { &mut *client_data.cast::<TapCallbackContext>() };
        if !input_data.is_null() {
            // Reads the header directly from the original allocation pointer and takes the flexible
            // array member from that same start pointer plus the field offset,
            // without going through `&list.buffers[0]`, avoiding an out-of-bounds reference under
            // strict provenance.
            let num_buffers =
                unsafe { std::ptr::addr_of!((*input_data).number_buffers).read() } as usize;
            if num_buffers == 0 || num_buffers > MAC_MAX_TAP_CHANNELS {
                ctx.discontinuity.store(true, Ordering::Release);
            } else {
                // First extracts each AudioBuffer's channel count and byte size on the stack and
                // validates them strictly:
                // missing channels, null pointers, half-frame bytes or inconsistent planar frame
                // counts are all refused, never silently squashing channels or truncating.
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
                        // SAFETY: validation has confirmed the pointer is non-null and
                        // data_byte_size exactly covers frames x channels x 4 bytes.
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
                            // SAFETY: validation has confirmed each planar buffer is mono, non-null
                            // and has a consistent frame count.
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

    /// Reads the current macOS version in pure C through `sysctlbyname("kern.osproductversion")`,
    /// avoiding ABI differences in ObjC struct return values.
    fn query_macos_product_version() -> Option<(u32, u32)> {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: `buf` is valid and `len` gives the buffer limit accurately.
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

    /// Looks up the macOS 14.2+ Process Tap exported symbols dynamically through `dlsym`, avoiding
    /// dyld errors at startup on older macOS.
    fn resolve_process_tap_api() -> Option<ProcessTapApi> {
        // SAFETY: `dlsym(RTLD_DEFAULT, ...)` is a standard POSIX symbol lookup; the symbol types
        // match the Apple CoreAudio headers exactly.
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

    /// Queries the current process's `AudioObjectID` in the CoreAudio HAL, used to exclude this
    /// process from the global system sound tap and prevent two-way voice echo.
    fn lookup_current_process_audio_object() -> Option<AudioObjectId> {
        let pid = std::process::id() as i32;
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut proc_obj: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
        let mut size = mem::size_of::<AudioObjectId>() as u32;
        // SAFETY: `pid` and `proc_obj` are both valid scalars on the stack, meeting the CoreAudio
        // `id2p` property query contract.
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

    /// Creates a global stereo `CATapDescription` through ObjC runtime FFI (excluding this process
    /// automatically against echo) and calls `AudioHardwareCreateProcessTap`,
    /// returning `(tap_object_id, owned_tap_uid_cfstring)`; wrapped in an explicit autorelease pool
    /// so background thread objects do not leak.
    fn create_global_stereo_process_tap(
        api: &ProcessTapApi,
    ) -> Result<(AudioObjectId, CfStringRef), AppError> {
        // SAFETY: every selector signature involves only pointer and scalar integer
        // arguments/return values, going uniformly through `objc_msgSend` on both arm64 and x86_64.
        unsafe {
            let pool = objc_autorelease_pool_push();
            let result = create_global_stereo_process_tap_inner(api);
            objc_autorelease_pool_pop(pool);
            result
        }
    }

    /// Assembles `CATapDescription` and creates the Process Tap inside the established autorelease
    /// pool.
    unsafe fn create_global_stereo_process_tap_inner(
        api: &ProcessTapApi,
    ) -> Result<(AudioObjectId, CfStringRef), AppError> {
        // SAFETY: every selector signature involves only pointer and scalar integer
        // arguments/return values, going uniformly through `objc_msgSend` on both arm64 and x86_64.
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
                    "The CoreAudio CATapDescription ObjC class was not found (macOS 14.2+ required)".to_owned(),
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
                return Err(AppError::Media(
                    "Failed to initialize CATapDescription".to_owned(),
                ));
            }

            let uuid_alloc = msg_0(cls_ns_uuid, sel_alloc);
            let uuid = msg_0(uuid_alloc, sel_init);
            if uuid.is_null() {
                msg_release(tap_desc, sel_release);
                return Err(AppError::Media("Failed to create NSUUID".to_owned()));
            }

            msg_1_void_ptr(tap_desc, sel_set_uuid, uuid);
            msg_1_bool(tap_desc, sel_set_private, 1);
            // `CATapUnmuted = 0`: keeps the local speakers playing normally while mirroring system
            // audio for capture.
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
                    "AudioHardwareCreateProcessTap failed (OSStatus={status}). Check the system audio recording permission"
                )));
            }
            Ok((tap_id, owned_uid))
        }
    }

    /// Attaches the Process Tap to a private CoreAudio aggregate device and enables clock drift
    /// compensation.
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

        // SAFETY: every CoreFoundation dictionary/array/string is paired strictly with `CFRelease`
        // before returning.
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
                return Err(AppError::Media(
                    "Failed to create the aggregate device property dictionary".to_owned(),
                ));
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
                return Err(AppError::Media(
                    "Failed to create the aggregate device tap list".to_owned(),
                ));
            }

            cf_dictionary_set_value(agg_props, k_name, agg_name);
            cf_dictionary_set_value(agg_props, k_uid, agg_uid);
            cf_dictionary_set_value(agg_props, k_taps, tap_list);
            // `kAudioAggregateDeviceTapAutoStartKey = true`: ensures `AudioDeviceStart`
            // automatically starts the associated Process Tap, avoiding silent all-zero frames.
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
                    "AudioHardwareCreateAggregateDevice failed: OSStatus={status}"
                )));
            }
            Ok(device_id)
        }
    }

    /// Tries to configure the aggregate device to a 48kHz sample rate and a 240-frame (5ms) buffer
    /// length, without aborting on failure.
    fn configure_aggregate_device(device_id: AudioObjectId) {
        // SAFETY: standard CoreAudio property write call.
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

    /// Reads and strictly validates the aggregate device input `AudioStreamBasicDescription`
    /// (`'sfmt'`):
    /// it must be little-endian Float32 LinearPCM with valid sample rate and channel count and a
    /// consistent frame layout; illegal formats error out and are refused.
    fn query_aggregate_device_format(device_id: AudioObjectId) -> Result<(u32, usize), AppError> {
        let fmt_addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
            scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut asbd: AudioStreamBasicDescription = unsafe { mem::zeroed() };
        let mut size = mem::size_of::<AudioStreamBasicDescription>() as u32;
        // SAFETY: `asbd` is a fixed-length ASBD on the stack, and `size` gives the output buffer
        // byte count exactly.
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
                "Failed to read the aggregate device input AudioStreamBasicDescription: OSStatus={status}, size={size}"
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
        validate_coreaudio_stream_format(&fmt).map_err(|msg| {
            AppError::Media(format!(
                "Invalid aggregate device input audio format: {msg}"
            ))
        })
    }

    /// Creates a managed `CFStringRef` from a Rust string (the caller must pair it with
    /// `cf_release`).
    fn make_cf_string(text: &str) -> Result<CfStringRef, AppError> {
        let cstr = CString::new(text).map_err(|_| {
            AppError::Media("The CFString text contains an illegal NUL byte".to_owned())
        })?;
        // SAFETY: `cstr` is NUL-terminated and valid UTF-8.
        let cf = unsafe {
            cf_string_create_with_c_string(
                K_CF_ALLOCATOR_DEFAULT,
                cstr.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if cf.is_null() {
            return Err(AppError::Media(
                "CFStringCreateWithCString failed".to_owned(),
            ));
        }
        Ok(cf)
    }

    /// Releases a set of non-null `CFStringRef`s in bulk.
    unsafe fn release_cf_strings(items: &[CfStringRef]) {
        for &item in items {
            if !item.is_null() {
                // SAFETY: the caller guarantees each item is a valid `CFStringRef` created by this
                // module.
                unsafe { cf_release(item) };
            }
        }
    }

    /// Returns the current UNIX timestamp in microseconds.
    fn now_unix_micros() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
    }
}

#[cfg(target_os = "macos")]
pub use platform::{MacCoreAudioTapCapturer, is_coreaudio_tap_available};
