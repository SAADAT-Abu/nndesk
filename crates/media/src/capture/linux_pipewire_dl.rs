//! Linux PipeWire 0.3 runtime dynamically loaded capture module (zero GStreamer, zero build-time
//! `libpipewire-0.3-dev`/`libclang` dependency).
//!
//! Loads `libpipewire-0.3.so.0` on demand at runtime through `libloading` with `dlopen`, connects
//! directly to the `OwnedFd` returned by XDG Desktop Portal
//! `OpenPipeWireRemote`, and with a built-in pure Rust SPA POD builder and parser delivers compact
//! `BGRA8` frames
//! to `AtomicLatestFrameSlot<CapturedFrame>` with the Latest-Frame-Wins policy.
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    os::fd::{IntoRawFd, OwnedFd},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use libloading::Library;
use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, CapturedFrame, PixelFormat},
};
use tracing::{debug, info, warn};

use crate::frame_pool::{AtomicLatestFrameSlot, FrameBufferPool};

// === PipeWire / SPA stable ABI constants ===

const PW_ID_ANY: u32 = u32::MAX;
const PW_DIRECTION_INPUT: u32 = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_VERSION_STREAM_EVENTS: u32 = 0;

const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
const PW_STREAM_STATE_PAUSED: c_int = 2;
const PW_STREAM_STATE_STREAMING: c_int = 3;

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;

const SPA_CHOICE_RANGE: u32 = 2;
const SPA_CHOICE_ENUM: u32 = 3;

const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
const SPA_FORMAT_VIDEO_MAX_FRAMERATE: u32 = 0x20005;

const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 5;
const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1;

// === Opaque C handles and stable ABI structs ===

#[repr(C)]
struct PwThreadLoop {
    _private: [u8; 0],
}

#[repr(C)]
struct PwLoop {
    _private: [u8; 0],
}

#[repr(C)]
struct PwContext {
    _private: [u8; 0],
}

#[repr(C)]
struct PwCore {
    _private: [u8; 0],
}

#[repr(C)]
struct PwStream {
    _private: [u8; 0],
}

#[repr(C)]
struct PwProperties {
    _private: [u8; 0],
}

#[repr(C)]
struct SpaPod {
    size: u32,
    pod_type: u32,
}

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    priv_data: *mut c_void,
}

