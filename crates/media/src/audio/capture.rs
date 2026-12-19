//! 跨平台系统环回音频采集器与工厂：
//! - Windows 优先走原生 `WasapiLoopbackStream`（支持 Win10 20348+ 进程树排除环回、静默渲染保活、
//!   `AUDCLNT_BUFFERFLAGS_SILENT` 清零与 10ms 超时主动补零静音帧）；
//! - 彻底铲除无默认输出设备时回退打开 `default_input_device` 偷采物理麦克风的高危隐私缺陷，
//!   无输出设备时仅尝试绑定已安装虚拟扬声器，否则明确返回无播放设备状态；
//! - 输出统一经 `OpusAudioEncoder::new_system_stereo()` 编码为 48kHz 双声道 10ms 超低延迟真 Opus 帧，
//!   并支持按设备 ID/名称精确选择与会话中免停机热切换。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
use cpal::traits::HostTrait;
use cpal::{Stream, traits::DeviceTrait};
use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

pub(crate) use crate::audio::cpal_stream::{
    CpalOutputErrorSink, HOTSWAP_FADE_IN_FRAMES_48K, RawPcmCaptureChunk, apply_hotswap_fade_in,
    build_raw_pcm_input_stream_from_device,
};
#[cfg(windows)]
use crate::audio::devices::probe_virtual_speaker_output_device;
pub use crate::audio::mic::CpalMicrophoneCapturer;
use crate::audio::{
    AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap, DEFAULT_AUDIO_REBIND_BACKOFF,
    OPUS_AUDIO_FRAME_MS, OpusAudioEncoder, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    devices::{
        enumerate_audio_output_devices, normalize_device_selector, resolve_output_device,
        try_open_with_default_fallback,
    },
    samples_per_frame,
};

/// 跨平台系统环回与麦克风音频采集工厂。
pub struct AudioCapturerFactory;

impl AudioCapturerFactory {
    /// 创建当前平台默认的系统环回音频采集器（输出 48kHz 双声道 10ms 真 Opus 帧）。
    pub fn create_system_loopback() -> Result<Box<dyn AudioCapturer>, AppError> {
        Self::create_system_loopback_for_device(None)
    }

    /// 按可选输出设备 ID/名称创建系统环回音频采集器（`None` 或 `"default"` 跟随默认输出设备）。
    pub fn create_system_loopback_for_device(
        device_selector: Option<&str>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(CpalAudioCapturer::new_with_device(
                device_selector,
            )?))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = device_selector;
            Ok(Box::new(
                crate::audio::mac_coreaudio_tap::MacCoreAudioTapCapturer::new_system_loopback()?,
            ))
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Box::new(
                crate::audio::linux_audio::LinuxMonitorAudioCapturer::new_with_source(
                    device_selector,
                )?,
            ))
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = device_selector;
            Err(AppError::Media(
                "当前平台尚未实现系统环回音频采集器".to_owned(),
            ))
        }
    }

    /// 创建主控端默认麦克风输入采集器（自动挂接默认播放参考流启用 WebRTC AEC3 回声消除 + 10ms 单声道真 Opus）。
    pub fn create_microphone_input() -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new()?))
    }

    /// 按指定麦克风设备 ID/名称创建输入采集器（保留默认播放参考流 AEC3 回声消除）。
    pub fn create_microphone_input_for_device(
        device_selector: Option<&str>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new_with_device(
            device_selector,
        )?))
    }

    /// 按指定麦克风设备与显式远端播放参考流句柄创建带 AEC3 回声消除的麦克风采集器。
    pub fn create_microphone_input_with_aec(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new_with_aec(
            device_selector,
            reference_tap,
        )?))
    }
}

/// 平台底层环回后端句柄枚举。
enum LoopbackBackend {
    #[cfg(windows)]
    Wasapi(crate::audio::win_wasapi_loopback::WasapiLoopbackStream),
    Cpal {
        _stream: Stream,
        rx: Receiver<RawPcmCaptureChunk>,
        errors: CpalOutputErrorSink,
    },
}

