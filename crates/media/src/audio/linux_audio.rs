//! Linux PulseAudio / PipeWire `.monitor` system loopback audio probe and low-latency capturer.
//!
//! Loads `libpulse.so.0` with `dlopen` at runtime and captures with a signal-wakeable threaded
//! mainloop
//! in 48kHz stereo 10ms frames, avoiding `pa_simple_read` being uncancellable while the source is
//! SUSPENDED,
//! which would leak a detached thread on shutdown; it also keeps zero build-time dependency on
//! `libpulse-dev`.
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_char, c_int, c_void},
    process::Command,
    ptr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cpal::traits::{DeviceTrait, HostTrait};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use libloading::Library;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

use crate::audio::{
    OPUS_AUDIO_FRAME_MS, OpusAudioEncoder, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    devices::normalize_device_selector, samples_per_frame,
};

/// Cap of the bounded audio frame queue (6 frames x 10ms = 60ms); when the consumer lags, old
/// frames are dropped so audio latency does not accumulate.
const MAX_QUEUED_LINUX_AUDIO_FRAMES: usize = 6;
/// Cap of PulseAudio raw byte staging; beyond it the oldest data is dropped in whole 10ms frames,
/// so a slow encoder cannot pile up without bound.
const MAX_PENDING_PULSE_BYTES: usize = 256 * 1024;
/// Per-item timeout of async context/stream setup; the cancel flag interrupts this poll without
/// relying on an unbounded wait.
const PULSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Total cap on how long the constructor waits for the worker thread to finish initializing,
/// leaving room for both the context and stream stages.
const PULSE_INIT_WAIT_TIMEOUT: Duration = Duration::from_secs(11);

const PA_SAMPLE_FLOAT32LE: c_int = 5;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;

