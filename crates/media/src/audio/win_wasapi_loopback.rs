//! Windows 原生 WASAPI Loopback 实时采集工作线程：
//! 协调 `win_wasapi_activate` 完成进程排除环回或端点环回初始化，运行 10ms 事件驱动循环，
//! 执行 `AUDCLNT_BUFFERFLAGS_SILENT` 脏样本强制清零、静默保活泵送与 10ms 超时主动补零帧。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;
use tracing::{debug, info, warn};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, S_FALSE, S_OK, WAIT_OBJECT_0},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, IAudioClock,
            IMMDeviceEnumerator, MMDeviceEnumerator,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, SetEvent, WaitForSingleObject},
        },
    },
    core::PCWSTR,
};

use crate::audio::{
    OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    resampler::StatefulResampler,
    samples_per_frame,
    win_wasapi_activate::{
        SilentRenderKeepAlive, WasapiSampleEncoding, init_endpoint_loopback,
        init_process_exclude_loopback, resolve_wasapi_render_endpoint,
    },
};

/// 采集工作线程有界停机等待上限。
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);
/// 采集侧已分帧 PCM 块队列上限（6 × 10ms = 60ms）。
const MAX_QUEUED_PCM_CHUNKS: usize = 6;

/// 采集线程向编码器交付的 10ms 48kHz 双声道浮点块。
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// 采集工作线程独占的 PCM 块队列及其丢弃计数，避免工作线程函数参数膨胀。
struct WasapiChunkQueue {
    tx: Sender<CapturedPcmChunk>,
    rx_for_drop: Receiver<CapturedPcmChunk>,
    dropped_chunks: Arc<AtomicU64>,
}

/// 当前生效的 WASAPI Loopback 工作模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasapiLoopbackMode {
    /// Win10 20348+ 进程树排除环回（排除当前 NNDesk 进程树音频，消除虚拟麦自激回声）。
    ProcessExcludeSelf,
    /// 常规渲染端点环回（用于指定具体输出设备或低版本系统平滑回退）。
    EndpointLoopback,
}

/// Win32 `HANDLE` 自动关闭守卫。
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 专用线程 MTA COM 守卫。
struct MtaGuard(bool);

impl Drop for MtaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows 原生 WASAPI Loopback 会话句柄。
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
    dropped_chunks: Arc<AtomicU64>,
}

impl WasapiLoopbackStream {
    /// 启动指向默认渲染端点（`endpoint_id = None`）或指定 WASAPI Endpoint ID 的环回采集线程。
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|err| AppError::Media(format!("创建 WASAPI 停止事件失败：{err}")))?;
        let stop_event_raw = stop_event.0 as isize;
        let (tx, rx) = bounded::<CapturedPcmChunk>(MAX_QUEUED_PCM_CHUNKS);
        let rx_for_drop = rx.clone();
        let (init_tx, init_rx) = bounded::<Result<WasapiLoopbackMode, AppError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let worker_queue = WasapiChunkQueue {
            tx,
            rx_for_drop,
            dropped_chunks: Arc::clone(&dropped_chunks),
        };
        let target_id = endpoint_id.map(str::to_owned);

        let worker = thread::Builder::new()
            .name("nndesk-wasapi-loopback".to_owned())
            .spawn(move || {
                // SAFETY: `stop_event_raw` 为上方新创建的手动重置事件句柄，移交工作线程独占生命周期并在退出时关闭。
                let owned_stop = OwnedHandle(HANDLE(stop_event_raw as *mut c_void));
                run_wasapi_loopback_worker(
                    target_id,
                    owned_stop,
                    stop_clone,
                    invalidated,
                    worker_queue,
                    init_tx,
                );
            })
            .map_err(|err| AppError::Media(format!("启动 WASAPI Loopback 线程失败：{err}")))?;

        match init_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(mode)) => Ok(Self {
                rx,
                stop,
                stop_event_raw,
                worker: Some(worker),
                mode,
                dropped_chunks,
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                unsafe {
                    let _ = SetEvent(HANDLE(stop_event_raw as *mut c_void));
                }
                let _ = worker.join();
                Err(AppError::Timeout(
                    "初始化 Windows WASAPI Loopback 超时".to_owned(),
                ))
            }
        }
    }

    /// 返回当前生效的环回模式。
    pub const fn mode(&self) -> WasapiLoopbackMode {
        self.mode
    }

    /// 返回 10ms PCM 块接收通道。
    pub fn receiver(&self) -> &Receiver<CapturedPcmChunk> {
        &self.rx
    }

    /// 返回采集队列满载时为保留最新音频而丢弃的旧 PCM 块累计数。
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }
}

