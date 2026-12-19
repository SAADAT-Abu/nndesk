//! 供 CPAL 输入采集与实时输出播放共用的多采样格式（`F32`/`I16`/`U16`/`I32`）流构建器与 5ms 防爆音淡入斜坡。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use cpal::{
    Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig,
    traits::{DeviceTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;

pub(crate) use super::cpal_input::RawPcmCaptureChunk;
use super::cpal_input::{CaptureFramePool, MAX_QUEUED_RAW_PCM_CHUNKS};

/// CPAL 输出错误通过原子槽发布，实际格式化/日志由播放工作线程在非实时上下文完成。
#[derive(Clone)]
pub(crate) struct CpalOutputErrorSink {
    invalidated: Arc<AtomicBool>,
    pending: Arc<AtomicU32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CpalOutputErrorKind {
    DeviceInvalidated = 1,
    StreamFailure = 2,
}

impl CpalOutputErrorSink {
    pub(crate) fn new(invalidated: Arc<AtomicBool>) -> Self {
        Self {
            invalidated,
            pending: Arc::new(AtomicU32::new(0)),
        }
    }

    /// 实时错误回调只写原子，不格式化错误、不分配、不记录日志。
    pub(crate) fn publish(&self, err: &cpal::Error) {
        let kind = if is_stream_device_invalidated(err) {
            self.invalidated.store(true, Ordering::Release);
            CpalOutputErrorKind::DeviceInvalidated
        } else {
            CpalOutputErrorKind::StreamFailure
        };
        self.pending.store(kind as u32, Ordering::Release);
    }

    /// 非实时线程读取并清除待处理错误。
    pub(crate) fn take_pending(&self) -> Option<CpalOutputErrorKind> {
        match self.pending.swap(0, Ordering::AcqRel) {
            1 => Some(CpalOutputErrorKind::DeviceInvalidated),
            2 => Some(CpalOutputErrorKind::StreamFailure),
            _ => None,
        }
    }
}

/// 非 F32 输出转换的栈缓冲样本数上限。
pub(crate) const CONVERT_CHUNK_SAMPLES: usize = 4096;

/// 将转换块向下对齐到完整输出帧；返回 0 表示单帧都无法放入固定栈缓冲。
pub(crate) fn output_conversion_chunk_samples(channels: usize) -> usize {
    let ch = channels.max(1);
    if ch > CONVERT_CHUNK_SAMPLES {
        return 0;
    }
    (CONVERT_CHUNK_SAMPLES / ch) * ch
}

use crate::audio::{STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, is_stream_device_invalidated};

/// 热切换采集设备后的 5ms（48kHz 下 240 帧/声道）线性淡入长度，消除不同声卡 ADC 直流偏置跳变咔哒声。
pub(crate) const HOTSWAP_FADE_IN_FRAMES_48K: usize = 240;

/// 对设备热切换或重绑后的首段交错 `f32` 样本施加 `5ms`（240 frames/ch）`0.0 -> 1.0` 线性淡入斜坡。
pub(crate) fn apply_hotswap_fade_in(
    samples: &mut [f32],
    channels: usize,
    remaining_frames: &mut usize,
) {
    if *remaining_frames == 0 || samples.is_empty() || channels == 0 {
        return;
    }
    let total_frames = samples.len() / channels;
    let ramp_total = HOTSWAP_FADE_IN_FRAMES_48K as f32;
    for f in 0..total_frames {
        if *remaining_frames == 0 {
            break;
        }
        let progressed = HOTSWAP_FADE_IN_FRAMES_48K.saturating_sub(*remaining_frames) + 1;
        let gain = (progressed as f32 / ramp_total).clamp(0.0, 1.0);
        let base = f * channels;
        for ch in 0..channels {
            samples[base + ch] *= gain;
        }
        *remaining_frames -= 1;
    }
}

/// 在给定 `cpal::Device` 上启动有状态重采样定长分帧输入流（覆盖 `F32`/`I16`/`U16`/`I32` 采样格式）。
/// RT 输入回调只使用固定栈转换、构造期预分配的重采样/暂存容量及可回收帧池，不分配堆内存或记录日志。
pub(crate) fn build_raw_pcm_input_stream_from_device(
    device: &Device,
    supported: SupportedStreamConfig,
    dst_channels: usize,
    frame_samples: usize,
    invalidated: Arc<AtomicBool>,
    stream_label: &'static str,
) -> Result<(Stream, Receiver<RawPcmCaptureChunk>, CpalOutputErrorSink), AppError> {
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let src_rate = stream_config.sample_rate;
    let src_channels = usize::from(stream_config.channels);

    let (tx, rx) = bounded::<RawPcmCaptureChunk>(MAX_QUEUED_RAW_PCM_CHUNKS);
    let error_sink = CpalOutputErrorSink::new(invalidated);
    let err_cb = {
        let error_sink = error_sink.clone();
        move |err: cpal::Error| error_sink.publish(&err)
    };

    let mut acc = StatefulCaptureAccumulator::new(
        tx,
        src_rate,
        src_channels,
        dst_channels,
        frame_samples,
        stream_label,
    )?;
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| acc.push_f32(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _| {
                push_converted_input(&mut acc, data, |sample| {
                    f32::from(sample) / f32::from(i16::MAX)
                });
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            stream_config,
            move |data: &[u16], _| {
                push_converted_input(&mut acc, data, |sample| (f32::from(sample) / 32768.0) - 1.0);
            },
            err_cb,
            None,
        ),
        SampleFormat::I32 => device.build_input_stream(
            stream_config,
            move |data: &[i32], _| {
                push_converted_input(&mut acc, data, |sample| {
                    ((sample as f64) / f64::from(i32::MAX)) as f32
                });
            },
            err_cb,
            None,
        ),
        other => {
            return Err(AppError::Media(format!(
                "不支持的{stream_label}采集采样格式：{other:?}"
            )));
        }
    }
    .map_err(|err| AppError::Media(format!("构建 cpal {stream_label}采集流失败：{err}")))?;

    stream
        .play()
        .map_err(|err| AppError::Media(format!("启动 cpal {stream_label}采集流失败：{err}")))?;
    Ok((stream, rx, error_sink))
}

/// 在给定输出 `cpal::Device` 上构建并启动实时渲染流（兼容 `F32`/`I16`/`U16`/`I32` 声卡输出格式）。
pub(crate) fn build_f32_output_stream_from_device<F>(
    device: &Device,
    sample_format: SampleFormat,
    stream_config: StreamConfig,
    error_sink: CpalOutputErrorSink,
    mut render_cb: F,
) -> Result<Stream, AppError>
where
    F: FnMut(&mut [f32]) + Send + 'static,
{
    let err_cb = {
        let error_sink = error_sink.clone();
        move |err: cpal::Error| error_sink.publish(&err)
    };

    let output_channels = usize::from(stream_config.channels).max(1);
    let conversion_chunk = output_conversion_chunk_samples(output_channels);
    if conversion_chunk == 0 {
        return Err(AppError::Media(format!(
            "音频输出声道数 {output_channels} 超过实时转换栈缓冲能力"
        )));
    }

    // 非 F32 输出格式转换使用栈上固定块缓冲，确保实时回调内零堆分配且不拆分声道帧。
    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            stream_config,
            move |data: &mut [f32], _| render_cb(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            stream_config,
            move |data: &mut [i16], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                    }
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            stream_config,
            move |data: &mut [u16], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                        *dst = (norm * f32::from(u16::MAX)).round() as u16;
                    }
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::I32 => device.build_output_stream(
            stream_config,
            move |data: &mut [i32], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        *dst =
                            (f64::from(src.clamp(-1.0, 1.0)) * f64::from(i32::MAX)).round() as i32;
                    }
                }
            },
            err_cb,
            None,
        ),
        other => {
            return Err(AppError::Media(format!(
                "不支持的音频输出采样格式：{other:?}"
            )));
        }
    }
    .map_err(|err| AppError::Media(format!("构建 cpal 音频播放流失败：{err}")))?;

    stream
        .play()
        .map_err(|err| AppError::Media(format!("启动 cpal 音频播放流失败：{err}")))?;
    Ok(stream)
}

