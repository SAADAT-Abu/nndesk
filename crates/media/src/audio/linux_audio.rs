//! Linux PulseAudio / PipeWire `.monitor` 系统环回音频探测与低延迟采集器。
//!
//! 通过运行时 `dlopen("libpulse.so.0")` 使用可信号唤醒的 threaded mainloop 采集
//! 48kHz 双声道 10ms 帧，避免 `pa_simple_read` 在源 SUSPENDED 时无法取消、
//! 进而导致停机 detach 泄漏线程；同时保留零构建期 `libpulse-dev` 依赖。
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

/// 有界音频帧队列上限（6 帧 × 10ms = 60ms），消费者滞后时丢弃旧帧防止音频延迟累积。
const MAX_QUEUED_LINUX_AUDIO_FRAMES: usize = 6;
/// PulseAudio 原始字节暂存上限；超过时按完整 10ms 帧丢弃最旧数据，避免慢编码器无限堆积。
const MAX_PENDING_PULSE_BYTES: usize = 256 * 1024;
/// 异步 context/stream 建立的单项超时；取消标志会打断该轮询，不依赖无限等待。
const PULSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 构造函数等待工作线程完成初始化的总上限，留出 context 与 stream 两阶段余量。
const PULSE_INIT_WAIT_TIMEOUT: Duration = Duration::from_secs(11);

const PA_SAMPLE_FLOAT32LE: c_int = 5;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;

/// 有界音频帧队列投递：满时丢弃最旧帧保留最新帧并显式计数；仅通道断开时返回 `false`。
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
    // 极端并发下仍无法腾出空间：当前帧计入丢弃，但采集线程继续服务后续音频。
    dropped_frames.fetch_add(1, Ordering::Relaxed);
    true
}

/// 锁中毒时仍保留队列/唤醒状态机可恢复性，避免音频关闭路径因 panic poisoning 而永久阻塞。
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

/// 动态加载的 `libpulse.so.0` 函数表；所有指针仅在拥有对应 mainloop 锁时使用。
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

// SAFETY: `PulseApi` 只持有不变动态库句柄与 C 函数指针，不持有任何流状态。
unsafe impl Send for PulseApi {}
// SAFETY: 同上；具体 context/stream 的并发访问由 threaded mainloop 锁串行化。
unsafe impl Sync for PulseApi {}

static PULSE_API: OnceLock<Result<PulseApi, String>> = OnceLock::new();

/// 从动态库复制一个 C 函数指针，统一报告缺失符号，避免运行期才暴露链接错误。
unsafe fn load_symbol<T: Copy>(
    lib: &Library,
    name: &'static [u8],
    label: &str,
) -> Result<T, String> {
    // SAFETY: 调用方提供的 name 均以 NUL 结尾，T 均为对应 C 签名的函数指针类型。
    unsafe { lib.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|err| format!("缺少符号 {label}：{err}"))
}