impl Drop for WasapiLoopbackStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                unsafe {
                    let _ = SetEvent(HANDLE(self.stop_event_raw as *mut c_void));
                }
            }
            let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                warn!("WASAPI Loopback 采集线程未在有界时间内退出，已分离回收");
            }
        }
    }
}

/// 独立 MTA 线程执行 WASAPI Loopback 初始化、静默保活与 10ms 连续采集循环。
fn run_wasapi_loopback_worker(
    target_endpoint_id: Option<String>,
    stop_event: OwnedHandle,
    stop: Arc<AtomicBool>,
    invalidated: Arc<AtomicBool>,
    queue: WasapiChunkQueue,
    init_tx: Sender<Result<WasapiLoopbackMode, AppError>>,
) {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _mta = MtaGuard(hr == S_OK || hr == S_FALSE);
    if hr != S_OK && hr != S_FALSE {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "WASAPI Loopback 线程 CoInitializeEx(MTA) 失败：{hr:?}"
        ))));
        return;
    }

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                let _ = init_tx.send(Err(AppError::Media(format!(
                    "创建 IMMDeviceEnumerator 失败：{err}"
                ))));
                return;
            }
        };

    let render_endpoint =
        match resolve_wasapi_render_endpoint(&enumerator, target_endpoint_id.as_deref()) {
            Ok(dev) => dev,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };

    let keep_alive = match SilentRenderKeepAlive::start(&render_endpoint) {
        Ok(ka) => Some(ka),
        Err(err) => {
            debug!("未能建立 WASAPI 静默保活渲染流，依赖 10ms 超时补零兜底：{err}");
            None
        }
    };

    let capture_event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
        Ok(ev) => OwnedHandle(ev),
        Err(err) => {
            let _ = init_tx.send(Err(AppError::Media(format!(
                "创建 WASAPI 采集事件失败：{err}"
            ))));
            return;
        }
    };

    let initialized = if target_endpoint_id.is_none() {
        match init_process_exclude_loopback(capture_event.0) {
            Ok(cap) => Ok((WasapiLoopbackMode::ProcessExcludeSelf, cap)),
            Err(proc_err) => {
                debug!("Process Loopback 不可用，平滑回退常规端点 Loopback：{proc_err}");
                init_endpoint_loopback(&render_endpoint, capture_event.0)
                    .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
            }
        }
    } else {
        init_endpoint_loopback(&render_endpoint, capture_event.0)
            .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
    };

    let (mode, cap) = match initialized {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    if let Err(err) = unsafe { cap.audio_client.Start() } {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "启动 WASAPI Loopback 流失败：{err}"
        ))));
        return;
    }

    info!(
        ?mode,
        src_rate = cap.src_rate,
        src_channels = cap.src_channels,
        encoding = ?cap.encoding,
        "Windows 原生 WASAPI Loopback 采集流已就绪"
    );
    let _ = init_tx.send(Ok(mode));

    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        OPUS_AUDIO_FRAME_MS,
    );
    let mut resampler = StatefulResampler::new(
        cap.src_rate,
        cap.src_channels,
        STREAM_AUDIO_SAMPLE_RATE,
        usize::from(STREAM_AUDIO_CHANNELS),
    );
    let mut raw_f32 = Vec::with_capacity(frame_samples * 2);
    let mut resampled = Vec::with_capacity(frame_samples * 2);
    let mut pending = Vec::with_capacity(frame_samples * 4);
    let frame_interval = Duration::from_millis(u64::from(OPUS_AUDIO_FRAME_MS));
    let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
    let frame_interval_src_frames =
        ((cap.src_rate as usize) * usize::from(OPUS_AUDIO_FRAME_MS) / 1000).max(1);
    let mut last_audio_activity = Instant::now();
    // IAudioClock::GetPosition 返回的是设备时钟 tick，并非固定等于采样帧；
    // 必须用同一流的 GetFrequency 换算，否则会把每次 10ms 时钟推进误判成数百帧缺口。
    let clock_frequency = query_audio_clock_frequency(cap.audio_clock.as_ref()).unwrap_or(0);
    let mut last_clock_position = query_audio_clock_position(cap.audio_clock.as_ref());
    let stream_epoch_us = now_unix_micros();
    let mut emitted_frames_48k: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let _wait_rc =
            unsafe { WaitForSingleObject(capture_event.0, u32::from(OPUS_AUDIO_FRAME_MS)) };
        if stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0
        {
            break;
        }

        if let Some(ka) = &keep_alive
            && let Err(err) = ka.pump_silence()
            && err.code() == AUDCLNT_E_DEVICE_INVALIDATED
        {
            invalidated.store(true, Ordering::Release);
            break;
        }

        let mut captured_any = false;
        loop {
            let packet_frames = match unsafe { cap.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        invalidated.store(true, Ordering::Release);
                    }
                    warn!("WASAPI GetNextPacketSize 异常，触发热重绑：{err}");
                    stop.store(true, Ordering::Release);
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(err) = unsafe {
                cap.capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            } {
                if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    invalidated.store(true, Ordering::Release);
                }
                stop.store(true, Ordering::Release);
                break;
            }

            if num_frames > 0 {
                captured_any = true;
                let total_src_samples = (num_frames as usize) * cap.src_channels;
                raw_f32.clear();
                let is_silent =
                    (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                if is_silent {
                    // 命中 AUDCLNT_BUFFERFLAGS_SILENT 时驱动缓冲可能残留陈旧音频，强制写精确 0.0。
                    raw_f32.resize(total_src_samples, 0.0);
                } else {
                    decode_wasapi_buffer_to_f32(
                        data_ptr,
                        total_src_samples,
                        cap.encoding,
                        &mut raw_f32,
                    );
                }
                let _ = unsafe { cap.capture_client.ReleaseBuffer(num_frames) };

                resampler.process(&raw_f32, &mut resampled);
                pending.extend_from_slice(&resampled);
                if !drain_pending_chunks(
                    &mut pending,
                    frame_samples,
                    &queue.tx,
                    &queue.rx_for_drop,
                    &queue.dropped_chunks,
                    stream_epoch_us,
                    &mut emitted_frames_48k,
                ) {
                    stop.store(true, Ordering::Release);
                    break;
                }
            } else {
                let _ = unsafe { cap.capture_client.ReleaseBuffer(0) };
            }
        }

        if captured_any {
            last_audio_activity = Instant::now();
            if let Some(pos) = query_audio_clock_position(cap.audio_clock.as_ref()) {
                last_clock_position = Some(pos);
            }
        } else {
            // 仅在确认设备时间轴真实推进（或持续多拍无时钟超时）时才补静音，
            // 避免把瞬时调度超时误判为静音而插入假零洞造成爆音。
            let now = Instant::now();
            let clock_pos = query_audio_clock_position(cap.audio_clock.as_ref());
            let confirmed_gap_src_frames = match (clock_pos, last_clock_position) {
                (Some(pos), Some(prev)) if clock_frequency > 0 => {
                    let advanced_ticks = pos.wrapping_sub(prev) as u128;
                    let advanced = (advanced_ticks.saturating_mul(cap.src_rate as u128)
                        / u128::from(clock_frequency))
                    .min(usize::MAX as u128) as usize;
                    if advanced >= frame_interval_src_frames {
                        last_clock_position = Some(pos);
                        Some(advanced.min(frame_interval_src_frames * 4))
                    } else {
                        None
                    }
                }
                (Some(pos), None) => {
                    last_clock_position = Some(pos);
                    None
                }
                _ => None,
            };
            let sustained_no_clock_gap = clock_frequency == 0
                && now.saturating_duration_since(last_audio_activity) >= frame_interval * 3;
            if let Some(advanced_src_frames) = confirmed_gap_src_frames {
                let missing_48k_frames = (advanced_src_frames * STREAM_AUDIO_SAMPLE_RATE as usize
                    / (cap.src_rate as usize).max(1))
                .max(1)
                .min(frames_per_chunk * 4);
                pending.resize(
                    pending.len() + missing_48k_frames * usize::from(STREAM_AUDIO_CHANNELS),
                    0.0,
                );
                last_audio_activity = now;
            } else if sustained_no_clock_gap {
                let elapsed_us = now
                    .saturating_duration_since(last_audio_activity)
                    .as_micros();
                let missed_frames =
                    (elapsed_us / frame_interval.as_micros().max(1)).clamp(1, 4) as usize;
                pending.resize(pending.len() + frame_samples * missed_frames, 0.0);
                last_audio_activity = now;
            } else {
                continue;
            }
            if !drain_pending_chunks(
                &mut pending,
                frame_samples,
                &queue.tx,
                &queue.rx_for_drop,
                &queue.dropped_chunks,
                stream_epoch_us,
                &mut emitted_frames_48k,
            ) {
                break;
            }
        }
    }

    unsafe {
        let _ = cap.audio_client.Stop();
    }
}