impl SpaHook {
    /// Builds a zero-initialized SPA callback hook struct.
    const fn zeroed() -> Self {
        Self {
            link: SpaList {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            },
            cb: SpaCallbacks {
                funcs: ptr::null(),
                data: ptr::null_mut(),
            },
            removed: None,
            priv_data: ptr::null_mut(),
        }
    }
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPod)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaMeta {
    meta_type: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

/// Dynamically resolved function table of `libpipewire-0.3.so.0`, cached process-wide to avoid
/// repeated `dlopen` and `pw_init`.
struct PipeWireApi {
    _lib: Library,
    pw_thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoop,
    pw_thread_loop_start: unsafe extern "C" fn(*mut PwThreadLoop) -> c_int,
    pw_thread_loop_stop: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_destroy: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_lock: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_unlock: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_get_loop: unsafe extern "C" fn(*mut PwThreadLoop) -> *mut PwLoop,
    pw_context_new: unsafe extern "C" fn(*mut PwLoop, *mut PwProperties, usize) -> *mut PwContext,
    pw_context_connect_fd:
        unsafe extern "C" fn(*mut PwContext, c_int, *mut PwProperties, usize) -> *mut PwCore,
    pw_context_destroy: unsafe extern "C" fn(*mut PwContext),
    pw_core_disconnect: unsafe extern "C" fn(*mut PwCore) -> c_int,
    pw_properties_new_string: unsafe extern "C" fn(*const c_char) -> *mut PwProperties,
    pw_stream_new:
        unsafe extern "C" fn(*mut PwCore, *const c_char, *mut PwProperties) -> *mut PwStream,
    pw_stream_add_listener:
        unsafe extern "C" fn(*mut PwStream, *mut SpaHook, *const PwStreamEvents, *mut c_void),
    pw_stream_connect:
        unsafe extern "C" fn(*mut PwStream, u32, u32, u32, *const *const SpaPod, u32) -> c_int,
    pw_stream_disconnect: unsafe extern "C" fn(*mut PwStream) -> c_int,
    pw_stream_destroy: unsafe extern "C" fn(*mut PwStream),
    pw_stream_update_params:
        unsafe extern "C" fn(*mut PwStream, *const *const SpaPod, u32) -> c_int,
    pw_stream_dequeue_buffer: unsafe extern "C" fn(*mut PwStream) -> *mut PwBuffer,
    pw_stream_queue_buffer: unsafe extern "C" fn(*mut PwStream, *mut PwBuffer) -> c_int,
}

// SAFETY: `PipeWireApi` only stores a read-only dynamic library handle and function pointers,
// shared read-only across threads process-wide.
unsafe impl Send for PipeWireApi {}
// SAFETY: as above; the PipeWire C API itself relies on callers holding `pw_thread_loop_lock` for
// synchronization, and the function table has no mutable state.
unsafe impl Sync for PipeWireApi {}

static PIPEWIRE_API: OnceLock<Result<PipeWireApi, String>> = OnceLock::new();

/// Loads `libpipewire-0.3.so.0` dynamically at runtime and runs a single process-wide `pw_init`.
fn load_pipewire_api() -> Result<&'static PipeWireApi, AppError> {
    let result = PIPEWIRE_API.get_or_init(|| {
        // SAFETY: only loads the system PipeWire runtime library by its standard SONAME and
        // resolves public C ABI symbols.
        unsafe {
            let lib = Library::new("libpipewire-0.3.so.0")
                .or_else(|_| Library::new("libpipewire-0.3.so"))
                .map_err(|err| {
                    format!(
                        "Cannot dynamically load libpipewire-0.3.so.0 (make sure the PipeWire runtime is installed): {err}"
                    )
                })?;

            macro_rules! load_sym {
                ($name:literal, $ty:ty) => {{
                    let sym: libloading::Symbol<'_, $ty> = lib
                        .get($name)
                        .map_err(|err| format!("PipeWire is missing symbol {:?}: {err}", $name))?;
                    *sym
                }};
            }

            let pw_init = load_sym!(
                b"pw_init\0",
                unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char)
            );
            let pw_thread_loop_new = load_sym!(
                b"pw_thread_loop_new\0",
                unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoop
            );
            let pw_thread_loop_start = load_sym!(
                b"pw_thread_loop_start\0",
                unsafe extern "C" fn(*mut PwThreadLoop) -> c_int
            );
            let pw_thread_loop_stop = load_sym!(
                b"pw_thread_loop_stop\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_destroy = load_sym!(
                b"pw_thread_loop_destroy\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_lock = load_sym!(
                b"pw_thread_loop_lock\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_unlock = load_sym!(
                b"pw_thread_loop_unlock\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_get_loop = load_sym!(
                b"pw_thread_loop_get_loop\0",
                unsafe extern "C" fn(*mut PwThreadLoop) -> *mut PwLoop
            );
            let pw_context_new = load_sym!(
                b"pw_context_new\0",
                unsafe extern "C" fn(*mut PwLoop, *mut PwProperties, usize) -> *mut PwContext
            );
            let pw_context_connect_fd = load_sym!(
                b"pw_context_connect_fd\0",
                unsafe extern "C" fn(*mut PwContext, c_int, *mut PwProperties, usize) -> *mut PwCore
            );
            let pw_context_destroy = load_sym!(
                b"pw_context_destroy\0",
                unsafe extern "C" fn(*mut PwContext)
            );
            let pw_core_disconnect = load_sym!(
                b"pw_core_disconnect\0",
                unsafe extern "C" fn(*mut PwCore) -> c_int
            );
            let pw_properties_new_string = load_sym!(
                b"pw_properties_new_string\0",
                unsafe extern "C" fn(*const c_char) -> *mut PwProperties
            );
            let pw_stream_new = load_sym!(
                b"pw_stream_new\0",
                unsafe extern "C" fn(*mut PwCore, *const c_char, *mut PwProperties) -> *mut PwStream
            );
            let pw_stream_add_listener = load_sym!(
                b"pw_stream_add_listener\0",
                unsafe extern "C" fn(*mut PwStream, *mut SpaHook, *const PwStreamEvents, *mut c_void)
            );
            let pw_stream_connect = load_sym!(
                b"pw_stream_connect\0",
                unsafe extern "C" fn(
                    *mut PwStream,
                    u32,
                    u32,
                    u32,
                    *const *const SpaPod,
                    u32,
                ) -> c_int
            );
            let pw_stream_disconnect = load_sym!(
                b"pw_stream_disconnect\0",
                unsafe extern "C" fn(*mut PwStream) -> c_int
            );
            let pw_stream_destroy = load_sym!(
                b"pw_stream_destroy\0",
                unsafe extern "C" fn(*mut PwStream)
            );
            let pw_stream_update_params = load_sym!(
                b"pw_stream_update_params\0",
                unsafe extern "C" fn(*mut PwStream, *const *const SpaPod, u32) -> c_int
            );
            let pw_stream_dequeue_buffer = load_sym!(
                b"pw_stream_dequeue_buffer\0",
                unsafe extern "C" fn(*mut PwStream) -> *mut PwBuffer
            );
            let pw_stream_queue_buffer = load_sym!(
                b"pw_stream_queue_buffer\0",
                unsafe extern "C" fn(*mut PwStream, *mut PwBuffer) -> c_int
            );

            pw_init(ptr::null_mut(), ptr::null_mut());

            Ok(PipeWireApi {
                _lib: lib,
                pw_thread_loop_new,
                pw_thread_loop_start,
                pw_thread_loop_stop,
                pw_thread_loop_destroy,
                pw_thread_loop_lock,
                pw_thread_loop_unlock,
                pw_thread_loop_get_loop,
                pw_context_new,
                pw_context_connect_fd,
                pw_context_destroy,
                pw_core_disconnect,
                pw_properties_new_string,
                pw_stream_new,
                pw_stream_add_listener,
                pw_stream_connect,
                pw_stream_disconnect,
                pw_stream_destroy,
                pw_stream_update_params,
                pw_stream_dequeue_buffer,
                pw_stream_queue_buffer,
            })
        }
    });

    result.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// Probes whether this machine can load `libpipewire-0.3.so.0` dynamically.