/// Bounded audio frame queue delivery: when full, the oldest frame is dropped to keep the newest
/// and counted explicitly; returns `false` only when the channel is disconnected.
fn push_frame_drop_oldest(
    tx: &Sender<AudioFrame>,
    rx_for_drop: &Receiver<AudioFrame>,
    frame: AudioFrame,
    dropped_frames: &AtomicU64,
) -> bool {
    let mut pending = frame;
    for _ in 0..(MAX_QUEUED_LINUX_AUDIO_FRAMES + 2) {
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                pending = returned;
                if rx_for_drop.try_recv().is_ok() {
                    dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
    // Space still cannot be freed under extreme concurrency: the current frame is counted as
    // dropped, but the capture thread keeps serving later audio.
    dropped_frames.fetch_add(1, Ordering::Relaxed);
    true
}

/// Even on lock poisoning the queue/wakeup state machine stays recoverable, so the audio shutdown
/// path cannot block forever because of panic poisoning.
fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[repr(C)]
struct PaThreadedMainloop {
    _private: [u8; 0],
}
#[repr(C)]
struct PaContext {
    _private: [u8; 0],
}
#[repr(C)]
struct PaStream {
    _private: [u8; 0],
}

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaThreadedMainloopNewFn = unsafe extern "C" fn() -> *mut PaThreadedMainloop;
type PaThreadedMainloopGetApiFn = unsafe extern "C" fn(*mut PaThreadedMainloop) -> *mut c_void;
type PaThreadedMainloopStartFn = unsafe extern "C" fn(*mut PaThreadedMainloop) -> c_int;
type PaThreadedMainloopStopFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
type PaThreadedMainloopFreeFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
type PaThreadedMainloopLockFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
type PaThreadedMainloopUnlockFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
type PaThreadedMainloopWaitFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
type PaThreadedMainloopSignalFn = unsafe extern "C" fn(*mut PaThreadedMainloop, c_int);
type PaContextNewFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut PaContext;
type PaContextConnectFn =
    unsafe extern "C" fn(*mut PaContext, *const c_char, c_int, *const c_void) -> c_int;
type PaContextGetStateFn = unsafe extern "C" fn(*const PaContext) -> c_int;
type PaContextDisconnectFn = unsafe extern "C" fn(*mut PaContext);
type PaContextUnrefFn = unsafe extern "C" fn(*mut PaContext);
type PaStreamNewFn = unsafe extern "C" fn(
    *mut PaContext,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
) -> *mut PaStream;
type PaStreamConnectRecordFn =
    unsafe extern "C" fn(*mut PaStream, *const c_char, *const PaBufferAttr, c_int) -> c_int;
type PaStreamGetStateFn = unsafe extern "C" fn(*const PaStream) -> c_int;
type PaStreamReadCallbackFn = unsafe extern "C" fn(*mut PaStream, usize, *mut c_void);
type PaStreamStateCallbackFn = unsafe extern "C" fn(*mut PaStream, *mut c_void);
type PaStreamSetReadCallbackFn =
    unsafe extern "C" fn(*mut PaStream, Option<PaStreamReadCallbackFn>, *mut c_void);
type PaStreamSetStateCallbackFn =
    unsafe extern "C" fn(*mut PaStream, Option<PaStreamStateCallbackFn>, *mut c_void);
type PaStreamPeekFn = unsafe extern "C" fn(*mut PaStream, *mut *const c_void, *mut usize) -> c_int;
type PaStreamDropFn = unsafe extern "C" fn(*mut PaStream) -> c_int;
type PaStreamDisconnectFn = unsafe extern "C" fn(*mut PaStream) -> c_int;
type PaStreamUnrefFn = unsafe extern "C" fn(*mut PaStream);

/// Function table of the dynamically loaded `libpulse.so.0`; all pointers are only used while
/// holding the corresponding mainloop lock.
struct PulseApi {
    _lib: Library,
    mainloop_new: PaThreadedMainloopNewFn,
    mainloop_get_api: PaThreadedMainloopGetApiFn,
    mainloop_start: PaThreadedMainloopStartFn,
    mainloop_stop: PaThreadedMainloopStopFn,
    mainloop_free: PaThreadedMainloopFreeFn,
    mainloop_lock: PaThreadedMainloopLockFn,
    mainloop_unlock: PaThreadedMainloopUnlockFn,
    mainloop_wait: PaThreadedMainloopWaitFn,
    mainloop_signal: PaThreadedMainloopSignalFn,
    context_new: PaContextNewFn,
    context_connect: PaContextConnectFn,
    context_get_state: PaContextGetStateFn,
    context_disconnect: PaContextDisconnectFn,
    context_unref: PaContextUnrefFn,
    stream_new: PaStreamNewFn,
    stream_connect_record: PaStreamConnectRecordFn,
    stream_get_state: PaStreamGetStateFn,
    stream_set_read_callback: PaStreamSetReadCallbackFn,
    stream_set_state_callback: PaStreamSetStateCallbackFn,
    stream_peek: PaStreamPeekFn,
    stream_drop: PaStreamDropFn,
    stream_disconnect: PaStreamDisconnectFn,
    stream_unref: PaStreamUnrefFn,
}

// SAFETY: `PulseApi` only holds an immutable dynamic library handle and C function pointers,
// without any stream state.
unsafe impl Send for PulseApi {}
// SAFETY: as above; concurrent access to a given context/stream is serialized by the threaded
// mainloop lock.
unsafe impl Sync for PulseApi {}

static PULSE_API: OnceLock<Result<PulseApi, String>> = OnceLock::new();

/// Copies a C function pointer from the dynamic library, reporting missing symbols uniformly so
/// link errors are not exposed only at runtime.
unsafe fn load_symbol<T: Copy>(
    lib: &Library,
    name: &'static [u8],
    label: &str,
) -> Result<T, String> {
    // SAFETY: every name the caller provides is NUL-terminated, and every T is the function pointer
    // type of the corresponding C signature.
    unsafe { lib.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|err| format!("Missing symbol {label}: {err}"))
}

/// Loads `libpulse.so.0` dynamically at runtime (compatible with both PulseAudio and PipeWire's
/// compatibility layer).
fn load_pulse_api() -> Result<&'static PulseApi, AppError> {
    let result = PULSE_API.get_or_init(|| {
        // SAFETY: resolves the stable PulseAudio C ABI symbols dynamically by the standard SONAME.
        unsafe {
            let lib = Library::new("libpulse.so.0")
                .or_else(|_| Library::new("libpulse.so"))
                .map_err(|err| format!("Cannot dynamically load libpulse.so.0: {err}"))?;
            Ok(PulseApi {
                mainloop_new: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_new\0",
                    "pa_threaded_mainloop_new",
                )?,
                mainloop_get_api: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_get_api\0",
                    "pa_threaded_mainloop_get_api",
                )?,
                mainloop_start: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_start\0",
                    "pa_threaded_mainloop_start",
                )?,
                mainloop_stop: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_stop\0",
                    "pa_threaded_mainloop_stop",
                )?,
                mainloop_free: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_free\0",
                    "pa_threaded_mainloop_free",
                )?,
                mainloop_lock: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_lock\0",
                    "pa_threaded_mainloop_lock",
                )?,
                mainloop_unlock: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_unlock\0",
                    "pa_threaded_mainloop_unlock",
                )?,
                mainloop_wait: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_wait\0",
                    "pa_threaded_mainloop_wait",
                )?,
                mainloop_signal: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_signal\0",
                    "pa_threaded_mainloop_signal",
                )?,
                context_new: load_symbol(&lib, b"pa_context_new\0", "pa_context_new")?,
                context_connect: load_symbol(&lib, b"pa_context_connect\0", "pa_context_connect")?,
                context_get_state: load_symbol(
                    &lib,
                    b"pa_context_get_state\0",
                    "pa_context_get_state",
                )?,
                context_disconnect: load_symbol(
                    &lib,
                    b"pa_context_disconnect\0",
                    "pa_context_disconnect",
                )?,
                context_unref: load_symbol(&lib, b"pa_context_unref\0", "pa_context_unref")?,
                stream_new: load_symbol(&lib, b"pa_stream_new\0", "pa_stream_new")?,
                stream_connect_record: load_symbol(
                    &lib,
                    b"pa_stream_connect_record\0",
                    "pa_stream_connect_record",
                )?,
                stream_get_state: load_symbol(
                    &lib,
                    b"pa_stream_get_state\0",
                    "pa_stream_get_state",
                )?,
                stream_set_read_callback: load_symbol(
                    &lib,
                    b"pa_stream_set_read_callback\0",
                    "pa_stream_set_read_callback",
                )?,
                stream_set_state_callback: load_symbol(
                    &lib,
                    b"pa_stream_set_state_callback\0",
                    "pa_stream_set_state_callback",
                )?,
                stream_peek: load_symbol(&lib, b"pa_stream_peek\0", "pa_stream_peek")?,
                stream_drop: load_symbol(&lib, b"pa_stream_drop\0", "pa_stream_drop")?,
                stream_disconnect: load_symbol(
                    &lib,
                    b"pa_stream_disconnect\0",
                    "pa_stream_disconnect",
                )?,
                stream_unref: load_symbol(&lib, b"pa_stream_unref\0", "pa_stream_unref")?,
                _lib: lib,
            })
        }
    });
    result.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// Mainloop wakeup handle shared by the capturer's Drop and the worker thread; the Mutex also