/// 运行期动态加载 `libpulse.so.0`（同时兼容 PulseAudio 与 PipeWire 的兼容层）。
fn load_pulse_api() -> Result<&'static PulseApi, AppError> {
    let result = PULSE_API.get_or_init(|| {
        // SAFETY: 按标准 SONAME 动态解析 PulseAudio 稳定 C ABI 符号。
        unsafe {
            let lib = Library::new("libpulse.so.0")
                .or_else(|_| Library::new("libpulse.so"))
                .map_err(|err| format!("无法动态加载 libpulse.so.0：{err}"))?;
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

/// 捕获器 Drop 与工作线程共享的 mainloop 唤醒句柄；Mutex 同时保护指针生命周期。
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

    /// 工作线程在流就绪后发布 mainloop；发布前 Drop 只设置停止标志即可。
    fn register(&self, mainloop: *mut PaThreadedMainloop) {
        *lock_unpoison(&self.mainloop) = mainloop as usize;
    }

    /// 工作线程销毁流前摘除指针；与 signal 同一把锁，确保不会出现 signal/free 竞态。
    fn clear(&self) {
        *lock_unpoison(&self.mainloop) = 0;
    }

    /// 在 mainloop 锁内 signal，唤醒正处于 `pa_threaded_mainloop_wait` 的采集线程。
    fn signal(&self) {
        let guard = lock_unpoison(&self.mainloop);
        let mainloop = *guard as *mut PaThreadedMainloop;
        if mainloop.is_null() {
            return;
        }
        // SAFETY: guard 阻止工作线程 concurrently clear/free；mainloop 锁满足 PulseAudio 调用约定。
        unsafe {
            (self.api.mainloop_lock)(mainloop);
            (self.api.mainloop_signal)(mainloop, 0);
            (self.api.mainloop_unlock)(mainloop);
        }
    }
}

/// C 回调只做 signal，不分配、不访问 Rust 队列；数据 peek/drop统一由工作线程在主循环锁内完成。
struct PulseCallbackContext {
    mainloop: *mut PaThreadedMainloop,
    signal: PaThreadedMainloopSignalFn,
}

/// 转发 PulseAudio 回调到 mainloop signal；userdata 生命期由 `PulseStream` 的 Box 保证。
unsafe extern "C" fn signal_pulse_callback(userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: userdata 是 `PulseStream` 中稳定地址的 `PulseCallbackContext`，回调期间流未销毁。
    let context = unsafe { &*userdata.cast::<PulseCallbackContext>() };
    // SAFETY: PulseAudio 在持有 mainloop 锁的回调上下文中调用，signal 是文档允许操作。
    unsafe { (context.signal)(context.mainloop, 0) };
}

/// PulseAudio read callback（数据可读时唤醒工作线程）。
unsafe extern "C" fn pulse_read_callback(
    _stream: *mut PaStream,
    _nbytes: usize,
    userdata: *mut c_void,
) {
    // SAFETY: 仅转发不透明 userdata，不解引用 stream。
    unsafe { signal_pulse_callback(userdata) };
}

/// PulseAudio state callback（FAILED/TERMINATED 也必须唤醒，避免停在无数据 wait）。
unsafe extern "C" fn pulse_state_callback(_stream: *mut PaStream, userdata: *mut c_void) {
    // SAFETY: 仅转发不透明 userdata，不解引用 stream。
    unsafe { signal_pulse_callback(userdata) };
}

/// 工作线程独占的 PulseAudio context/stream；Drop 在同一线程按主循环约定释放。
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
    /// 建立可取消的 record stream；所有可能阻塞的状态等待均检查 stop 并设有期限。
    fn open(
        api: &'static PulseApi,
        source_name: &str,
        wake: Arc<PulseWake>,
        stop: &AtomicBool,
    ) -> Result<Self, AppError> {
        let app_name =
            CString::new("nndesk").map_err(|err| AppError::Media(format!("应用名非法：{err}")))?;
        let stream_name = CString::new("nndesk-system-audio")
            .map_err(|err| AppError::Media(format!("流名非法：{err}")))?;
        let dev_name = CString::new(source_name)
            .map_err(|err| AppError::Media(format!("音频源名非法：{err}")))?;
        // SAFETY: 创建失败返回空指针；成功后由本结构独占并在 Drop 释放。
        let mainloop = unsafe { (api.mainloop_new)() };
        if mainloop.is_null() {
            return Err(AppError::Media("pa_threaded_mainloop_new 失败".to_owned()));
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
        // SAFETY: mainloop 为新创建有效对象，启动失败由 Drop 按 started 标志处理。
        if unsafe { (api.mainloop_start)(mainloop) } < 0 {
            return Err(AppError::Media(
                "pa_threaded_mainloop_start 失败".to_owned(),
            ));
        }
        result.mainloop_started = true;
        // SAFETY: get_api 返回主循环拥有的稳定 API 指针，context_new 在锁内调用。
        let mainloop_api = unsafe { (api.mainloop_get_api)(mainloop) };
        if mainloop_api.is_null() {
            return Err(AppError::Media(
                "pa_threaded_mainloop_get_api 返回空指针".to_owned(),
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
            return Err(AppError::Media("pa_context_new 失败".to_owned()));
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
        // SAFETY: context 已 READY；stream/callback userdata 在 connect 及后续回调期间有效。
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
            return Err(AppError::Media("pa_stream_new 失败".to_owned()));
        }
        result.wait_for_stream(stop)?;
        result.wake.register(mainloop);
        Ok(result)
    }

    /// 轮询 context 状态而不是无限 wait，初始化阶段也可被 stop 打断。
    fn wait_for_context(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media("Linux 音频初始化已取消".to_owned()));
            }
            // SAFETY: 主循环锁保护 context 状态读取，锁在每次短临界区后释放。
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
                        "PulseAudio context 连接失败（state={state}）"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media("PulseAudio context 连接超时".to_owned()));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 轮询 stream 状态，FAILED/TERMINATED 与超时都显式返回，不伪装成静音采集。
    fn wait_for_stream(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media("Linux 音频流初始化已取消".to_owned()));
            }
            // SAFETY: 主循环锁保护 stream 状态读取。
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
                        "PulseAudio record stream 连接失败（state={state}）"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media(
                    "PulseAudio record stream 连接超时".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 等待并 peek 一段数据；stop 由 `PulseWake::signal` 唤醒，数据仅在持锁时复制和 drop。
    fn read_available(
        &self,
        pending: &mut Vec<u8>,
        frame_bytes: usize,
        stop: &AtomicBool,
        dropped_frames: &AtomicU64,
    ) -> Result<bool, AppError> {
        // SAFETY: 整个循环持有 mainloop 锁；wait 会按 PulseAudio 约定释放并重新获取锁。
        unsafe {
            (self.api.mainloop_lock)(self.mainloop);
        }
        loop {
            if stop.load(Ordering::Acquire) {
                // SAFETY: 与上述 lock 配对，退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(false);
            }
            // SAFETY: 当前持有主循环锁，stream 仍由本工作线程独占。
            let state = unsafe { (self.api.stream_get_state)(self.stream) };
            if state == PA_STREAM_FAILED || state == PA_STREAM_TERMINATED {
                // SAFETY: 错误退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!(
                    "PulseAudio record stream 已终止（state={state}）"
                )));
            }
            let mut data: *const c_void = ptr::null();
            let mut nbytes: usize = 0;
            // SAFETY: data/nbytes 为有效 out 指针，peek 不持有返回数据所有权。
            let rc = unsafe { (self.api.stream_peek)(self.stream, &mut data, &mut nbytes) };
            if rc < 0 {
                // SAFETY: 错误退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!("pa_stream_peek 失败（rc={rc}）")));
            }
            if nbytes > 0 {
                if !data.is_null() {
                    let overflow = pending
                        .len()
                        .saturating_add(nbytes)
                        .saturating_sub(MAX_PENDING_PULSE_BYTES);
                    if overflow > 0 && frame_bytes > 0 {
                        // 只丢完整帧，保留末尾不完整帧的字节对齐；计数与编码队列丢帧共用诊断口径。
                        let complete_frames = pending.len() / frame_bytes;
                        let drop_frames = overflow.div_ceil(frame_bytes).min(complete_frames);
                        if drop_frames > 0 {
                            pending.drain(..drop_frames * frame_bytes);
                            dropped_frames.fetch_add(drop_frames as u64, Ordering::Relaxed);
                        }
                    }
                    // SAFETY: PulseAudio 保证 data/nbytes 在本次 peek 到 drop 前有效。
                    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), nbytes) };
                    pending.extend_from_slice(bytes);
                }
                // SAFETY: 无论 data 是否为空洞，都必须 drop 本次 peek 的字节。
                unsafe { (self.api.stream_drop)(self.stream) };
                // SAFETY: 返回前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(true);
            }
            // SAFETY: 当前持锁；wait 原子释放锁并睡眠，read/state callback 或 Drop signal 可唤醒。
            unsafe { (self.api.mainloop_wait)(self.mainloop) };
        }
    }
}