pub fn is_pipewire_runtime_available() -> bool {
    load_pipewire_api().is_ok()
}

/// State shared between the PipeWire callback thread and the capture consumer.
struct PipeWireStreamCallbackState {
    api: &'static PipeWireApi,
    stream: *mut PwStream,
    display_id: u16,
    pool: FrameBufferPool,
    latest_slot: Arc<AtomicLatestFrameSlot<CapturedFrame>>,
    negotiated_width: AtomicU32,
    negotiated_height: AtomicU32,
    negotiated_format: AtomicU32,
    has_streamed: AtomicBool,
    stream_dead: AtomicBool,
}

/// PipeWire video capture session loaded dynamically at runtime: delivers `BGRA8` frames
/// Latest-Frame-Wins.
pub struct PipeWireDlStream {
    api: &'static PipeWireApi,
    thread_loop: *mut PwThreadLoop,
    context: *mut PwContext,
    core: *mut PwCore,
    stream: *mut PwStream,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    callback_state: *mut PipeWireStreamCallbackState,
    latest_slot: Arc<AtomicLatestFrameSlot<CapturedFrame>>,
}

// SAFETY: `PipeWireDlStream` exclusively owns the underlying PipeWire C handles and releases them
// in strict order under the lock on `Drop`,
// with all frame delivery going through the thread-safe `AtomicLatestFrameSlot`.
unsafe impl Send for PipeWireDlStream {}

