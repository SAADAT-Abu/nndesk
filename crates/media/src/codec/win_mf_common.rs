//! Windows Media Foundation shared runtime guards, hardware MFT enumeration ordering, async event
//! tracking and sample building tools.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    mem::size_of,
    ptr,
    sync::OnceLock,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;
use windows::{
    Win32::{
        Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        Media::MediaFoundation::{
            IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
            IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
            MF_E_NO_EVENTS_AVAILABLE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
            MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
            MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
            MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFStartup,
            MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
            MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
            MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
            MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
            MFVideoInterlace_Progressive,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    },
    core::{GUID, Interface},
};

use crate::codec::probe::{CodecDescriptor, classify_mft_backend};

/// Per-thread COM multithreaded apartment guard: held by `thread_local!`, ensuring `CoInitializeEx`
/// and `CoUninitialize`
/// run paired strictly on the same OS thread, never wrongly uninitializing across threads.
struct ThreadComGuard {
    owned: bool,
}

impl Drop for ThreadComGuard {
    /// Only revokes the COM reference this thread successfully obtained, so an external apartment
    /// is not broken.
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: this guard is only dropped when the same OS thread that created it exits,
            // strictly paired with this thread's `CoInitializeEx`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Releases the apartment before the thread function returns, avoiding the loader lock at Windows
/// thread exit.
pub(crate) struct MediaThreadComScope;

impl Drop for MediaThreadComScope {
    /// Media objects should be destroyed before this guard, so the apartment is not already invalid
    /// when they are released.
    fn drop(&mut self) {
        THREAD_COM_GUARD.with(|slot| drop(slot.borrow_mut().take()));
    }
}

thread_local! {
    static THREAD_COM_GUARD: RefCell<Option<ThreadComGuard>> = const { RefCell::new(None) };
}

/// Ensures the current OS thread has finished COM multithreaded apartment initialization
/// (idempotent, released in a pair by the thread-local guard at thread exit).
pub fn ensure_thread_com_initialized() -> Result<(), AppError> {
    THREAD_COM_GUARD.with(|slot| {
        if slot.borrow().is_some() {
            return Ok(());
        }
        // SAFETY: called once only when the current thread is not yet initialized, released in a
        // pair by `ThreadComGuard::drop` on the same thread.
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owned = com_hr == S_OK || com_hr == S_FALSE;
        if !owned && com_hr != RPC_E_CHANGED_MODE {
            return Err(AppError::Media(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: {com_hr:?}"
            )));
        }
        *slot.borrow_mut() = Some(ThreadComGuard { owned });
        Ok(())
    })
}

/// Process-wide singleton initialization guard for Media Foundation:
/// - every accessing thread completes COM initialization and its paired release at thread exit
///   through `ensure_thread_com_initialized`;
/// - `MFStartup` initializes only once in the process lifetime and never brings the platform
///   reference count back to 0,
///   avoiding the known Windows 10/11 platform defect where `MFShutdown(1->0)` unloads
///   RTWorkQ/vendor MFT factories and a later `MFStartup` + `MFTEnumEx`
///   triggers `0xc0000005` (STATUS_ACCESS_VIOLATION) (consistent with Chromium / OBS practice).
pub struct MfRuntimeGuard {
    _private: (),
}

impl MfRuntimeGuard {
    /// Ensures COM is ready on the current thread and the process-wide Media Foundation platform
    /// has finished its one-time initialization.
    pub fn acquire() -> Result<Self, AppError> {
        ensure_thread_com_initialized()?;
        static MF_PLATFORM_READY: OnceLock<Result<(), String>> = OnceLock::new();
        let init = MF_PLATFORM_READY.get_or_init(|| {
            // SAFETY: calls `MFStartup` once per process, so later MFT enumeration and hardware
            // codecs can start and stop repeatedly in safety.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|err| format!("MFStartup failed: {err}"))
        });
        init.clone().map_err(AppError::Media)?;
        Ok(Self { _private: () })
    }
}

/// RAII cleanup guard of an activated `IMFActivate`: calls `ShutdownObject` automatically when
/// initialization fails midway, preventing hardware session leaks.
pub struct ActivatedMftGuard {
    activate: Option<IMFActivate>,
}

impl ActivatedMftGuard {
    /// Takes over an `IMFActivate` handle that has just completed `ActivateObject`.
    pub fn new(activate: IMFActivate) -> Self {
        Self {
            activate: Some(activate),
        }
    }

    /// After initialization fully succeeds it lifts the failure rollback protection and hands over
    /// `IMFActivate` ownership.
    pub fn into_inner(mut self) -> IMFActivate {
        self.activate
            .take()
            .expect("ActivatedMftGuard::into_inner called once")
    }
}

impl Drop for ActivatedMftGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.activate.take() {
            // SAFETY: only runs on an early return from a construction failure, ensuring the
            // activated hardware MFT returns its GPU slot immediately.
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

/// A single enumerated hardware MFT candidate, with its activation object and vendor score.
pub struct HardwareMftCandidate {
    pub activate: IMFActivate,
    pub descriptor: CodecDescriptor,
}

/// Enumerates every local Windows Media Foundation hardware video encoder and decoder (H.264 &
/// HEVC).
pub fn enumerate_hardware_mfts() -> Result<(Vec<CodecDescriptor>, Vec<CodecDescriptor>), AppError> {
    let _runtime = MfRuntimeGuard::acquire()?;
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();

    for codec in [VideoCodecKind::Hevc, VideoCodecKind::H264] {
        for cand in find_hardware_mfts(codec, true)? {
            encoders.push(cand.descriptor);
        }
        for cand in find_hardware_mfts(codec, false)? {
            decoders.push(cand.descriptor);
        }
    }
    Ok((encoders, decoders))
}

/// Enumerates usable hardware MFTs by video codec and encode/decode direction, sorted descending by
/// vendor priority (NVENC > AMF > QSV).
pub fn find_hardware_mfts(
    codec: VideoCodecKind,
    is_encoder: bool,
) -> Result<Vec<HardwareMftCandidate>, AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let category = if is_encoder {
        MFT_CATEGORY_VIDEO_ENCODER
    } else {
        MFT_CATEGORY_VIDEO_DECODER
    };
    let type_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let (in_type, out_type) = if is_encoder {
        (None, Some(&type_info as *const MFT_REGISTER_TYPE_INFO))
    } else {
        (Some(&type_info as *const MFT_REGISTER_TYPE_INFO), None)
    };
    // On Windows 10/11 the Microsoft H.264 / HEVC hardware D3D11VA decode MFTs are registered as
    // synchronous/local MFTs,
    // but once `IMFDXGIDeviceManager` is bound they run on the real GPU DXVA/D3D11VA hardware
    // decode pipeline.
    let flags = if is_encoder {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_LOCALMFT
            | MFT_ENUM_FLAG_SORTANDFILTER
    };

    let mut raw_list: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the array allocated by `MFTEnumEx` is reclaimed uniformly by `CoTaskMemFree` below,
    // with each element's ownership handed over.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            in_type,
            out_type,
            &mut raw_list,
            &mut count,
        )
        .map_err(|err| {
            AppError::Media(format!(
                "MFTEnumEx failed to enumerate hardware MFTs: {err}"
            ))
        })?;
    }

    let mut candidates = Vec::with_capacity(count as usize);
    if !raw_list.is_null() && count > 0 {
        // SAFETY: `raw_list` points at `count` COM `Option<IMFActivate>` slots.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_list, count as usize);
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    let friendly_name = read_friendly_name(&activate);
                    let backend = classify_mft_backend(&friendly_name);
                    let score = backend.priority_score();
                    candidates.push(HardwareMftCandidate {
                        activate,
                        descriptor: CodecDescriptor {
                            codec,
                            backend,
                            friendly_name,
                            is_hardware: true,
                            score,
                        },
                    });
                }
            }
            CoTaskMemFree(Some(raw_list.cast()));
        }
    }

    candidates.sort_by(|a, b| {
        b.descriptor
            .score
            .cmp(&a.descriptor.score)
            .then_with(|| a.descriptor.friendly_name.cmp(&b.descriptor.friendly_name))
    });
    Ok(candidates)
}