impl Drop for PulseStream {
    fn drop(&mut self) {
        // 先禁止新的外部 signal，再销毁 C 对象；signal 持锁期间 clear 会等待其完成。
        self.wake.clear();
        // SAFETY: 本结构仅由创建/消费它的工作线程析构；先持锁断开和 unref，再按文档无锁 stop。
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

/// 探测本机是否存在可用的 PulseAudio / PipeWire `.monitor` 系统环回音频源名称。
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

    // 兜底检查 cpal 是否直接暴露了带 monitor 标识的输入设备。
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

/// 判断本机 Linux 是否具备真实的 `.monitor` 系统音频环回采集能力。
pub fn has_linux_monitor_audio_source() -> bool {
    detect_linux_monitor_source().is_some()
}

/// 基于 PulseAudio / PipeWire `.monitor` 源的 Linux 系统环回音频采集器。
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
    /// 打开探测到的默认 `.monitor` 环回源并启动后台 10ms 真 Opus 采集线程；无 monitor 源时诚实返回错误。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_source(None)
    }

    /// 按可选 `.monitor` 源名称打开 Linux 环回采集器（`None` 或 `"default"` 自动探测默认输出对应 `.monitor` 源）。
    pub fn new_with_source(source_selector: Option<&str>) -> Result<Self, AppError> {
        let source_name = match normalize_device_selector(source_selector) {
            Some(explicit) => explicit,
            None => detect_linux_monitor_source().ok_or_else(|| {
                AppError::Media(
                    "当前 Linux 主机未检测到可用的 PulseAudio/PipeWire `.monitor` 系统环回音频源，已停用系统音频采集"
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

        // 流在 worker 内创建和销毁，避免原始 C 句柄跨线程发送及构造失败后的所有权歧义。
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
                        //按 little-endian f32 帧边界转换，pending 始终只按完整 read_bytes 消费。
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
                // PulseStream::Drop 先 clear wake、再断开流并 stop/free mainloop。
                drop(stream);
                debug!(source = source_for_log, "Linux .monitor 音频采集线程已退出");
            })
            .map_err(|err| AppError::Media(format!("创建 Linux 音频采集线程失败：{err}")))?;

        // 初始化失败/超时必须唤醒并 join，不能把仍在连接的 worker 留在后台。
        let init_result = init_rx.recv_timeout(PULSE_INIT_WAIT_TIMEOUT);
        if !matches!(&init_result, Ok(Ok(()))) {
            stop.store(true, Ordering::Release);
            wake.signal();
            let _ = worker.join();
            return Err(match init_result {
                Ok(Err(err)) => err,
                Ok(Ok(())) => unreachable!(),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    AppError::Media("Linux PulseAudio 音频初始化超时".to_owned())
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    AppError::Media("Linux PulseAudio 音频初始化线程意外退出".to_owned())
                }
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

    /// 返回当前绑定的 `.monitor` 环回音频源名称。
    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    /// 返回采集队列或原始暂存区满载时为保留最新音频而丢弃的旧帧累计数。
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
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Media(
                format!("Linux .monitor 音频源 {} 已断开", self.source_name),
            )),
        }
    }
}

impl Drop for LinuxMonitorAudioCapturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // mainloop wait 会释放锁，signal 可唤醒 SUSPENDED/无数据时的 worker；随后 join 回收线程。
        self.wake.signal();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 通过 `pactl list short sources` 枚举全部 PulseAudio / PipeWire `.monitor` 音频源。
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

/// 通过 `pactl get-default-sink` 查询当前默认输出设备名，用于优先锁定对应 `.monitor` 源。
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

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