impl PipeWireDlStream {
    /// Sets up the PipeWire capture stream from the `OwnedFd` returned by Portal
    /// `OpenPipeWireRemote` and the target `node_id`.
    pub fn connect(
        pipewire_fd: OwnedFd,
        node_id: u32,
        display_id: u16,
        preferred_width: u32,
        preferred_height: u32,
        pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        let api = load_pipewire_api()?;
        let loop_name = CString::new("nndesk-pipewire").map_err(|err| {
            AppError::Media(format!("Failed to build the PipeWire thread name: {err}"))
        })?;
        let stream_name = CString::new("NNDesk Screen Capture").map_err(|err| {
            AppError::Media(format!("Failed to build the PipeWire stream name: {err}"))
        })?;
        let props_str = CString::new("media.type=Video media.category=Capture media.role=Screen")
            .map_err(|err| {
            AppError::Media(format!("Failed to build the PipeWire properties: {err}"))
        })?;

        let raw_fd = pipewire_fd.into_raw_fd();

        // SAFETY: follows the PipeWire thread loop lifecycle rules, reclaiming handles and the fd
        // level by level on error paths.
        unsafe {
            let thread_loop = (api.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null());
            if thread_loop.is_null() {
                libc::close(raw_fd);
                return Err(AppError::Media(
                    "pw_thread_loop_new returned a null pointer".to_owned(),
                ));
            }
            if (api.pw_thread_loop_start)(thread_loop) < 0 {
                (api.pw_thread_loop_destroy)(thread_loop);
                libc::close(raw_fd);
                return Err(AppError::Media(
                    "pw_thread_loop_start failed to start".to_owned(),
                ));
            }

            (api.pw_thread_loop_lock)(thread_loop);
            let pw_loop = (api.pw_thread_loop_get_loop)(thread_loop);
            let context = (api.pw_context_new)(pw_loop, ptr::null_mut(), 0);
            if context.is_null() {
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                libc::close(raw_fd);
                return Err(AppError::Media(
                    "pw_context_new returned a null pointer".to_owned(),
                ));
            }

            let core = (api.pw_context_connect_fd)(context, raw_fd, ptr::null_mut(), 0);
            if core.is_null() {
                // The PipeWire docs state that connect_fd does not take over the fd on failure, so
                // the caller must close it to avoid a leak.
                libc::close(raw_fd);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(AppError::Media(
                    "pw_context_connect_fd failed to connect to the Portal PipeWire socket"
                        .to_owned(),
                ));
            }

            let props = (api.pw_properties_new_string)(props_str.as_ptr());
            let stream = (api.pw_stream_new)(core, stream_name.as_ptr(), props);
            if stream.is_null() {
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(AppError::Media(
                    "pw_stream_new failed to create the capture stream".to_owned(),
                ));
            }

            let latest_slot = Arc::new(AtomicLatestFrameSlot::new());
            let callback_state = Box::into_raw(Box::new(PipeWireStreamCallbackState {
                api,
                stream,
                display_id,
                pool,
                latest_slot: Arc::clone(&latest_slot),
                negotiated_width: AtomicU32::new(preferred_width),
                negotiated_height: AtomicU32::new(preferred_height),
                negotiated_format: AtomicU32::new(SPA_VIDEO_FORMAT_BGRA),
                has_streamed: AtomicBool::new(false),
                stream_dead: AtomicBool::new(false),
            }));

            let mut hook = Box::new(SpaHook::zeroed());
            let events = Box::new(PwStreamEvents {
                version: PW_VERSION_STREAM_EVENTS,
                destroy: None,
                state_changed: Some(on_stream_state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(on_stream_param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(on_stream_process),
                drained: None,
            });

            (api.pw_stream_add_listener)(
                stream,
                hook.as_mut(),
                events.as_ref(),
                callback_state.cast::<c_void>(),
            );

            let format_pod =
                build_enum_video_format_pod(preferred_width.max(1), preferred_height.max(1), 60);
            let params_ptrs = [format_pod.as_ptr().cast::<SpaPod>()];
            let target_node = if node_id == 0 { PW_ID_ANY } else { node_id };
            let flags = PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS;
            let ret = (api.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                target_node,
                flags,
                params_ptrs.as_ptr(),
                params_ptrs.len() as u32,
            );
            (api.pw_thread_loop_unlock)(thread_loop);

            if ret < 0 {
                (api.pw_thread_loop_lock)(thread_loop);
                (api.pw_stream_disconnect)(stream);
                (api.pw_stream_destroy)(stream);
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                drop(Box::from_raw(callback_state));
                return Err(AppError::Media(format!(
                    "pw_stream_connect(node={node_id}) failed, error code: {ret}"
                )));
            }

            info!(
                node_id,
                display_id, preferred_width, preferred_height, "PipeWire 动态加载采集流已启动"
            );

            Ok(Self {
                api,
                thread_loop,
                context,
                core,
                stream,
                _hook: hook,
                _events: events,
                callback_state,
                latest_slot,
            })
        }
    }

    /// Waits for and returns the latest frame; returns `AccessLost` if the stream disconnected, and
    /// `Unchanged` if no new picture arrives before the timeout.
    pub fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        // SAFETY: `callback_state` stays valid for the lifetime of `Self` and only the atomic flag
        // is read.
        let dead = unsafe { (*self.callback_state).stream_dead.load(Ordering::Acquire) };
        if dead {
            return Ok(CaptureOutcome::AccessLost);
        }
        let wait = Duration::from_millis(u64::from(timeout_ms));
        match self.latest_slot.wait_latest(wait) {
            Some(frame) => Ok(CaptureOutcome::Frame(frame)),
            None => {
                let dead_after =
                    unsafe { (*self.callback_state).stream_dead.load(Ordering::Acquire) };
                if dead_after {
                    Ok(CaptureOutcome::AccessLost)
                } else {
                    Ok(CaptureOutcome::Unchanged)
                }
            }
        }
    }

    /// Returns the currently negotiated video width and height `(width, height)`.
    pub fn negotiated_size(&self) -> (u32, u32) {
        // SAFETY: `callback_state` is valid for the lifetime of `Self`.
        unsafe {
            let state = &*self.callback_state;
            (
                state.negotiated_width.load(Ordering::Acquire),
                state.negotiated_height.load(Ordering::Acquire),
            )
        }
    }
}

impl Drop for PipeWireDlStream {
    fn drop(&mut self) {
        self.latest_slot.close();
        // SAFETY: destroys stream/core/context under the lock in PipeWire's official reverse order,
        // releasing callback_state only after stopping the thread.
        unsafe {
            (self.api.pw_thread_loop_lock)(self.thread_loop);
            if !self.stream.is_null() {
                let _ = (self.api.pw_stream_disconnect)(self.stream);
                (self.api.pw_stream_destroy)(self.stream);
                self.stream = ptr::null_mut();
            }
            if !self.core.is_null() {
                let _ = (self.api.pw_core_disconnect)(self.core);
                self.core = ptr::null_mut();
            }
            if !self.context.is_null() {
                (self.api.pw_context_destroy)(self.context);
                self.context = ptr::null_mut();
            }
            (self.api.pw_thread_loop_unlock)(self.thread_loop);
            (self.api.pw_thread_loop_stop)(self.thread_loop);
            (self.api.pw_thread_loop_destroy)(self.thread_loop);
            self.thread_loop = ptr::null_mut();

            if !self.callback_state.is_null() {
                drop(Box::from_raw(self.callback_state));
                self.callback_state = ptr::null_mut();
            }
        }
    }
}

// === PipeWire C callbacks ===

/// PipeWire stream state change callback: sets `stream_dead` on entering an
/// error/disconnected/stopped stream state, waking the consumer to rebuild.
unsafe extern "C" fn on_stream_state_changed(
    user_data: *mut c_void,
    old: c_int,
    state: c_int,
    error: *const c_char,
) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` is bound by `PipeWireDlStream::connect` and stays valid until the thread
    // stops.
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let err_text = if error.is_null() {
        ""
    } else {
        // SAFETY: PipeWire guarantees a non-null error message is a NUL-terminated C string.
        unsafe { CStr::from_ptr(error) }.to_str().unwrap_or("")
    };
    debug!(old, state, err_text, "PipeWire 流状态变化");

    match state {
        PW_STREAM_STATE_STREAMING => {
            st.has_streamed.store(true, Ordering::Release);
        }
        PW_STREAM_STATE_PAUSED if old == PW_STREAM_STATE_STREAMING => {
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        PW_STREAM_STATE_ERROR | PW_STREAM_STATE_UNCONNECTED => {
            if !err_text.is_empty() {
                warn!("PipeWire 采集流异常退出：{err_text}");
            }
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        _ => {}
    }
}

/// PipeWire format parameter negotiation callback: parses the negotiated pixel format and
/// dimensions, and confirms the `MemPtr | MemFd` buffer types.
unsafe extern "C" fn on_stream_param_changed(
    user_data: *mut c_void,
    id: u32,
    param: *const SpaPod,
) {
    if user_data.is_null() || id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `user_data` points to valid callback state, and `param` is a valid SPA POD inside the
    // PipeWire thread loop.
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let Some(parsed) = (unsafe { parse_video_format_pod(param) }) else {
        return;
    };

    st.negotiated_width.store(parsed.width, Ordering::Release);
    st.negotiated_height.store(parsed.height, Ordering::Release);
    st.negotiated_format.store(parsed.format, Ordering::Release);
    debug!(
        width = parsed.width,
        height = parsed.height,
        spa_format = parsed.format,
        "PipeWire 视频格式协商完成"
    );

    let buffer_pod = build_param_buffers_pod((1 << SPA_DATA_MEM_PTR) | (1 << SPA_DATA_MEM_FD));
    let params = [buffer_pod.as_ptr().cast::<SpaPod>()];
    // SAFETY: updates this stream's buffer parameters inside the PipeWire callback thread.
    let _ = unsafe { (st.api.pw_stream_update_params)(st.stream, params.as_ptr(), 1) };
}

/// PipeWire frame arrival callback: drains the queue keeping only the latest frame
/// (Latest-Frame-Wins), converting/copying it to `BGRA8` and posting it to the slot.
unsafe extern "C" fn on_stream_process(user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` stays valid until the stream is destroyed and the thread stops.
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };

    // 1. Drain the queue, keeping only the latest frame, and return expired buffers immediately so
    //    the PipeWire buffer pool is not exhausted.
    let mut latest_buf: *mut PwBuffer = ptr::null_mut();
    loop {
        // SAFETY: dequeue/queue are called inside the PipeWire process callback.
        let next = unsafe { (st.api.pw_stream_dequeue_buffer)(st.stream) };
        if next.is_null() {
            break;
        }
        if !latest_buf.is_null() {
            unsafe {
                let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
            }
        }
        latest_buf = next;
    }

    if latest_buf.is_null() {
        return;
    }

    // 2. Extract the pixel data from the latest buffer and return the buffer to PipeWire.
    let frame_opt = unsafe { extract_bgra_frame_from_pw_buffer(st, latest_buf) };
    // SAFETY: the buffer is returned immediately after the copy completes.
    unsafe {
        let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
    }

    if let Some(frame) = frame_opt
        && let Some(evicted) = st.latest_slot.push(frame)
    {
        st.pool.recycle(evicted.data);
    }
}