/// 将 WASAPI 原始字节缓冲安全解码为 `f32` 样本并清零异常非有限浮点数。
fn decode_wasapi_buffer_to_f32(
    data_ptr: *const u8,
    total_samples: usize,
    encoding: WasapiSampleEncoding,
    out: &mut Vec<f32>,
) {
    out.reserve(total_samples);
    match encoding {
        WasapiSampleEncoding::Float32 => {
            let f_ptr = data_ptr.cast::<f32>();
            for i in 0..total_samples {
                let v = unsafe { ptr::read_unaligned(f_ptr.add(i)) };
                out.push(if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }
        WasapiSampleEncoding::Pcm16 => {
            let i_ptr = data_ptr.cast::<i16>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(f32::from(s) / f32::from(i16::MAX));
            }
        }
        WasapiSampleEncoding::Pcm24Packed => {
            // 24-bit 小端紧凑有符号整数：符号扩展至 32-bit 后按 `2^23 - 1` 归一化。
            for i in 0..total_samples {
                let off = i * 3;
                let b0 = unsafe { *data_ptr.add(off) };
                let b1 = unsafe { *data_ptr.add(off + 1) };
                let b2 = unsafe { *data_ptr.add(off + 2) };
                let raw = ((i32::from(b2 as i8)) << 16) | (i32::from(b1) << 8) | i32::from(b0);
                out.push(((raw as f64) / 8_388_607.0).clamp(-1.0, 1.0) as f32);
            }
        }
        WasapiSampleEncoding::Pcm32 => {
            let i_ptr = data_ptr.cast::<i32>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(((s as f64) / f64::from(i32::MAX)).clamp(-1.0, 1.0) as f32);
            }
        }
    }
}