/// 系统输出音频环回采集器（支持热切换目标输出设备、设备失效自动重建与 10ms 真 Opus 超低延迟编码）。
pub struct CpalAudioCapturer {
    backend: Option<LoopbackBackend>,
    encoder: OpusAudioEncoder,
    opus_payload_scratch: Vec<u8>,
    seq: Arc<AtomicU32>,
    rebind: AudioHotRebindTracker,
    selected_device: Option<String>,
    fade_in_remaining: usize,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: 底层 WASAPI 工作线程或已启动 `cpal::Stream` 均通过有界线程安全通道传输 PCM 块，析构时统一停止回收。
unsafe impl Send for CpalAudioCapturer {}

impl CpalAudioCapturer {
    /// 启动跟随系统默认输出设备的环回采集（无物理输出设备时仅绑定虚拟扬声器，绝不回退偷采物理麦克风）。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_device(None)
    }

    /// 按指定输出设备 ID 或名称启动环回采集（传入 `None` 或 `"default"` 跟随系统默认输出设备）。
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        let normalized = normalize_device_selector(device_selector);
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 默认设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let encoder = OpusAudioEncoder::new_system_stereo()?;
        let backend = open_loopback_backend(normalized.as_deref(), rebind.invalidated_flag())?;

        Ok(Self {
            backend: Some(backend),
            encoder,
            opus_payload_scratch: Vec::with_capacity(256),
            seq: Arc::new(AtomicU32::new(1)),
            rebind,
            selected_device: normalized,
            fade_in_remaining: HOTSWAP_FADE_IN_FRAMES_48K,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        })
    }

    /// 运行时热切换环回采集的目标输出设备（`None` 或 `"default"` 恢复跟随系统默认扬声器）：
    /// 先只读校验目标输出端点存在（无效时不打断当前流），随后显式先释放旧流句柄再启动新流并触发 5ms 线性淡入防爆音。
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        let normalized = normalize_device_selector(device_selector);
        if let Some(target) = normalized.as_deref() {
            let host = cpal::default_host();
            let _ = resolve_output_device(&host, Some(target))?;
        }
        // 先干净关闭旧流释放底层 WASAPI/CPAL 句柄，再在新端点上启动采集流。
        self.backend = None;
        let new_backend =
            open_loopback_backend(normalized.as_deref(), self.rebind.invalidated_flag())?;
        self.backend = Some(new_backend);
        self.selected_device = normalized;
        self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// 返回当前显式锁定的输出设备标识符（`None` 表示跟随系统默认输出设备）。
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// 动态调整系统音频 Opus 目标比特率（自动钳位在 `96~128 kbps`）。
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        self.encoder.set_bitrate_bps(bitrate_bps);
    }

    /// Windows 诊断辅助：返回当前生效的原生 WASAPI Loopback 模式（进程树排除环回或端点环回）。
    #[cfg(windows)]
    pub fn wasapi_loopback_mode(
        &self,
    ) -> Option<crate::audio::win_wasapi_loopback::WasapiLoopbackMode> {
        match &self.backend {
            Some(LoopbackBackend::Wasapi(s)) => Some(s.mode()),
            _ => None,
        }
    }

    /// Windows 诊断辅助：返回原生 WASAPI 采集队列因满载而丢弃的旧 PCM 块累计数。
    #[cfg(windows)]
    pub fn wasapi_dropped_chunks(&self) -> Option<u64> {
        match &self.backend {
            Some(LoopbackBackend::Wasapi(s)) => Some(s.dropped_chunks()),
            _ => None,
        }
    }

    /// 主动触发一次默认音频设备重绑检查（供 UI 刷新或集成测试触发）。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到设备变更或旧流失效，释放旧流并按当前设备选择策略重建环回后端。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.backend.is_none(), now)
        {
            return;
        }
        self.backend = None;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(self.selected_device.as_deref(), true, |target| {
            open_loopback_backend(target, Arc::clone(&flag))
        }) {
            Ok((new_backend, fell_back_to_default)) => {
                if fell_back_to_default {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定的音频输出设备已拔出离线，系统环回采集已优雅回退至默认输出端点"
                    );
                    self.selected_device = None;
                }
                self.backend = Some(new_backend);
                self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    target = self.selected_device.as_deref().unwrap_or("<default>"),
                    "系统音频环回采集流已完成无缝热重绑"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("系统音频环回采集流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioCapturer for CpalAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        self.maybe_rebind_stream();
        let Some(backend) = &self.backend else {
            let sleep_ms = u64::from(timeout_ms).min(50);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(None);
        };

        let timeout = Duration::from_millis(u64::from(timeout_ms));
        if let LoopbackBackend::Cpal { errors, .. } = backend
            && let Some(kind) = errors.take_pending()
        {
            warn!(?kind, "CPAL 环回音频输入流报告异步错误");
        }
        let recv_result = match backend {
            #[cfg(windows)]
            LoopbackBackend::Wasapi(s) => s
                .receiver()
                .recv_timeout(timeout)
                .map(|c| RawPcmCaptureChunk::new(c.samples, c.timestamp_us)),
            LoopbackBackend::Cpal { rx, .. } => rx.recv_timeout(timeout),
        };

        match recv_result {
            Ok(mut chunk) => {
                apply_hotswap_fade_in(
                    &mut chunk.samples,
                    usize::from(STREAM_AUDIO_CHANNELS),
                    &mut self.fade_in_remaining,
                );
                self.encoder
                    .encode_10ms_frame(&chunk.samples, &mut self.opus_payload_scratch)?;
                Ok(Some(AudioFrame {
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    timestamp_us: chunk.timestamp_us,
                    sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                    channels: STREAM_AUDIO_CHANNELS,
                    frame_ms: OPUS_AUDIO_FRAME_MS,
                    payload: self.opus_payload_scratch.clone(),
                }))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                warn!("音频环回采集通道已断开，标记设备失效并准备热重绑");
                self.backend = None;
                self.rebind.mark_invalidated();
                Ok(None)
            }
        }
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_output_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// 打开平台输出环回后端：严禁在无输出设备时回退物理麦克风！
fn open_loopback_backend(
    device_selector: Option<&str>,
    invalidated: Arc<AtomicBool>,
) -> Result<LoopbackBackend, AppError> {
    #[cfg(windows)]
    {
        // 解析目标输出设备 WASAPI Endpoint ID：
        // - `None` 时检查系统默认输出设备；若无默认物理输出设备，仅尝试查找虚拟扬声器输出设备；
        // - `Some(sel)` 时通过输出设备列表将友好名称或 ID 统一解析为精确 WASAPI Endpoint ID。
        let host = cpal::default_host();
        let resolved_endpoint_id = if let Some(sel) = device_selector {
            let dev = resolve_output_device(&host, Some(sel))?;
            Some(
                dev.id().map(|d| d.id().to_owned()).map_err(|err| {
                    AppError::Media(format!("读取输出设备 WASAPI ID 失败：{err}"))
                })?,
            )
        } else if host.default_output_device().is_some() {
            None
        } else if let Some(virtual_spk) = probe_virtual_speaker_output_device() {
            Some(virtual_spk.id)
        } else {
            return Err(AppError::NotFound(
                "本机未检测到任何音频输出设备或虚拟扬声器（已拒绝回退采集物理麦克风）".to_owned(),
            ));
        };

        if let Ok(wasapi_stream) = crate::audio::win_wasapi_loopback::WasapiLoopbackStream::start(
            resolved_endpoint_id.as_deref(),
            Arc::clone(&invalidated),
        ) {
            return Ok(LoopbackBackend::Wasapi(wasapi_stream));
        }
    }

    let host = cpal::default_host();
    let device = resolve_output_device(&host, device_selector)?;
    let supported = device
        .default_output_config()
        .map_err(|err| AppError::Media(format!("获取音频输出设备配置失败：{err}")))?;
    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        OPUS_AUDIO_FRAME_MS,
    );
    let (stream, rx, errors) = build_raw_pcm_input_stream_from_device(
        &device,
        supported,
        usize::from(STREAM_AUDIO_CHANNELS),
        frame_samples,
        invalidated,
        "环回音频",
    )?;
    Ok(LoopbackBackend::Cpal {
        _stream: stream,
        rx,
        errors,
    })
}