/// protects the pointer's lifetime.
struct PulseWake {
    api: &'static PulseApi,
    mainloop: Mutex<usize>,
}

impl PulseWake {
    fn new(api: &'static PulseApi) -> Self {
        Self {
            api,
            mainloop: Mutex::new(0),
        }
    }

    /// The worker thread publishes the mainloop once the stream is ready; a Drop before publishing
    /// only needs to set the stop flag.
    fn register(&self, mainloop: *mut PaThreadedMainloop) {
        *lock_unpoison(&self.mainloop) = mainloop as usize;
    }

    /// The worker thread removes the pointer before destroying the stream; it shares the lock with
    /// signal, so a signal/free race can never occur.
    fn clear(&self) {
        *lock_unpoison(&self.mainloop) = 0;
    }

    /// Signals inside the mainloop lock, waking the capture thread waiting in
    /// `pa_threaded_mainloop_wait`.
    fn signal(&self) {
        let guard = lock_unpoison(&self.mainloop);
        let mainloop = *guard as *mut PaThreadedMainloop;
        if mainloop.is_null() {
            return;
        }
        // SAFETY: the guard stops the worker thread from concurrently clearing/freeing; the
        // mainloop lock satisfies PulseAudio's calling convention.
        unsafe {
            (self.api.mainloop_lock)(mainloop);
            (self.api.mainloop_signal)(mainloop, 0);
            (self.api.mainloop_unlock)(mainloop);
        }
    }
}