/// 回调侧有状态连续重采样与定长 10ms 分帧累积器。
/// 所有可变 Vec 的容量在构造期按最坏单块输出计算；回调只在证明容量足够时 extend，绝不靠运行期扩容。
const CAPTURE_PENDING_FRAMES: usize = 8;
const MAX_CAPTURE_RESAMPLED_CHUNK_SAMPLES: usize = 65_536;
const MAX_CAPTURE_PENDING_SAMPLES: usize = 1024 * 1024;

struct StatefulCaptureAccumulator {
    tx: Sender<RawPcmCaptureChunk>,
    pool: Arc<CaptureFramePool>,
    resampler: StatefulResampler,
    src_channels: usize,
    chunk_samples: usize,
    frame_samples: usize,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
}

impl StatefulCaptureAccumulator {
    /// 初始化有状态重采样器、固定帧池与有界暂存；任何无法证明无分配的格式都在建流时拒绝。
    fn new(
        tx: Sender<RawPcmCaptureChunk>,
        src_rate: u32,
        src_channels: usize,
        dst_channels: usize,
        frame_samples: usize,
        stream_label: &'static str,
    ) -> Result<Self, AppError> {
        if src_rate == 0
            || src_channels == 0
            || dst_channels == 0
            || frame_samples == 0
            || !frame_samples.is_multiple_of(dst_channels)
        {
            return Err(AppError::Media(format!(
                "{stream_label}采集格式非法：src_rate={src_rate}, src_channels={src_channels}, dst_channels={dst_channels}, frame_samples={frame_samples}"
            )));
        }
        let chunk_samples = output_conversion_chunk_samples(src_channels);
        if chunk_samples == 0 {
            return Err(AppError::Media(format!(
                "{stream_label}采集声道数 {src_channels} 超过固定栈缓冲能力"
            )));
        }
        let chunk_frames = chunk_samples / src_channels;
        // 捕获路径不启用漂移补偿；额外 0.1% 与 4 帧余量覆盖跨块插值和 reserve 估算。
        let min_step = (f64::from(src_rate) / f64::from(STREAM_AUDIO_SAMPLE_RATE)) * 0.999;
        if !min_step.is_finite() || min_step <= 0.0 {
            return Err(AppError::Media(format!(
                "{stream_label}采集采样率无法计算固定重采样容量"
            )));
        }
        let max_output_frames =
            ((chunk_frames as f64 / min_step).ceil() as usize).saturating_add(4);
        let resampled_capacity = max_output_frames
            .checked_mul(dst_channels)
            .ok_or_else(|| AppError::Media(format!("{stream_label}重采样容量溢出")))?;
        if resampled_capacity > MAX_CAPTURE_RESAMPLED_CHUNK_SAMPLES {
            return Err(AppError::Media(format!(
                "{stream_label}单块重采样容量 {resampled_capacity} 超过实时安全上限"
            )));
        }
        let pending_capacity = frame_samples
            .checked_mul(CAPTURE_PENDING_FRAMES)
            .and_then(|frames| frames.checked_add(resampled_capacity))
            .ok_or_else(|| AppError::Media(format!("{stream_label} PCM 暂存容量溢出")))?;
        if pending_capacity > MAX_CAPTURE_PENDING_SAMPLES {
            return Err(AppError::Media(format!(
                "{stream_label} PCM 暂存容量 {pending_capacity} 超过实时安全上限"
            )));
        }

        Ok(Self {
            tx,
            pool: CaptureFramePool::new(frame_samples),
            resampler: StatefulResampler::new(
                src_rate,
                src_channels,
                STREAM_AUDIO_SAMPLE_RATE,
                dst_channels,
            ),
            src_channels,
            chunk_samples,
            frame_samples,
            resampled_scratch: Vec::with_capacity(resampled_capacity),
            pending: Vec::with_capacity(pending_capacity),
        })
    }

