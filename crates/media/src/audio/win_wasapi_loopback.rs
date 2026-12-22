//! Windows native WASAPI loopback real-time capture worker thread:
//! coordinates `win_wasapi_activate` to finish process exclusion loopback or endpoint loopback
//! initialization, runs a 10ms event-driven loop,
//! forcibly zeroes dirty `AUDCLNT_BUFFERFLAGS_SILENT` samples, pumps the silent keepalive and
//! actively pads zero frames on a 10ms timeout.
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

/// Bounded shutdown wait cap for the capture worker thread.
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap of the capture side's framed PCM block queue (6 x 10ms = 60ms).
const MAX_QUEUED_PCM_CHUNKS: usize = 6;

/// 10ms 48kHz stereo float block delivered by the capture thread to the encoder.
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// PCM block queue owned exclusively by the capture worker thread and its drop count, keeping the
/// worker thread function's parameters from swelling.
struct WasapiChunkQueue {
    tx: Sender<CapturedPcmChunk>,
    rx_for_drop: Receiver<CapturedPcmChunk>,
    dropped_chunks: Arc<AtomicU64>,
}

/// Currently effective WASAPI loopback working mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasapiLoopbackMode {
    /// Win10 20348+ process tree exclusion loopback (excluding the current NNDesk process tree
    /// audio, removing virtual mic self-excited echo).
    ProcessExcludeSelf,
    /// Regular render endpoint loopback (for specifying a particular output device or a smooth
    /// fallback on older systems).
    EndpointLoopback,
}

/// Auto-closing guard for a Win32 `HANDLE`.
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

/// MTA COM guard for a dedicated thread.
struct MtaGuard(bool);

impl Drop for MtaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows native WASAPI loopback session handle.
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
    dropped_chunks: Arc<AtomicU64>,
}

impl WasapiLoopbackStream {
    /// Starts a loopback capture thread pointed at the default render endpoint
    /// (`endpoint_id = None`) or a given WASAPI Endpoint ID.
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|err| {
                AppError::Media(format!("Failed to create the WASAPI stop event: {err}"))
            })?;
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
                // SAFETY: `stop_event_raw` is the manual reset event handle newly created above,
                // handed over to the worker thread to own its lifetime exclusively and closed on
                // exit.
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
            .map_err(|err| {
                AppError::Media(format!("Failed to start the WASAPI Loopback thread: {err}"))
            })?;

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
                    "Initializing Windows WASAPI Loopback timed out".to_owned(),
                ))
            }
        }
    }

    /// Returns the currently effective loopback mode.
    pub const fn mode(&self) -> WasapiLoopbackMode {
        self.mode
    }

    /// Returns the 10ms PCM block receive channel.
    pub fn receiver(&self) -> &Receiver<CapturedPcmChunk> {
        &self.rx
    }

    /// Returns the cumulative count of old PCM blocks dropped to keep the newest audio when the
    /// capture queue was full.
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

/// Runs WASAPI loopback initialization, silent keepalive and the 10ms continuous capture loop on a
/// separate MTA thread.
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
            "WASAPI Loopback thread CoInitializeEx(MTA) failed: {hr:?}"
        ))));
        return;
    }

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                let _ = init_tx.send(Err(AppError::Media(format!(
                    "Failed to create IMMDeviceEnumerator: {err}"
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
                "Failed to create the WASAPI capture event: {err}"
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
            "Failed to start the WASAPI Loopback stream: {err}"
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
    // IAudioClock::GetPosition returns device clock ticks, which are not necessarily equal to
    // sample frames;
    // they must be converted with the same stream's GetFrequency, otherwise each 10ms clock advance
    // would be misjudged as a gap of hundreds of frames.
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
                    // When AUDCLNT_BUFFERFLAGS_SILENT is set the driver buffer may hold stale
                    // audio, so exact 0.0 is written forcibly.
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
            // Silence is padded only once the device timeline is confirmed to have really advanced
            // (or several ticks pass without the clock while timing out),
            // so a momentary scheduling timeout is not misjudged as silence and a fake zero hole
            // inserted, causing pops.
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

/// Safely decodes the WASAPI raw byte buffer into `f32` samples, zeroing abnormal non-finite
/// floats.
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
            // 24-bit little-endian packed signed integer: sign-extended to 32-bit, then normalized
            // by `2^23 - 1`.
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

/// Sends fixed-length `10ms` slices from the staging buffer to the bounded channel; timestamps
/// advance linearly by the monotonic sample frame count,
/// removing burst wall clock timestamps caused by scheduling wakeup jitter; returns `false` when
/// the consumer disconnects.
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
        // When the queue is full the oldest block is dropped and the current fresh block retried;
        // if it still cannot be delivered under extreme concurrency it is counted explicitly,
        // never silently dropping the new block or shifting the queue backlog onto the encoder.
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

/// Queries the current raw tick position of the WASAPI device clock (returns `None` on failure, and
/// the caller falls back to sustained timeout confirmation).
fn query_audio_clock_position(clock: Option<&IAudioClock>) -> Option<u64> {
    let clock = clock?;
    let mut position = 0u64;
    // SAFETY: `position` is a valid u64 output parameter on the stack, and `clock` is valid while
    // the capture session is alive.
    unsafe { clock.GetPosition(&mut position, None) }.ok()?;
    Some(position)
}

/// Queries the WASAPI device clock tick frequency (Hz); on 0/failure the caller uses a bounded wall
/// clock timeout fallback.
fn query_audio_clock_frequency(clock: Option<&IAudioClock>) -> Option<u64> {
    let clock = clock?;
    // SAFETY: `clock` is valid while the capture session is alive, and GetFrequency has no extra
    // output buffer.
    unsafe { clock.GetFrequency() }.ok().filter(|&hz| hz > 0)
}

/// Returns the current UNIX timestamp in microseconds.
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