/// Maps the domain `VideoCodecKind` to a Media Foundation subtype GUID.
pub fn codec_to_mf_subtype(codec: VideoCodecKind) -> Result<GUID, AppError> {
    match codec {
        VideoCodecKind::H264 => Ok(MFVideoFormat_H264),
        VideoCodecKind::Hevc => Ok(MFVideoFormat_HEVC),
        VideoCodecKind::Av1 => Err(AppError::Media(
            "The MF hardware pipeline has not enabled the AV1 subtype yet".to_owned(),
        )),
    }
}

/// Reads the friendly name property of an `IMFActivate`, for vendor recognition and log
/// diagnostics.
pub fn read_friendly_name(activate: &IMFActivate) -> String {
    // SAFETY: `IMFActivate` inherits from `IMFAttributes`.
    unsafe {
        let len = activate
            .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or(0);
        if len == 0 {
            return "Windows Hardware MFT".to_owned();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        if activate
            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
            .is_ok()
        {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        } else {
            "Windows Hardware MFT".to_owned()
        }
    }
}

/// Unlocks an async MFT and tries to configure generic low-latency properties; returns whether that
/// MFT works in async event mode.
pub fn unlock_and_query_async(transform: &IMFTransform) -> Result<bool, AppError> {
    // SAFETY: reading and writing MFT top-level properties are all HRESULT checked.
    unsafe {
        let Ok(attrs) = transform.GetAttributes() else {
            return Ok(false);
        };
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async {
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(|err| {
                    AppError::Media(format!("Failed to unlock the async hardware MFT: {err}"))
                })?;
        }
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        Ok(is_async)
    }
}

/// Queries whether the MFT output stream allocates its own samples and the suggested minimum sample
/// capacity (shared by encoders and decoders).
pub fn query_output_stream_requirements(transform: &IMFTransform) -> Result<(bool, u32), AppError> {
    // SAFETY: a read-only query of the output stream properties.
    let info = unsafe {
        transform
            .GetOutputStreamInfo(0)
            .map_err(|err| AppError::Media(format!("GetOutputStreamInfo failed: {err}")))?
    };
    let flags = info.dwFlags;
    let provides = (flags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0
        || (flags & (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)) != 0;
    Ok((provides, info.cbSize))
}

/// Allocates a blank output `IMFSample` for an MFT that takes externally supplied samples (shared
/// by encoders and decoders).
pub fn allocate_output_sample(size: u32) -> Result<IMFSample, AppError> {
    // SAFETY: allocates a memory buffer of the given capacity and attaches it to the sample.
    unsafe {
        let buf = MFCreateMemoryBuffer(size).map_err(|err| {
            AppError::Media(format!("Failed to allocate the output buffer: {err}"))
        })?;
        let sample = MFCreateSample().map_err(|err| {
            AppError::Media(format!("Failed to allocate the output sample: {err}"))
        })?;
        sample
            .AddBuffer(&buf)
            .map_err(|err| AppError::Media(format!("Failed to attach the output buffer: {err}")))?;
        Ok(sample)
    }
}

/// Packs two `u32`s (high 32 bits / low 32 bits) into a Media Foundation `UINT64` attribute (frame
/// size, frame rate and so on).
pub const fn pack_u64(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// Unpacks a Media Foundation `UINT64` attribute into `(high, low)`.
pub const fn unpack_u64(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// Creates an `IMFSample` containing a copy of the given byte slice, setting the timestamp and
/// duration (in 100ns units).
pub fn create_memory_sample(
    bytes: &[u8],
    timestamp_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, AppError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| AppError::Media("The sample buffer exceeds the u32 limit".to_owned()))?;
    // SAFETY: locks `IMFMediaBuffer`, writes exactly `bytes.len()` bytes, then unlocks immediately
    // and sets the valid length.
    unsafe {
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(len)
            .map_err(|err| AppError::Media(format!("MFCreateMemoryBuffer failed: {err}")))?;
        let mut dst_ptr = ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .map_err(|err| AppError::Media(format!("IMFMediaBuffer::Lock failed: {err}")))?;
        if !dst_ptr.is_null() && !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
        }
        let unlock_res = buffer.Unlock();
        let len_res = buffer.SetCurrentLength(len);
        unlock_res
            .map_err(|err| AppError::Media(format!("IMFMediaBuffer::Unlock failed: {err}")))?;
        len_res.map_err(|err| {
            AppError::Media(format!("IMFMediaBuffer::SetCurrentLength failed: {err}"))
        })?;

        let sample = MFCreateSample()
            .map_err(|err| AppError::Media(format!("MFCreateSample failed: {err}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| AppError::Media(format!("IMFSample::AddBuffer failed: {err}")))?;
        let _ = sample.SetSampleTime(timestamp_100ns);
        let _ = sample.SetSampleDuration(duration_100ns);
        Ok(sample)
    }
}

/// Async MFT event counter, tracking not yet consumed `METransformNeedInput` and
/// `METransformHaveOutput` events.
pub struct AsyncMftEvents {
    generator: Option<IMFMediaEventGenerator>,
    pub need_input: usize,
    pub have_output: usize,
}

impl AsyncMftEvents {
    /// Creates the event tracker depending on whether async mode is used.
    pub fn new(transform: &IMFTransform, is_async: bool) -> Result<Self, AppError> {
        let generator = if is_async {
            Some(transform.cast::<IMFMediaEventGenerator>().map_err(|err| {
                AppError::Media(format!(
                    "The async MFT is missing IMFMediaEventGenerator: {err}"
                ))
            })?)
        } else {
            None
        };
        Ok(Self {
            generator,
            need_input: 0,
            have_output: 0,
        })
    }

    /// Returns whether it currently runs in async event-driven mode.
    pub fn is_async(&self) -> bool {
        self.generator.is_some()
    }

    /// Drains every ready event without blocking, updating the `need_input` and `have_output`
    /// counts.
    pub fn drain_nonblocking(&mut self) -> Result<(), AppError> {
        let Some(generator) = &self.generator else {
            return Ok(());
        };
        loop {
            // SAFETY: reads queue events without blocking using `MF_EVENT_FLAG_NO_WAIT`.
            match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType().unwrap_or(0) };
                    if kind == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "Failed to read the async MFT event: {err}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Polls boundedly for at least one async event before the absolute deadline `deadline` (only
    /// using `MF_EVENT_FLAG_NO_WAIT`,
    /// fully preventing `GetEvent(0)` from blocking forever in a deadlock when the driver
    /// misbehaves).
    /// In the first 4ms it uses `yield_now()` for sub-millisecond responsiveness, so the Windows
    /// default 15.6ms timer granularity does not slow hardware encode/decode latency;
    /// after 4ms it backs off to `sleep(1ms)` so abnormal waits do not spin and max out the CPU.
    /// Returns `Ok(true)` when an event arrives and `Ok(false)` on timeout.
    pub fn wait_for_event_until(&mut self, deadline: Instant) -> Result<bool, AppError> {
        let Some(generator) = &self.generator else {
            return Ok(false);
        };
        let spin_until = Instant::now() + Duration::from_millis(4);
        loop {
            // SAFETY: always probes without blocking using `MF_EVENT_FLAG_NO_WAIT`, guaranteeing
            // the deadline is respected strictly.
            match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType().unwrap_or(0) };
                    if kind == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    }
                    return Ok(true);
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(false);
                    }
                    if now < spin_until {
                        std::thread::yield_now();
                    } else {
                        let sleep_for = deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(1));
                        std::thread::sleep(sleep_for);
                    }
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "Failed to wait for the async MFT event: {err}"
                    )));
                }
            }
        }
    }
}