    /// 将任意长度输入切给固定大小块，确保 resampler 的 reserve 永远落在构造期容量内。
    fn push_f32(&mut self, input: &[f32]) {
        for chunk in input.chunks(self.chunk_samples) {
            let complete_samples = (chunk.len() / self.src_channels) * self.src_channels;
            if complete_samples == 0 {
                continue;
            }
            self.resampler
                .process(&chunk[..complete_samples], &mut self.resampled_scratch);
            let produced = self.resampled_scratch.len();
            if !self.make_pending_room(produced) {
                continue;
            }
            // 容量已在上一步证明，extend_from_slice 不会分配。
            self.pending.extend_from_slice(&self.resampled_scratch);
            self.emit_frames();
        }
    }

    /// 为新输出腾出整帧空间；无法满足时丢弃当前块而非触发 Vec 扩容，保持 RT 回调无堆分配。
    fn make_pending_room(&mut self, incoming: usize) -> bool {
        if incoming == 0 {
            return true;
        }
        let capacity = self.pending.capacity();
        if incoming > capacity {
            return false;
        }
        let needed = self.pending.len().saturating_add(incoming);
        if needed <= capacity {
            return true;
        }
        let excess = needed - capacity;
        let complete_frames = self.pending.len() / self.frame_samples;
        let drop_frames = excess.div_ceil(self.frame_samples).min(complete_frames);
        if drop_frames > 0 {
            self.pending.drain(..drop_frames * self.frame_samples);
        }
        if self.pending.len().saturating_add(incoming) > capacity {
            // 保留不变量的最后防线：清空旧暂存并跳过当前块，绝不调用可能分配的 extend。
            self.pending.clear();
            return false;
        }
        true
    }