/// Safely copies the memory frame in a `PwBuffer` into a compact `BGRA8` `CapturedFrame`
/// (compatible with `BGRA`/`BGRx`/`RGBA`/`RGBx`).
unsafe fn extract_bgra_frame_from_pw_buffer(
    st: &PipeWireStreamCallbackState,
    pw_buf: *mut PwBuffer,
) -> Option<CapturedFrame> {
    // SAFETY: the caller guarantees `pw_buf` is non-null and valid until queue_buffer.
    let spa_buf = unsafe { (*pw_buf).buffer };
    if spa_buf.is_null() {
        return None;
    }
    let n_datas = unsafe { (*spa_buf).n_datas };
    let datas = unsafe { (*spa_buf).datas };
    if n_datas == 0 || datas.is_null() {
        return None;
    }
    let d0 = unsafe { &*datas };
    if d0.chunk.is_null() || d0.data.is_null() {
        return None;
    }
    let chunk = unsafe { &*d0.chunk };
    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0 || chunk.size == 0 {
        return None;
    }

    let width = st.negotiated_width.load(Ordering::Acquire);
    let height = st.negotiated_height.load(Ordering::Acquire);
    let format = st.negotiated_format.load(Ordering::Acquire);
    if width == 0 || height == 0 {
        return None;
    }

    let dst_stride = width.checked_mul(4)?;
    let src_stride = if chunk.stride > 0 {
        chunk.stride as usize
    } else {
        dst_stride as usize
    };
    let offset = chunk.offset as usize;
    let total_avail = (d0.maxsize as usize).min(offset.saturating_add(chunk.size as usize));
    let needed_end = offset.checked_add(src_stride.checked_mul(height as usize)?)?;
    if total_avail < needed_end || src_stride < dst_stride as usize {
        return None;
    }

    // SAFETY: `offset + src_stride * height <= d0.maxsize` has been checked.
    let src_slice = unsafe {
        std::slice::from_raw_parts(d0.data.cast::<u8>().add(offset), needed_end - offset)
    };

    let total_bytes = (dst_stride as usize).checked_mul(height as usize)?;
    let mut pooled = st.pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();
    let row_bytes = dst_stride as usize;

    for row in 0..height as usize {
        let src_row = &src_slice[row * src_stride..row * src_stride + row_bytes];
        let dst_row = &mut dst[row * row_bytes..(row + 1) * row_bytes];
        match format {
            SPA_VIDEO_FORMAT_BGRA => {
                dst_row.copy_from_slice(src_row);
            }
            SPA_VIDEO_FORMAT_BGRX => {
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_RGBX => {
                let opaque = format == SPA_VIDEO_FORMAT_RGBX;
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = if opaque { 0xFF } else { s[3] };
                }
            }
            _ => {
                dst_row.copy_from_slice(src_row);
            }
        }
    }

    Some(CapturedFrame {
        display_id: st.display_id,
        width,
        height,
        stride: dst_stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    })
}