/// The C callbacks only signal, without allocating or touching Rust queues; data peek/drop is done
/// uniformly by the worker thread inside the mainloop lock.
struct PulseCallbackContext {
    mainloop: *mut PaThreadedMainloop,
    signal: PaThreadedMainloopSignalFn,
}

/// Forwards PulseAudio callbacks to the mainloop signal; the userdata lifetime is guaranteed by the
/// `PulseStream` Box.
unsafe extern "C" fn signal_pulse_callback(userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: userdata is the `PulseCallbackContext` at a stable address inside `PulseStream`, and
    // the stream is not destroyed during callbacks.
    let context = unsafe { &*userdata.cast::<PulseCallbackContext>() };
    // SAFETY: PulseAudio calls this in a callback context holding the mainloop lock, and signal is
    // a documented allowed operation.
    unsafe { (context.signal)(context.mainloop, 0) };
}

/// PulseAudio read callback (wakes the worker thread when data is readable).
unsafe extern "C" fn pulse_read_callback(
    _stream: *mut PaStream,
    _nbytes: usize,
    userdata: *mut c_void,
) {
    // SAFETY: only forwards the opaque userdata, without dereferencing the stream.
    unsafe { signal_pulse_callback(userdata) };
}

/// PulseAudio state callback (FAILED/TERMINATED must also wake, so it does not get stuck in a
/// no-data wait).
unsafe extern "C" fn pulse_state_callback(_stream: *mut PaStream, userdata: *mut c_void) {
    // SAFETY: only forwards the opaque userdata, without dereferencing the stream.
    unsafe { signal_pulse_callback(userdata) };
}

/// PulseAudio context/stream owned exclusively by the worker thread; Drop releases them on the same
/// thread per the mainloop conventions.
struct PulseStream {
    api: &'static PulseApi,
    wake: Arc<PulseWake>,
    mainloop: *mut PaThreadedMainloop,
    mainloop_started: bool,
    context: *mut PaContext,
    stream: *mut PaStream,
    _callback_context: Box<PulseCallbackContext>,
}

