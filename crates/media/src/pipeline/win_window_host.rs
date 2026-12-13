//! 窗口捕获与编码共享一个线程，设备资源不得跨窗口迁移。
//! @author kongweiguang

use crate::{
    capture::win_wgc::{WgcGpuFrame, WinWgcWindowCapturer},
    codec::{
        EncoderFactory, hw_guard, win_mf_enc::MfHardwareEncoder,
        win_mf_enc_vram::VramEncoderBackend, win_nvenc_native::NvencNativeEncoder,
    },
};
use nndesk_application::{
    AppError, WindowCaptureOutcome as Outcome, WindowCaptureTarget, WindowCapturer,
    WindowDiscoveryPort,
    ports::media::{CapturedFrame, EncodedFrame, EncoderConfig, VideoEncoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMediaStatus {
    Minimized,
    Closed,
    Denied,
    Failed,
    Resized(u32, u32),
}

pub struct WindowMediaSpec {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub target: WindowCaptureTarget,
    pub slot: u16,
    pub codec: VideoCodecKind,
    pub hardware: bool,
    pub vram: bool,
    pub config: EncoderConfig,
    pub send: Box<dyn Fn(EncodedFrame) -> bool + Send>,
    pub status: Box<dyn Fn(WindowMediaStatus) + Send>,
    pub allowed: Box<dyn Fn() -> bool + Send>,
}

struct Control {
    stop: AtomicBool,
    idr: AtomicBool,
    idle: AtomicBool,
    config: Mutex<EncoderConfig>,
}

pub struct WindowMediaRunner {
    control: Arc<Control>,
    worker: Option<JoinHandle<()>>,
    done: crossbeam_channel::Receiver<()>,
}

impl WindowMediaRunner {
    /// 设备初始化放在专属线程，失败只回报当前绑定，不影响连接上的其他编码器。
    pub fn spawn(spec: WindowMediaSpec) -> Result<Self, AppError> {
        let control = Arc::new(Control {
            stop: false.into(),
            idr: true.into(),
            idle: false.into(),
            config: Mutex::new(spec.config.clone()),
        });
        let state = control.clone();
        let (completed, done) = crossbeam_channel::bounded(1);
        let worker = thread::Builder::new()
            .name(format!("app-video-{}", spec.slot))
            .spawn(move || {
                let status = run(&spec, &state).unwrap_or_else(|error| {
                    tracing::warn!(%error,"窗口编码失败");
                    WindowMediaStatus::Failed
                });
                if !state.stop.load(Ordering::Acquire) {
                    (spec.status)(status);
                }
                drop(spec);
                drop(completed);
            })
            .map_err(|error| AppError::Media(error.to_string()))?;
        Ok(Self {
            control,
            worker: Some(worker),
            done,
        })
    }

    /// 只保留最新预算，避免积压的旧 ABR 决策覆盖热切换后的值。
    pub fn reconfigure(&self, config: EncoderConfig) {
        *self
            .control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = config;
    }

    /// 静止期间也能唤醒编码器重发缓存帧。
    pub fn request_idr(&self) {
        self.control.idr.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    /// 仅全部窗口静止时才允许连接冻结 ABR。
    pub fn idle(&self) -> bool {
        self.control.idle.load(Ordering::Acquire)
    }

    /// 先阻断输出再唤醒节拍器，超时分离线程避免析构时重复等待。
    pub fn shutdown(&mut self) -> Result<(), AppError> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(());
        };
        self.control.stop.store(true, Ordering::Release);
        worker.thread().unpark();
        if matches!(
            self.done.recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ) {
            self.worker.take();
            return Err(AppError::Timeout("窗口编码器退出超时".into()));
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| AppError::Media("窗口编码线程异常退出".into()))?;
        }
        Ok(())
    }
}

impl Drop for WindowMediaRunner {
    /// 异常退出同样撤销发送许可，避免后台持续采集。
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::error!(%error,"窗口媒体回收失败");
        }
    }
}

enum Encoder {
    Gpu(VramEncoderBackend),
    Cpu(Box<dyn VideoEncoder>),
}
enum Frame {
    Gpu(WgcGpuFrame),
    Cpu(CapturedFrame),
}

/// 只接受能提供共享设备的后端；不可用时仍然只从同一个窗口读回 BGRA。
fn encoder(spec: &WindowMediaSpec) -> Result<Encoder, AppError> {
    if spec.vram && spec.hardware && hw_guard::is_hardware_codec_allowed() {
        if let Ok(native) = NvencNativeEncoder::new(spec.codec, spec.config.clone()) {
            return Ok(Encoder::Gpu(VramEncoderBackend::NativeNvenc(Box::new(
                native,
            ))));
        }
        if let Ok(media) = MfHardwareEncoder::new(spec.codec, spec.config.clone())
            && media.supports_vram_input()
        {
            return Ok(Encoder::Gpu(VramEncoderBackend::Mf(Box::new(media))));
        }
    }
    Ok(Encoder::Cpu(
        EncoderFactory::create(spec.codec, spec.config.clone(), spec.hardware)?.1,
    ))
}