// === Pure Rust SPA POD building and parsing (no libclang / spa C header dependency) ===

/// Summary of a parsed SPA Raw Video format.
struct ParsedSpaVideoFormat {
    format: u32,
    width: u32,
    height: u32,
}

/// 8-byte aligned SPA POD binary writer.
struct SpaPodBuilder {
    buf: Vec<u8>,
}

impl SpaPodBuilder {
    /// Creates an SPA POD writer with preallocated capacity.
    fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Writes a `u32` (host endianness, consistent with the PipeWire local IPC ABI).
    fn push_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// Writes an `i32`.
    fn push_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// Pads with zeros to an 8-byte boundary (mandatory in the SPA POD protocol).
    fn pad8(&mut self) {
        while !self.buf.len().is_multiple_of(8) {
            self.buf.push(0);
        }
    }

    /// Opens an SPA Object frame and returns the header offset for `end_object` to backfill the
    /// size.
    fn begin_object(&mut self, object_type: u32, object_id: u32) -> usize {
        let pos = self.buf.len();
        self.push_u32(0); // size placeholder
        self.push_u32(SPA_TYPE_OBJECT);
        self.push_u32(object_type);
        self.push_u32(object_id);
        pos
    }

    /// Backfills the SPA Object payload byte count and applies 8-byte alignment.
    fn end_object(&mut self, start_pos: usize) {
        let body_size = (self.buf.len() - start_pos - 8) as u32;
        self.buf[start_pos..start_pos + 4].copy_from_slice(&body_size.to_ne_bytes());
        self.pad8();
    }