    /// 只从固定池借出 Vec 并复制整帧；池耗尽或下游满载时丢弃音频，不分配新 Vec。
    fn emit_frames(&mut self) {
        while self.pending.len() >= self.frame_samples {
            let Some(mut samples) = self.pool.checkout() else {
                self.pending.drain(..self.frame_samples);
                continue;
            };
            if samples.capacity() < self.frame_samples {
                // 池不变量遭破坏时宁可丢帧，也绝不在 RT 回调中 reserve。
                self.pending.drain(..self.frame_samples);
                continue;
            }
            samples.clear();
            samples.extend_from_slice(&self.pending[..self.frame_samples]);
            self.pending.drain(..self.frame_samples);
            let chunk =
                RawPcmCaptureChunk::with_pool(samples, now_unix_micros(), Arc::clone(&self.pool));
            match self.tx.try_send(chunk) {
                Ok(()) => {}
                Err(TrySendError::Full(returned)) => drop(returned),
                Err(TrySendError::Disconnected(returned)) => drop(returned),
            }
        }
    }
}

/// 将整数 CPAL 输入逐块转换到固定栈缓冲，完整声道帧后再进入累积器；尾部半帧绝不提交。
fn push_converted_input<T: Copy>(
    acc: &mut StatefulCaptureAccumulator,
    input: &[T],
    convert: impl Fn(T) -> f32,
) {
    let mut scratch = [0.0_f32; CONVERT_CHUNK_SAMPLES];
    for chunk in input.chunks(acc.chunk_samples) {
        let complete_samples = (chunk.len() / acc.src_channels) * acc.src_channels;
        if complete_samples == 0 {
            continue;
        }
        for (dst, &src) in scratch[..complete_samples]
            .iter_mut()
            .zip(chunk[..complete_samples].iter())
        {
            *dst = convert(src);
        }
        acc.push_f32(&scratch[..complete_samples]);
    }
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

#[cfg(test)]
#[path = "../../tests/suites/cpal_input_callbacks.rs"]
mod cpal_input_callback_tests;