/// 统一两种帧租约的生命周期信号，设备丢失绝不转向屏幕采集。
fn capture<Raw>(
    outcome: Outcome<Raw>,
    wrap: impl FnOnce(Raw) -> Frame,
) -> Result<Option<Frame>, WindowMediaStatus> {
    match outcome {
        Outcome::Frame(frame) => Ok(Some(wrap(frame))),
        Outcome::Timeout => Ok(None),
        Outcome::WindowMinimized => Err(WindowMediaStatus::Minimized),
        Outcome::WindowClosed => Err(WindowMediaStatus::Closed),
        Outcome::AccessDeniedOrUac => Err(WindowMediaStatus::Denied),
        Outcome::NeedsRecreate => Err(WindowMediaStatus::Failed),
    }
}

/// 每个绑定只接受一种物理尺寸，新尺寸经编排器重新分槽后才能进入视频队列。
fn run(spec: &WindowMediaSpec, control: &Control) -> Result<WindowMediaStatus, AppError> {
    let mut encoder = encoder(spec)?;
    let device = match &encoder {
        Encoder::Gpu(gpu) => gpu.d3d11_device().cloned(),
        Encoder::Cpu(_) => None,
    };
    let mut capturer = WinWgcWindowCapturer::new(spec.discovery.clone(), device);
    let media_error =
        |error: nndesk_application::WindowCaptureError| AppError::Media(error.to_string());
    capturer.attach(spec.target.clone()).map_err(media_error)?;
    if !capturer.supports_gpu_sharing() && matches!(encoder, Encoder::Gpu(_)) {
        encoder =
            Encoder::Cpu(EncoderFactory::create(spec.codec, spec.config.clone(), spec.hardware)?.1);
    }
    let mut current = spec.config.clone();
    let mut sequence = 0;
    let mut last = None;
    let mut last_change = Instant::now();
    let mut next = Instant::now();
    while !control.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next && !control.idr.load(Ordering::Acquire) {
            thread::park_timeout(next - now);
            continue;
        }
        if !(spec.allowed)() {
            return Ok(WindowMediaStatus::Denied);
        }
        let desired = control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if desired != current {
            match &mut encoder {
                Encoder::Gpu(gpu) => gpu.reconfigure(&desired)?,
                Encoder::Cpu(cpu) => cpu.reconfigure(&desired)?,
            }
            current = desired;
        }
        next = now + Duration::from_secs_f64(1.0 / f64::from(current.target_fps.max(1)));
        let result = match encoder {
            Encoder::Gpu(_) => capture(
                capturer.capture_next_gpu(16).map_err(media_error)?,
                Frame::Gpu,
            ),
            Encoder::Cpu(_) => capture(capturer.capture_next(16).map_err(media_error)?, Frame::Cpu),
        };
        let frame = match result {
            Ok(frame) => frame,
            Err(status) => return Ok(status),
        };
        let force = control.idr.swap(false, Ordering::AcqRel);
        let changed = match (&last, &frame) {
            (_, None) => false,
            (Some(Frame::Cpu(old)), Some(Frame::Cpu(new))) => old.data != new.data,
            _ => true,
        };
        if changed {
            last_change = now;
            last = frame;
        }
        control.idle.store(
            last_change.elapsed() >= Duration::from_millis(500),
            Ordering::Release,
        );
        if !changed && !force {
            continue;
        }
        let Some(frame) = &last else {
            control.idr.store(force, Ordering::Release);
            continue;
        };
        let (width, height, timestamp) = match frame {
            Frame::Cpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
            Frame::Gpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
        };
        if (width, height) != (current.width, current.height) {
            return Ok(WindowMediaStatus::Resized(width, height));
        }
        let mut payload = Vec::new();
        let meta = match (&mut encoder, frame) {
            (Encoder::Gpu(gpu), Frame::Gpu(raw)) => {
                if force {
                    gpu.request_keyframe();
                }
                gpu.encode_d3d11_texture(raw.texture(), timestamp, &mut payload)?
            }
            (Encoder::Cpu(cpu), Frame::Cpu(raw)) => {
                if force {
                    cpu.request_keyframe();
                }
                cpu.encode(raw, &mut payload)?
            }
            _ => unreachable!(),
        };
        if payload.is_empty() || control.stop.load(Ordering::Acquire) {
            continue;
        }
        let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
        for (enabled, flag) in [
            (meta.is_keyframe, FrameFlags::KEY_FRAME),
            (meta.is_hdr10, FrameFlags::HDR10),
            (meta.is_chroma_444, FrameFlags::CHROMA_444),
        ] {
            if enabled {
                flags = flags.with(flag);
            }
        }
        let header = VideoFrameHeader::new(
            sequence,
            timestamp,
            spec.slot,
            WireVideoCodec::from_domain(spec.codec),
            flags,
            payload.len() as u32,
        )
        .with_encode_time_us(meta.encode_time_us);
        sequence += 1;
        if !(spec.send)(EncodedFrame { header, payload }) {
            control.idr.store(true, Ordering::Release);
        }
    }
    Ok(WindowMediaStatus::Closed)
}
