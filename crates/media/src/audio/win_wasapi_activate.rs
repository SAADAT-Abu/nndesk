//! Windows WASAPI render endpoint resolution, the silent keepalive stream (`SilentRenderKeepAlive`)
//! and
//! the Win10 Build 20348+ `ActivateAudioInterfaceAsync` process tree exclusion loopback activator.
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    mem,
    os::windows::ffi::OsStrExt,
    ptr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, E_POINTER, HANDLE, S_OK},
        Media::Audio::{
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
            AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, IAudioCaptureClient, IAudioClient, IAudioClock,
            IMMDevice, IMMDeviceEnumerator, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX,
            WAVEFORMATEXTENSIBLE, eConsole, eRender,
        },
        System::Com::{CLSCTX_ALL, CoTaskMemFree},
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR},
};

use crate::audio::{STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE};

/// Standard `WAVE_FORMAT_IEEE_FLOAT` constant (`0x0003`).
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
/// Standard `WAVE_FORMAT_EXTENSIBLE` constant (`0xFFFE`).
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID.
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_PCM` GUID.
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
/// COM `VT_BLOB` variant type code (`65`).
const VT_BLOB_TAG: u16 = 65;
/// WASAPI shared mode ring buffer duration (40ms = 400,000 x 100ns).
pub(crate) const HNS_BUFFER_DURATION_40MS: i64 = 400_000;
/// Bounded wait cap for async Process Loopback activation.
const ACTIVATE_ASYNC_TIMEOUT: Duration = Duration::from_millis(800);

#[link(name = "mmdevapi")]
unsafe extern "system" {
    fn ActivateAudioInterfaceAsync(
        device_interface_path: PCWSTR,
        riid: *const GUID,
        activation_params: *const RawPropVariantBlob,
        completion_handler: *mut c_void,
        activation_operation: *mut *mut c_void,
    ) -> HRESULT;
}

/// Binary-compatible memory layout of the standard Win32 `PROPVARIANT` `VT_BLOB`.
#[repr(C)]
struct RawPropVariantBlob {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    cb_size: u32,
    p_blob_data: *const u8,
}

/// WASAPI underlying sample encoding format (fully covering 16/24/32-bit integer and 32-bit float
/// devices).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WasapiSampleEncoding {
    Float32,
    Pcm16,
    Pcm24Packed,
    Pcm32,
}

/// Group of capture clients activated and finished with `Initialize` + `SetEventHandle`.
pub(crate) struct ActivatedLoopbackCapture {
    pub audio_client: IAudioClient,
    pub capture_client: IAudioCaptureClient,
    /// Optional device clock: used to tell momentary scheduling timeouts from sample gaps caused by
    /// the real device timeline advancing.
    pub audio_clock: Option<IAudioClock>,
    pub src_rate: u32,
    pub src_channels: usize,
    pub encoding: WasapiSampleEncoding,
}

pub(crate) use crate::audio::win_wasapi_keepalive::SilentRenderKeepAlive;

/// COM object for the async completion callback of `ActivateAudioInterfaceAsync` (implementing
/// `IAgileObject` to support free callbacks across apartments).
#[repr(C)]
struct ActivateCompletionCom {
    vtbl: *const ActivateCompletionVtbl,
    refs: AtomicU32,
    state: Arc<(Mutex<Option<HRESULT>>, Condvar)>,
}

#[repr(C)]
struct ActivateCompletionVtbl {
    base: IUnknown_Vtbl,
    activate_completed: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

const IID_ACTIVATE_COMPLETION_HANDLER: GUID =
    GUID::from_u128(0x41d949ab_9862_444a_80f6_c261334da5eb);
const IID_AGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

static ACTIVATE_COMPLETION_VTBL: ActivateCompletionVtbl = ActivateCompletionVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: completion_qi,
        AddRef: completion_add_ref,
        Release: completion_release,
    },
    activate_completed: completion_activate_completed,
};

/// Implements the completion handler's `QueryInterface`: answers `IUnknown`, `IAgileObject` and
/// `IActivateAudioInterfaceCompletionHandler`.
unsafe extern "system" fn completion_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let req = unsafe { *iid };
    if req == IUnknown::IID || req == IID_ACTIVATE_COMPLETION_HANDLER || req == IID_AGILE_OBJECT {
        unsafe {
            *out = this;
            let _ = completion_add_ref(this);
        }
        S_OK
    } else {
        unsafe { *out = ptr::null_mut() };
        E_NOINTERFACE
    }
}

/// Atomically increments the COM reference count.
unsafe extern "system" fn completion_add_ref(this: *mut c_void) -> u32 {
    let obj = unsafe { &*this.cast::<ActivateCompletionCom>() };
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

/// Atomically decrements the COM reference count, reclaiming heap memory safely when it reaches
/// zero.
unsafe extern "system" fn completion_release(this: *mut c_void) -> u32 {
    let prev = unsafe {
        (*this.cast::<ActivateCompletionCom>())
            .refs
            .fetch_sub(1, Ordering::Release)
    };
    let rem = prev.saturating_sub(1);
    if rem == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this.cast::<ActivateCompletionCom>())) };
    }
    rem
}

/// Receives the WASAPI async activation completion signal and wakes the waiter.
unsafe extern "system" fn completion_activate_completed(
    this: *mut c_void,
    _operation: *mut c_void,
) -> HRESULT {
    if !this.is_null() {
        let obj = unsafe { &*this.cast::<ActivateCompletionCom>() };
        let (lock, cvar) = &*obj.state;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some(S_OK);
        cvar.notify_all();
    }
    S_OK
}

/// Resolves the target render endpoint `IMMDevice` (strictly limited to the `eRender` output
/// direction, never falling back to opening the physical microphone).
pub(crate) fn resolve_wasapi_render_endpoint(
    enumerator: &IMMDeviceEnumerator,
    endpoint_id: Option<&str>,
) -> Result<IMMDevice, AppError> {
    if let Some(id) = endpoint_id {
        let wide: Vec<u16> = std::ffi::OsStr::new(id)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        return unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(|err| {
            AppError::NotFound(format!(
                "The specified WASAPI output endpoint `{id}` was not found: {err}"
            ))
        });
    }
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|err| {
        AppError::NotFound(format!(
            "This computer has no usable default audio playback output endpoint (refused to fall back to the microphone): {err}"
        ))
    })
}

/// Activates `IAudioClient` through the raw vtable of `IMMDevice::Activate`.
pub(crate) fn activate_audio_client_on_device(
    device: &IMMDevice,
) -> Result<IAudioClient, AppError> {
    let mut raw_client: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        (Interface::vtable(device).Activate)(
            Interface::as_raw(device),
            &IAudioClient::IID,
            CLSCTX_ALL,
            ptr::null(),
            &mut raw_client,
        )
    };
    hr.ok().map_err(|err| {
        AppError::Media(format!("IMMDevice::Activate(IAudioClient) failed: {err}"))
    })?;
    if raw_client.is_null() {
        return Err(AppError::Media(
            "Activate returned a null IAudioClient pointer".to_owned(),
        ));
    }
    Ok(unsafe { IAudioClient::from_raw(raw_client) })
}

/// Creates a loopback stream excluding the current process tree through
/// `ActivateAudioInterfaceAsync` on Windows 10 Build 20348+.
pub(crate) fn init_process_exclude_loopback(
    capture_event: HANDLE,
) -> Result<ActivatedLoopbackCapture, AppError> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let prop = RawPropVariantBlob {
        vt: VT_BLOB_TAG,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        cb_size: mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        p_blob_data: (&raw const params).cast::<u8>(),
    };

    let state = Arc::new((Mutex::new(None::<HRESULT>), Condvar::new()));
    let handler_ptr = Box::into_raw(Box::new(ActivateCompletionCom {
        vtbl: &ACTIVATE_COMPLETION_VTBL,
        refs: AtomicU32::new(1),
        state: Arc::clone(&state),
    }));
    let mut op_raw: *mut c_void = ptr::null_mut();
    let async_hr = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            &raw const prop,
            handler_ptr.cast::<c_void>(),
            &mut op_raw,
        )
    };
    unsafe {
        let _ = completion_release(handler_ptr.cast::<c_void>());
    }
    async_hr.ok().map_err(|err| {
        AppError::Media(format!(
            "ActivateAudioInterfaceAsync(ProcessLoopback) failed: {err}"
        ))
    })?;
    if op_raw.is_null() {
        return Err(AppError::Media(
            "ProcessLoopback returned a null async operation handle".to_owned(),
        ));
    }
    let operation = unsafe {
        windows::Win32::Media::Audio::IActivateAudioInterfaceAsyncOperation::from_raw(op_raw)
    };

    let (lock, cvar) = &*state;
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let deadline = Instant::now() + ACTIVATE_ASYNC_TIMEOUT;
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err(AppError::Timeout(
                "Timed out waiting for ProcessLoopback activation".to_owned(),
            ));
        }
        let (next, _) = cvar
            .wait_timeout(guard, deadline.saturating_duration_since(now))
            .unwrap_or_else(|p| p.into_inner());
        guard = next;
    }
    drop(guard);

    let mut activate_hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut activate_hr, &mut unk) }
        .map_err(|err| AppError::Media(format!("The GetActivateResult call failed: {err}")))?;
    activate_hr.ok().map_err(|err| {
        AppError::Media(format!(
            "The ProcessLoopback activation result failed: {err}"
        ))
    })?;
    let audio_client: IAudioClient = unk
        .ok_or_else(|| {
            AppError::Media("The ProcessLoopback activation interface is null".to_owned())
        })?
        .cast()
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to convert the ProcessLoopback IAudioClient: {err}"
            ))
        })?;

    let target_fmt = build_float32_48k_stereo_waveformat();
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            HNS_BUFFER_DURATION_40MS,
            0,
            &raw const target_fmt,
            None,
        )
    }
    .map_err(|err| AppError::Media(format!("ProcessLoopback Initialize failed: {err}")))?;
    unsafe { audio_client.SetEventHandle(capture_event) }
        .map_err(|err| AppError::Media(format!("ProcessLoopback SetEventHandle failed: {err}")))?;
    let capture_client: IAudioCaptureClient =
        unsafe { audio_client.GetService() }.map_err(|err| {
            AppError::Media(format!(
                "ProcessLoopback GetService(IAudioCaptureClient) failed: {err}"
            ))
        })?;
    let audio_clock: Option<IAudioClock> = unsafe { audio_client.GetService() }.ok();
    Ok(ActivatedLoopbackCapture {
        audio_client,
        capture_client,
        audio_clock,
        src_rate: STREAM_AUDIO_SAMPLE_RATE,
        src_channels: usize::from(STREAM_AUDIO_CHANNELS),
        encoding: WasapiSampleEncoding::Float32,
    })
}

/// Initializes a loopback stream on a regular `IMMDevice` render endpoint (requesting 48kHz F32
/// auto conversion first, falling back to the native MixFormat on failure).
pub(crate) fn init_endpoint_loopback(
    endpoint: &IMMDevice,
    capture_event: HANDLE,
) -> Result<ActivatedLoopbackCapture, AppError> {
    let audio_client = activate_audio_client_on_device(endpoint)?;
    let target_fmt = build_float32_48k_stereo_waveformat();
    let auto_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    let (src_rate, src_channels, encoding) = if unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            auto_flags,
            HNS_BUFFER_DURATION_40MS,
            0,
            &raw const target_fmt,
            None,
        )
    }
    .is_ok()
    {
        (
            STREAM_AUDIO_SAMPLE_RATE,
            usize::from(STREAM_AUDIO_CHANNELS),
            WasapiSampleEncoding::Float32,
        )
    } else {
        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|err| AppError::Media(format!("GetMixFormat failed: {err}")))?;
        let parsed = unsafe { parse_waveformat(mix_ptr) };
        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                HNS_BUFFER_DURATION_40MS,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        let (r, ch, enc) = parsed?;
        init_res.map_err(|err| {
            AppError::Media(format!("Endpoint Loopback Initialize failed: {err}"))
        })?;
        (r, ch, enc)
    };

    unsafe { audio_client.SetEventHandle(capture_event) }.map_err(|err| {
        AppError::Media(format!("Endpoint Loopback SetEventHandle failed: {err}"))
    })?;
    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|err| AppError::Media(format!("Failed to get IAudioCaptureClient: {err}")))?;
    let audio_clock: Option<IAudioClock> = unsafe { audio_client.GetService() }.ok();
    Ok(ActivatedLoopbackCapture {
        audio_client,
        capture_client,
        audio_clock,
        src_rate,
        src_channels,
        encoding,
    })
}

/// Builds a standard 48kHz stereo 32-bit IEEE Float `WAVEFORMATEX`.
const fn build_float32_48k_stereo_waveformat() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: STREAM_AUDIO_CHANNELS as u16,
        nSamplesPerSec: STREAM_AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: STREAM_AUDIO_SAMPLE_RATE * (STREAM_AUDIO_CHANNELS as u32) * 4,
        nBlockAlign: (STREAM_AUDIO_CHANNELS as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Parses an unaligned packed `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` to get the sample rate,
/// channel count and sample encoding.
unsafe fn parse_waveformat(
    fmt_ptr: *const WAVEFORMATEX,
) -> Result<(u32, usize, WasapiSampleEncoding), AppError> {
    if fmt_ptr.is_null() {
        return Err(AppError::Media("The MixFormat pointer is null".to_owned()));
    }
    let wf = unsafe { ptr::read_unaligned(fmt_ptr) };
    let (tag, bits) = (wf.wFormatTag, wf.wBitsPerSample);
    let encoding = match (tag, bits) {
        (WAVE_FORMAT_IEEE_FLOAT_TAG, 32) => WasapiSampleEncoding::Float32,
        (t, 16) if u32::from(t) == WAVE_FORMAT_PCM => WasapiSampleEncoding::Pcm16,
        (t, 24) if u32::from(t) == WAVE_FORMAT_PCM => WasapiSampleEncoding::Pcm24Packed,
        (t, 32) if u32::from(t) == WAVE_FORMAT_PCM => WasapiSampleEncoding::Pcm32,
        (WAVE_FORMAT_EXTENSIBLE_TAG, 32 | 24 | 16) => {
            let sub =
                unsafe { ptr::read_unaligned(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>()) }.SubFormat;
            if sub == SUBTYPE_IEEE_FLOAT && bits == 32 {
                WasapiSampleEncoding::Float32
            } else if sub == SUBTYPE_PCM && bits == 16 {
                WasapiSampleEncoding::Pcm16
            } else if sub == SUBTYPE_PCM && bits == 24 {
                WasapiSampleEncoding::Pcm24Packed
            } else if sub == SUBTYPE_PCM && bits == 32 {
                WasapiSampleEncoding::Pcm32
            } else {
                return Err(AppError::Media(format!(
                    "Unsupported WASAPI Extensible subformat: bits={bits}"
                )));
            }
        }
        _ => {
            return Err(AppError::Media(format!(
                "Unsupported WASAPI format: tag={tag}, bits={bits}"
            )));
        }
    };
    Ok((
        wf.nSamplesPerSec,
        usize::from(wf.nChannels).max(1),
        encoding,
    ))
}