/// Helper reading a `UINT32` key value from `IMFAttributes`, returning `None` when missing.
pub fn get_attr_u32(attrs: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: a read-only property query.
    unsafe { attrs.GetUINT32(key).ok() }
}

/// Helper reading a `UINT64` key value from `IMFAttributes`, returning `None` when missing.
pub fn get_attr_u64(attrs: &IMFAttributes, key: &GUID) -> Option<u64> {
    // SAFETY: a read-only property query.
    unsafe { attrs.GetUINT64(key).ok() }
}

/// Helper safely reading a fixed-size struct property (such as `MFVideoArea`).
pub fn get_attr_struct<T: Default>(attrs: &IMFAttributes, key: &GUID) -> Option<T> {
    let mut val = T::default();
    let len = size_of::<T>();
    // SAFETY: writes `T` as a byte slice and then returns it.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&mut val as *mut T).cast::<u8>(), len) };
    let mut written = 0u32;
    let res = unsafe { attrs.GetBlob(key, bytes, Some(&mut written)) };
    if res.is_ok() && written as usize == len {
        Some(val)
    } else {
        None
    }
}

/// Builds a standard video `IMFMediaType` (common geometry/frame rate/progressive properties,
/// adding the average bitrate on demand).
pub fn build_video_media_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: Option<u32>,
) -> Result<IMFMediaType, AppError> {
    // SAFETY: builds and fills the standard `IMFMediaType` fields.
    unsafe {
        let mt: IMFMediaType = MFCreateMediaType()
            .map_err(|err| AppError::Media(format!("MFCreateMediaType failed: {err}")))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| AppError::Media(format!("Failed to set the major media type: {err}")))?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|err| AppError::Media(format!("Failed to set the media subtype: {err}")))?;
        if let Some(bps) = bitrate_bps {
            mt.SetUINT32(&MF_MT_AVG_BITRATE, bps).map_err(|err| {
                AppError::Media(format!("Failed to set the target bitrate: {err}"))
            })?;
        }
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|err| AppError::Media(format!("Failed to set progressive scan: {err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|err| AppError::Media(format!("Failed to set the frame size: {err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|err| AppError::Media(format!("Failed to set the frame rate: {err}")))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|err| {
                AppError::Media(format!("Failed to set the pixel aspect ratio: {err}"))
            })?;
        Ok(mt)
    }
}

/// Copies the `IMFSample` produced by encoding into the caller's reused `out` buffer and returns
/// its `CleanPoint` flag.
pub fn read_encoded_sample_into_vec(
    sample: &IMFSample,
    out: &mut Vec<u8>,
) -> Result<bool, AppError> {
    // SAFETY: reads the current valid bytes after converting to a contiguous buffer and unlocks in
    // a pair.
    unsafe {
        let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|err| AppError::Media(format!("ConvertToContiguousBuffer failed: {err}")))?;
        let mut src_ptr = ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut src_ptr, None, Some(&mut cur_len))
            .map_err(|err| {
                AppError::Media(format!("Failed to lock the encoding output buffer: {err}"))
            })?;
        out.clear();
        if !src_ptr.is_null() && cur_len > 0 {
            let slice = std::slice::from_raw_parts(src_ptr, cur_len as usize);
            out.extend_from_slice(slice);
        }
        buffer.Unlock().map_err(|err| {
            AppError::Media(format!(
                "Failed to unlock the encoding output buffer: {err}"
            ))
        })?;
        Ok(clean_point)
    }
}