    /// Appends a single `Id` property.
    fn add_prop_id(&mut self, key: u32, id: u32) {
        self.push_u32(key);
        self.push_u32(0); // flags
        self.push_u32(4); // pod.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(id);
        self.pad8();
    }

    /// Appends a single `Int` property.
    fn add_prop_int(&mut self, key: u32, value: i32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_INT);
        self.push_i32(value);
        self.pad8();
    }

    /// Appends an `Id` enum choice property (the first element is the preferred default).
    fn add_prop_choice_enum_ids(&mut self, key: u32, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        self.push_u32(key);
        self.push_u32(0);
        // Choice body = type(4) + flags(4) + child_pod(8) + (1 default + ids.len()) * 4
        let count = 1 + ids.len();
        let choice_body_size = 16 + (count * 4) as u32;
        self.push_u32(choice_body_size);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(4); // child.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(ids[0]); // default
        for &id in ids {
            self.push_u32(id);
        }
        self.pad8();
    }

    /// Appends a `Rectangle` range choice property `[default, min, max]`.
    fn add_prop_choice_range_rect(
        &mut self,
        key: u32,
        default_size: (u32, u32),
        min_size: (u32, u32),
        max_size: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        // 16 + 3 * 8 = 40
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8); // child.size
        self.push_u32(SPA_TYPE_RECTANGLE);
        for (w, h) in [default_size, min_size, max_size] {
            self.push_u32(w);
            self.push_u32(h);
        }
        self.pad8();
    }

    /// Appends a single `Fraction` property.
    fn add_prop_fraction(&mut self, key: u32, num: u32, denom: u32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        self.push_u32(num);
        self.push_u32(denom);
        self.pad8();
    }

    /// Appends a `Fraction` range choice property `[default, min, max]`.
    fn add_prop_choice_range_fraction(
        &mut self,
        key: u32,
        default_fps: (u32, u32),
        min_fps: (u32, u32),
        max_fps: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        for (n, d) in [default_fps, min_fps, max_fps] {
            self.push_u32(n);
            self.push_u32(d);
        }
        self.pad8();
    }

    /// Returns a strictly 8-byte aligned POD word array, avoiding `*const u8 -> *const SpaPod`
    /// alignment warnings.
    fn finish(mut self) -> Vec<u64> {
        self.pad8();
        let mut words = Vec::with_capacity(self.buf.len() / 8);
        for chunk in self.buf.as_chunks::<8>().0 {
            words.push(u64::from_ne_bytes(*chunk));
        }
        words
    }
}