/// 从暂存缓冲按 `10ms` 定长切片发送到有界通道；时间戳由单调采样帧计数线性推进，
/// 消除调度唤醒抖动导致的突发墙钟时间戳；消费端断开时返回 `false`。
fn drain_pending_chunks(
    pending: &mut Vec<f32>,
    frame_samples: usize,
    tx: &Sender<CapturedPcmChunk>,
    rx_for_drop: &Receiver<CapturedPcmChunk>,
    dropped_chunks: &AtomicU64,
    stream_epoch_us: u64,
    emitted_frames_48k: &mut u64,
) -> bool {
    let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
    while pending.len() >= frame_samples {
        let samples: Vec<f32> = pending.drain(..frame_samples).collect();
        let delta_us =
            emitted_frames_48k.saturating_mul(1_000_000) / u64::from(STREAM_AUDIO_SAMPLE_RATE);
        let timestamp_us = stream_epoch_us.saturating_add(delta_us);
        *emitted_frames_48k = emitted_frames_48k.saturating_add(frames_per_chunk as u64);
        let mut chunk = CapturedPcmChunk {
            samples,
            timestamp_us,
        };
        let mut delivered = false;
        // 队列满时丢弃最旧块并重试当前新鲜块；极端并发仍无法投递时显式计数，
        // 绝不静默丢新块或把队列积压转嫁给编码器。
        for _ in 0..(MAX_QUEUED_PCM_CHUNKS + 2) {
            match tx.try_send(chunk) {
                Ok(()) => {
                    delivered = true;
                    break;
                }
                Err(TrySendError::Full(returned)) => {
                    chunk = returned;
                    if rx_for_drop.try_recv().is_ok() {
                        dropped_chunks.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if !delivered {
            dropped_chunks.fetch_add(1, Ordering::Relaxed);
        }
    }
    true
}

/// 查询 WASAPI 设备时钟当前原始 tick 位置（失败时返回 `None`，由调用方回退到持续超时确认）。
fn query_audio_clock_position(clock: Option<&IAudioClock>) -> Option<u64> {
    let clock = clock?;
    let mut position = 0u64;
    // SAFETY: `position` 为有效栈上 u64 输出参数，`clock` 在捕获会话存活期间有效。
    unsafe { clock.GetPosition(&mut position, None) }.ok()?;
    Some(position)
}

/// 查询 WASAPI 设备时钟 tick 频率（Hz）；返回 0/失败时调用方使用有界墙钟超时兜底。
fn query_audio_clock_frequency(clock: Option<&IAudioClock>) -> Option<u64> {
    let clock = clock?;
    // SAFETY: `clock` 在捕获会话存活期间有效，GetFrequency 无额外输出缓冲。
    unsafe { clock.GetFrequency() }.ok().filter(|&hz| hz > 0)
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