impl PulseStream {
    /// Sets up a cancellable record stream; every state wait that might block checks stop and has a
    /// deadline.
    fn open(
        api: &'static PulseApi,
        source_name: &str,
        wake: Arc<PulseWake>,
        stop: &AtomicBool,
    ) -> Result<Self, AppError> {
        let app_name = CString::new("nndesk")
            .map_err(|err| AppError::Media(format!("Invalid app name: {err}")))?;
        let stream_name = CString::new("nndesk-system-audio")
            .map_err(|err| AppError::Media(format!("Invalid stream name: {err}")))?;
        let dev_name = CString::new(source_name)
            .map_err(|err| AppError::Media(format!("Invalid audio source name: {err}")))?;
        // SAFETY: creation failure returns a null pointer; on success this struct owns it
        // exclusively and releases it in Drop.
        let mainloop = unsafe { (api.mainloop_new)() };
        if mainloop.is_null() {
            return Err(AppError::Media(
                "pa_threaded_mainloop_new failed".to_owned(),
            ));
        }
        let callback_context = Box::new(PulseCallbackContext {
            mainloop,
            signal: api.mainloop_signal,
        });
        let mut result = Self {
            api,
            wake,
            mainloop,
            mainloop_started: false,
            context: ptr::null_mut(),
            stream: ptr::null_mut(),
            _callback_context: callback_context,
        };
        // SAFETY: the mainloop is a newly created valid object, and a start failure is handled by
        // Drop through the started flag.
        if unsafe { (api.mainloop_start)(mainloop) } < 0 {
            return Err(AppError::Media(
                "pa_threaded_mainloop_start failed".to_owned(),
            ));
        }
        result.mainloop_started = true;
        // SAFETY: get_api returns a stable API pointer owned by the mainloop, and context_new is
        // called inside the lock.
        let mainloop_api = unsafe { (api.mainloop_get_api)(mainloop) };
        if mainloop_api.is_null() {
            return Err(AppError::Media(
                "pa_threaded_mainloop_get_api returned a null pointer".to_owned(),
            ));
        }
        unsafe {
            (api.mainloop_lock)(mainloop);
            result.context = (api.context_new)(mainloop_api, app_name.as_ptr());
            if !result.context.is_null() {
                (api.context_connect)(result.context, ptr::null(), 0, ptr::null());
            }
            (api.mainloop_unlock)(mainloop);
        }
        if result.context.is_null() {
            return Err(AppError::Media("pa_context_new failed".to_owned()));
        }
        result.wait_for_context(stop)?;

        let spec = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        };
        let frame_bytes = (samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        ) * std::mem::size_of::<f32>()) as u32;
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: frame_bytes,
        };
        let callback_ptr = (&*result._callback_context as *const PulseCallbackContext)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: the context is READY; the stream/callback userdata stays valid during connect and
        // later callbacks.
        unsafe {
            (api.mainloop_lock)(mainloop);
            result.stream =
                (api.stream_new)(result.context, stream_name.as_ptr(), &spec, ptr::null());
            if !result.stream.is_null() {
                (api.stream_set_read_callback)(
                    result.stream,
                    Some(pulse_read_callback),
                    callback_ptr,
                );
                (api.stream_set_state_callback)(
                    result.stream,
                    Some(pulse_state_callback),
                    callback_ptr,
                );
                (api.stream_connect_record)(result.stream, dev_name.as_ptr(), &attr, 0);
            }
            (api.mainloop_unlock)(mainloop);
        }
        if result.stream.is_null() {
            return Err(AppError::Media("pa_stream_new failed".to_owned()));
        }
        result.wait_for_stream(stop)?;
        result.wake.register(mainloop);
        Ok(result)
    }

    /// Polls the context state instead of waiting without bound, so the initialization stage can
    /// also be interrupted by stop.
    fn wait_for_context(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media(
                    "Linux audio initialization was cancelled".to_owned(),
                ));
            }
            // SAFETY: the mainloop lock protects reading the context state, and the lock is
            // released after each short critical section.
            let state = unsafe {
                (self.api.mainloop_lock)(self.mainloop);
                let state = (self.api.context_get_state)(self.context);
                (self.api.mainloop_unlock)(self.mainloop);
                state
            };
            match state {
                PA_CONTEXT_READY => return Ok(()),
                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => {
                    return Err(AppError::Media(format!(
                        "PulseAudio context connection failed (state={state})"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media(
                    "PulseAudio context connection timed out".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Polls the stream state; FAILED/TERMINATED and timeouts are all returned explicitly, never
    /// posing as silent capture.
    fn wait_for_stream(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media(
                    "Linux audio stream initialization was cancelled".to_owned(),
                ));
            }
            // SAFETY: the mainloop lock protects reading the stream state.
            let state = unsafe {
                (self.api.mainloop_lock)(self.mainloop);
                let state = (self.api.stream_get_state)(self.stream);
                (self.api.mainloop_unlock)(self.mainloop);
                state
            };
            match state {
                PA_STREAM_READY => return Ok(()),
                PA_STREAM_FAILED | PA_STREAM_TERMINATED => {
                    return Err(AppError::Media(format!(
                        "PulseAudio record stream connection failed (state={state})"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media(
                    "PulseAudio record stream connection timed out".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for and peeks a chunk of data; stop is woken by `PulseWake::signal`, and data is only
    /// copied and dropped while holding the lock.
    fn read_available(
        &self,
        pending: &mut Vec<u8>,
        frame_bytes: usize,
        stop: &AtomicBool,
        dropped_frames: &AtomicU64,
    ) -> Result<bool, AppError> {
        // SAFETY: the whole loop holds the mainloop lock; wait releases and reacquires the lock per
        // PulseAudio conventions.
        unsafe {
            (self.api.mainloop_lock)(self.mainloop);
        }
        loop {
            if stop.load(Ordering::Acquire) {
                // SAFETY: paired with the lock above; the mainloop lock is released before exiting.
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(false);
            }
            // SAFETY: the mainloop lock is currently held, and the stream is still owned
            // exclusively by this worker thread.
            let state = unsafe { (self.api.stream_get_state)(self.stream) };
            if state == PA_STREAM_FAILED || state == PA_STREAM_TERMINATED {
                // SAFETY: the mainloop lock is released before the error exit.
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!(
                    "PulseAudio record stream terminated (state={state})"
                )));
            }
            let mut data: *const c_void = ptr::null();
            let mut nbytes: usize = 0;
            // SAFETY: data/nbytes are valid out pointers, and peek does not take ownership of the
            // returned data.
            let rc = unsafe { (self.api.stream_peek)(self.stream, &mut data, &mut nbytes) };
            if rc < 0 {
                // SAFETY: the mainloop lock is released before the error exit.
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!("pa_stream_peek failed (rc={rc})")));
            }
            if nbytes > 0 {
                if !data.is_null() {
                    let overflow = pending
                        .len()
                        .saturating_add(nbytes)
                        .saturating_sub(MAX_PENDING_PULSE_BYTES);
                    if overflow > 0 && frame_bytes > 0 {
                        // Only whole frames are dropped, keeping the byte alignment of a trailing
                        // incomplete frame; the count shares its diagnostic definition with encode
                        // queue drops.
                        let complete_frames = pending.len() / frame_bytes;
                        let drop_frames = overflow.div_ceil(frame_bytes).min(complete_frames);
                        if drop_frames > 0 {
                            pending.drain(..drop_frames * frame_bytes);
                            dropped_frames.fetch_add(drop_frames as u64, Ordering::Relaxed);
                        }
                    }
                    // SAFETY: PulseAudio guarantees data/nbytes are valid from this peek until the
                    // drop.
                    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), nbytes) };
                    pending.extend_from_slice(bytes);
                }
                // SAFETY: whether or not data is a hole, the bytes of this peek must be dropped.
                unsafe { (self.api.stream_drop)(self.stream) };
                // SAFETY: the mainloop lock is released before returning.
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(true);
            }
            // SAFETY: the lock is currently held; wait atomically releases the lock and sleeps, and
            // the read/state callbacks or a Drop signal can wake it.
            unsafe { (self.api.mainloop_wait)(self.mainloop) };
        }
    }
}

impl Drop for PulseStream {
    fn drop(&mut self) {
        // First forbid new external signals, then destroy the C objects; a clear while signal holds
        // the lock waits for it to finish.
        self.wake.clear();
        // SAFETY: this struct is only dropped by the worker thread that created/consumed it; it
        // disconnects and unrefs while holding the lock, then stops without the lock as documented.
        unsafe {
            if self.mainloop_started {
                (self.api.mainloop_lock)(self.mainloop);
            }
            if !self.stream.is_null() {
                (self.api.stream_disconnect)(self.stream);
                (self.api.stream_unref)(self.stream);
                self.stream = ptr::null_mut();
            }
            if !self.context.is_null() {
                (self.api.context_disconnect)(self.context);
                (self.api.context_unref)(self.context);
                self.context = ptr::null_mut();
            }
            if self.mainloop_started {
                (self.api.mainloop_unlock)(self.mainloop);
                (self.api.mainloop_stop)(self.mainloop);
            }
            (self.api.mainloop_free)(self.mainloop);
            self.mainloop = ptr::null_mut();
        }
    }
}

/// Probes whether a usable PulseAudio / PipeWire `.monitor` system loopback audio source name
/// exists locally.
pub fn detect_linux_monitor_source() -> Option<String> {
    if load_pulse_api().is_ok() {
        let sources = list_pactl_monitor_sources();
        if !sources.is_empty() {
            if let Some(default_sink) = query_pactl_default_sink() {
                let expected = format!("{default_sink}.monitor");
                if sources.iter().any(|src| src == &expected) {
                    return Some(expected);
                }
            }
            return sources.into_iter().next();
        }
    }

    // Fallback check whether cpal directly exposes an input device with a monitor marker.
    let host = cpal::default_host();
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_owned();
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".monitor") || lower.contains("monitor of") {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Returns whether this Linux machine has real `.monitor` system audio loopback capture capability.
pub fn has_linux_monitor_audio_source() -> bool {
    detect_linux_monitor_source().is_some()
}

/// Linux system loopback audio capturer based on a PulseAudio / PipeWire `.monitor` source.
pub struct LinuxMonitorAudioCapturer {
    rx: Receiver<AudioFrame>,
    stop: Arc<AtomicBool>,
    wake: Arc<PulseWake>,
    worker: Option<JoinHandle<()>>,
    source_name: String,
    sample_rate: u32,
    channels: u8,
    dropped_frames: Arc<AtomicU64>,
}

impl LinuxMonitorAudioCapturer {
    /// Opens the probed default `.monitor` loopback source and starts the background 10ms real Opus
    /// capture thread; honestly returns an error when there is no monitor source.
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_source(None)
    }

    /// Opens the Linux loopback capturer by an optional `.monitor` source name (`None` or
    /// `"default"` auto-probes the `.monitor` source of the default output).
    pub fn new_with_source(source_selector: Option<&str>) -> Result<Self, AppError> {
        let source_name = match normalize_device_selector(source_selector) {
            Some(explicit) => explicit,
            None => detect_linux_monitor_source().ok_or_else(|| {
                AppError::Media(
                    "No usable PulseAudio/PipeWire `.monitor` system loopback audio source was detected on this Linux host; system audio capture is disabled"
                        .to_owned(),
                )
            })?,
        };
        let api = load_pulse_api()?;
        let mut encoder = OpusAudioEncoder::new_system_stereo()?;
        let (tx, rx) = bounded::<AudioFrame>(MAX_QUEUED_LINUX_AUDIO_FRAMES);
        let rx_for_drop = rx.clone();
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let dropped_clone = Arc::clone(&dropped_frames);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let wake = Arc::new(PulseWake::new(api));
        let wake_clone = Arc::clone(&wake);
        let (init_tx, init_rx) = bounded::<Result<(), AppError>>(1);
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        );
        let source_for_log = source_name.clone();
        let source_for_worker = source_name.clone();

        // The stream is created and destroyed inside the worker, avoiding sending raw C handles
        // across threads and ownership ambiguity after a construction failure.
        let worker = thread::Builder::new()
            .name("nndesk-linux-audio".to_owned())
            .spawn(move || {
                let stream = match PulseStream::open(
                    api,
                    &source_for_worker,
                    Arc::clone(&wake_clone),
                    &stop_clone,
                ) {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                if init_tx.send(Ok(())).is_err() {
                    stop_clone.store(true, Ordering::Release);
                    return;
                }

                let mut f32_buf = vec![0.0f32; frame_samples];
                let mut opus_bytes = Vec::with_capacity(256);
                let read_bytes = frame_samples * std::mem::size_of::<f32>();
                let mut pending = Vec::with_capacity(read_bytes * 4);
                let mut seq: u32 = 1;
                let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
                let stream_epoch_us = now_unix_micros();
                let mut emitted_frames: u64 = 0;

                while !stop_clone.load(Ordering::Acquire) {
                    match stream.read_available(
                        &mut pending,
                        read_bytes,
                        &stop_clone,
                        &dropped_clone,
                    ) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(err) => {
                            warn!(source = source_for_log, %err, "Linux .monitor 音频流读取失败，停止采集线程");
                            break;
                        }
                    }
                    while pending.len() >= read_bytes && !stop_clone.load(Ordering::Acquire) {
                        // Converts on little-endian f32 frame boundaries, and pending is always
                        // consumed only in whole read_bytes.
                        for (dst, src) in f32_buf
                            .iter_mut()
                            .zip(pending[..read_bytes].as_chunks::<4>().0)
                        {
                            *dst = f32::from_le_bytes(*src);
                        }
                        pending.drain(..read_bytes);
                        if encoder
                            .encode_10ms_frame(&f32_buf, &mut opus_bytes)
                            .is_err()
                        {
                            continue;
                        }
                        let delta_us = emitted_frames.saturating_mul(1_000_000)
                            / u64::from(STREAM_AUDIO_SAMPLE_RATE);
                        let timestamp_us = stream_epoch_us.saturating_add(delta_us);
                        emitted_frames = emitted_frames.saturating_add(frames_per_chunk as u64);
                        let frame = AudioFrame {
                            seq,
                            timestamp_us,
                            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                            channels: STREAM_AUDIO_CHANNELS,
                            frame_ms: OPUS_AUDIO_FRAME_MS,
                            payload: opus_bytes.clone(),
                        };
                        seq = seq.wrapping_add(1);
                        if !push_frame_drop_oldest(&tx, &rx_for_drop, frame, &dropped_clone) {
                            stop_clone.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                // PulseStream::Drop first clears the wake, then disconnects the stream and
                // stops/frees the mainloop.
                drop(stream);
                debug!(source = source_for_log, "Linux .monitor 音频采集线程已退出");
            })
            .map_err(|err| AppError::Media(format!("Failed to create the Linux audio capture thread: {err}")))?;

        // An initialization failure/timeout must wake and join, never leaving a still-connecting
        // worker in the background.
        let init_result = init_rx.recv_timeout(PULSE_INIT_WAIT_TIMEOUT);
        if !matches!(&init_result, Ok(Ok(()))) {
            stop.store(true, Ordering::Release);
            wake.signal();
            let _ = worker.join();
            return Err(match init_result {
                Ok(Err(err)) => err,
                Ok(Ok(())) => unreachable!(),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    AppError::Media("Linux PulseAudio audio initialization timed out".to_owned())
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => AppError::Media(
                    "The Linux PulseAudio audio initialization thread exited unexpectedly"
                        .to_owned(),
                ),
            });
        }

        info!(
            source = source_name,
            sample_rate = STREAM_AUDIO_SAMPLE_RATE,
            channels = STREAM_AUDIO_CHANNELS,
            "Linux PulseAudio/PipeWire .monitor 系统音频环回采集器已启动"
        );

        Ok(Self {
            rx,
            stop,
            wake,
            worker: Some(worker),
            source_name,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
            dropped_frames,
        })
    }

    /// Returns the name of the currently bound `.monitor` loopback audio source.
    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    /// Returns the cumulative count of old frames dropped to keep the newest audio when the capture
    /// queue or raw staging was full.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

impl AudioCapturer for LinuxMonitorAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        match self
            .rx
            .recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
        {
            Ok(frame) => Ok(Some(frame)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err(AppError::Media(format!(
                    "Linux .monitor audio source {} disconnected",
                    self.source_name
                )))
            }
        }
    }
}

impl Drop for LinuxMonitorAudioCapturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // The mainloop wait releases the lock, so signal can wake a worker that is
        // SUSPENDED/without data; then join reclaims the thread.
        self.wake.signal();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Enumerates every PulseAudio / PipeWire `.monitor` audio source through
/// `pactl list short sources`.
fn list_pactl_monitor_sources() -> Vec<String> {
    let Ok(output) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let _index = cols.next()?;
            let name = cols.next()?.trim();
            if name.ends_with(".monitor") {
                Some(name.to_owned())
            } else {
                None
            }
        })
        .collect()
}

/// Queries the current default output device name through `pactl get-default-sink`, used to lock
/// onto the corresponding `.monitor` source first.
fn query_pactl_default_sink() -> Option<String> {
    let output = Command::new("pactl")
        .arg("get-default-sink")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sink.is_empty() { None } else { Some(sink) }
}

/// Returns the current UNIX timestamp in microseconds.
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