/// Builds the `SPA_PARAM_EnumFormat` video negotiation POD, preferring `BGRA`/`BGRx` while
/// accepting `RGBA`/`RGBx`.
fn build_enum_video_format_pod(preferred_w: u32, preferred_h: u32, target_fps: u32) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(512);
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.add_prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.add_prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.add_prop_choice_enum_ids(
        SPA_FORMAT_VIDEO_FORMAT,
        &[
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_RGBA,
            SPA_VIDEO_FORMAT_RGBX,
        ],
    );
    b.add_prop_choice_range_rect(
        SPA_FORMAT_VIDEO_SIZE,
        (preferred_w, preferred_h),
        (1, 1),
        (8192, 4320),
    );
    b.add_prop_fraction(SPA_FORMAT_VIDEO_FRAMERATE, 0, 1);
    b.add_prop_choice_range_fraction(
        SPA_FORMAT_VIDEO_MAX_FRAMERATE,
        (target_fps.max(1), 1),
        (0, 1),
        (240, 1),
    );
    b.end_object(obj);
    b.finish()
}

/// Builds the `SPA_PARAM_Buffers` confirmation POD, declaring to PipeWire that `MemPtr | MemFd`
/// shared memory frames are accepted.
fn build_param_buffers_pod(data_type_mask: u32) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(128);
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
    b.add_prop_int(SPA_PARAM_BUFFERS_DATA_TYPE, data_type_mask as i32);
    b.end_object(obj);
    b.finish()
}

/// Parses the `SPA_PARAM_Format` POD PipeWire sends, extracting the Raw Video pixel format and
/// resolution.
unsafe fn parse_video_format_pod(pod: *const SpaPod) -> Option<ParsedSpaVideoFormat> {
    // SAFETY: the caller guarantees `pod` is a valid SPA POD pointer passed in by PipeWire.
    let header = unsafe { &*pod };
    if header.pod_type != SPA_TYPE_OBJECT || header.size < 8 {
        return None;
    }
    let total_bytes = 8usize.checked_add(header.size as usize)?;
    let bytes = unsafe { std::slice::from_raw_parts(pod.cast::<u8>(), total_bytes) };

    let mut media_type = 0u32;
    let mut media_subtype = 0u32;
    let mut video_format = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;

    // Object body starts at offset 8: object_type(4) + object_id(4), props start at 16.
    let mut offset = 16usize;
    while offset + 16 <= bytes.len() {
        let key = read_ne_u32(bytes, offset)?;
        let val_size = read_ne_u32(bytes, offset + 8)? as usize;
        let val_type = read_ne_u32(bytes, offset + 12)?;
        let val_start = offset + 16;
        let val_end = val_start.checked_add(val_size)?;
        if val_end > bytes.len() {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_MEDIA_TYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_type = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_MEDIA_SUBTYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_subtype = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_size >= 4 => {
                video_format = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_size >= 8 => {
                width = read_ne_u32(bytes, val_start)?;
                height = read_ne_u32(bytes, val_start + 4)?;
            }
            _ => {}
        }
        // The total property length is 16 + val_size, rounded up to an 8-byte boundary per SPA POD
        // rules.
        let step = (16 + val_size + 7) & !7;
        offset = offset.checked_add(step)?;
    }

    if media_type != SPA_MEDIA_TYPE_VIDEO
        || media_subtype != SPA_MEDIA_SUBTYPE_RAW
        || width == 0
        || height == 0
    {
        return None;
    }

    Some(ParsedSpaVideoFormat {
        format: video_format,
        width,
        height,
    })
}

/// Safely reads a host-endian `u32` from a byte slice.
fn read_ne_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Returns the current UNIX timestamp in microseconds.
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
