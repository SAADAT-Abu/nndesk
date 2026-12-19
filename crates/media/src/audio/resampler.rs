//! 跨回调相位连续的有状态线性重采样与声道混音器（`StatefulResampler`）。
//!
//! 根因设计说明：
//! 旧版无状态 `resample_and_remix_f32` 在每次 5~10ms 回调内独立对 `dst_frames` 取整重算步长，
//! 且末尾采用 `.min(src_frames - 1)` 截断并在下次回调清零相位，导致 `44.1kHz -> 48kHz`
//! 每秒约 100 次回调边界产生周期性相位跳变（100Hz 谐波底噪）。
//! 本模块通过 `f64` 精确比率步长、跨块保留小数相位余数与上一块末帧历史样本，使任意切块序列的输出
//! 与整段连续重采样保持数学等价。
//!
//! @author kongweiguang

/// 稳态时钟漂移补偿上限（±500 ppm，约 ±0.05% 音高变化，人耳不可感知）。
/// 两台独立设备（如 Mac Studio 与 MacBook Air）标称 48kHz 晶振漂移通常为 20~200 ppm。
pub const MAX_STEADY_DRIFT_PPM: f64 = 500.0;
/// 轻度积压追赶上限（±1000 ppm）：仅在缓冲区小幅超额时短时使用，防止长期音高偏移。
pub const MAX_CATCHUP_DRIFT_PPM: f64 = 1_000.0;

/// 跨回调有状态线性重采样与声道混音器。
#[derive(Clone, Debug)]
pub struct StatefulResampler {
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    /// 标称源/目标采样率步长 `src_rate / dst_rate`，不随回调块大小抖动。
    nominal_step: f64,
    /// 动态时钟漂移补偿（ppm）：正值加速播放（步长变大、产出更少目标帧、加快消耗输入积压），
    /// 负值减速播放（步长变小、产出更多目标帧、积累缓冲）。
    drift_ppm: f64,
    /// 下一个待输出目标帧在当前输入块局部坐标系中的浮点源帧位置；
    /// 当 `has_prev == true` 时允许处于 `(-1.0, 0.0)`，表示在 `prev_frame` 与本块第 0 帧之间插值。
    local_pos: f64,
    /// 上一次回调块最后一帧已按 `dst_channels` 混音的样本（对应当前块局部坐标 `-1`）。
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl StatefulResampler {
    /// 创建指定源格式到目标格式的有状态重采样器。
    pub fn new(src_rate: u32, src_channels: usize, dst_rate: u32, dst_channels: usize) -> Self {
        let safe_src_rate = src_rate.max(1);
        let safe_dst_rate = dst_rate.max(1);
        let safe_dst_ch = dst_channels.max(1);
        Self {
            src_rate,
            src_channels,
            dst_rate,
            dst_channels,
            nominal_step: f64::from(safe_src_rate) / f64::from(safe_dst_rate),
            drift_ppm: 0.0,
            local_pos: 0.0,
            prev_frame: vec![0.0; safe_dst_ch],
            has_prev: false,
        }
    }

    /// 返回当前配置的源采样率与声道数。
    pub const fn source_format(&self) -> (u32, usize) {
        (self.src_rate, self.src_channels)
    }

    /// 返回当前配置的目标采样率与声道数。
    pub const fn target_format(&self) -> (u32, usize) {
        (self.dst_rate, self.dst_channels)
    }

    /// 返回当前生效的时钟漂移补偿值（ppm）。
    pub fn drift_ppm(&self) -> f64 {
        self.drift_ppm
    }

    /// 设置稳态时钟漂移补偿（ppm，正值加速播放消耗积压，负值减速积累缓冲），钳位至 ±500 ppm。
    pub fn set_drift_ppm(&mut self, ppm: f64) {
        self.set_drift_ppm_capped(ppm, MAX_STEADY_DRIFT_PPM);
    }

    /// 按显式上限设置漂移补偿（上限被钳位至 ±1000 ppm），供轻度积压追赶时使用更快但仍平滑的比率。
    pub fn set_drift_ppm_capped(&mut self, ppm: f64, max_abs_ppm: f64) {
        let limit = max_abs_ppm.clamp(0.0, MAX_CATCHUP_DRIFT_PPM);
        self.drift_ppm = if ppm.is_finite() {
            ppm.clamp(-limit, limit)
        } else {
            0.0
        };
    }

    /// 计算当前生效的源帧步长：正值 ppm 加速播放 -> 步长变大 -> 每输入帧产出更少目标帧，从而消耗积压。
    fn effective_step(&self) -> f64 {
        self.nominal_step * (1.0 + self.drift_ppm * 1e-6)
    }

    /// 当设备采样率或声道数在热重绑后发生变化时原地更新配置并重置历史状态；格式未变时保留连续相位。
    pub fn ensure_format(
        &mut self,
        src_rate: u32,
        src_channels: usize,
        dst_rate: u32,
        dst_channels: usize,
    ) {
        if self.src_rate != src_rate
            || self.src_channels != src_channels
            || self.dst_rate != dst_rate
            || self.dst_channels != dst_channels
        {
            *self = Self::new(src_rate, src_channels, dst_rate, dst_channels);
        }
    }

    /// 清空历史末尾样本与相位累加器（用于流中断重连或显式 flush），保留已收敛的漂移补偿设置。
    pub fn reset(&mut self) {
        self.local_pos = 0.0;
        self.prev_frame.fill(0.0);
        self.has_prev = false;
    }

    /// 处理一批交错 `f32` 输入样本，将重采样与混音结果写入 `out`（先清空 `out`），并更新跨块连续状态。
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty()
            || self.src_channels == 0
            || self.dst_channels == 0
            || self.src_rate == 0
            || self.dst_rate == 0
        {
            return;
        }
        let src_frames = input.len() / self.src_channels;
        if src_frames == 0 {
            return;
        }

        let step = self.effective_step();
        let drift_active = self.drift_ppm != 0.0;

        // 同采样率且无漂移补偿快路径：无需插值，零相位损耗直通或纯声道混音。
        // 一旦启用漂移补偿（即使 src_rate == dst_rate == 48kHz），也必须走浮点插值路径以平滑增删亚样本相位。
        if self.src_rate == self.dst_rate && !drift_active {
            if self.src_channels == self.dst_channels {
                out.extend_from_slice(&input[..src_frames * self.src_channels]);
            } else {
                out.reserve(src_frames * self.dst_channels);
                for frame_idx in 0..src_frames {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            frame_idx,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                }
            }
            let last = src_frames - 1;
            for ch in 0..self.dst_channels {
                self.prev_frame[ch] =
                    remix_channel_sample(input, last, self.src_channels, self.dst_channels, ch);
            }
            self.local_pos = 0.0;
            self.has_prev = true;
            return;
        }

        let estimated_out_frames = ((src_frames as f64 / step).ceil() as usize).saturating_add(2);
        out.reserve(estimated_out_frames * self.dst_channels);

        if !self.has_prev {
            self.local_pos = 0.0;
        }

        let max_valid_pos = (src_frames - 1) as f64;
        let mut pos = self.local_pos;

        while pos <= max_valid_pos {
            if pos < 0.0 {
                // 跨回调边界插值：左端点为上一块末帧 `prev_frame`（坐标 -1.0），右端点为本块第 0 帧（坐标 0.0）。
                let frac = (pos + 1.0).clamp(0.0, 1.0) as f32;
                for ch in 0..self.dst_channels {
                    let s0 = self.prev_frame[ch];
                    let s1 =
                        remix_channel_sample(input, 0, self.src_channels, self.dst_channels, ch);
                    out.push(s0 + (s1 - s0) * frac);
                }
            } else {
                let idx0 = pos.floor() as usize;
                if idx0 >= src_frames - 1 {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            src_frames - 1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                } else {
                    let idx1 = idx0 + 1;
                    let frac = (pos - (idx0 as f64)) as f32;
                    for ch in 0..self.dst_channels {
                        let s0 = remix_channel_sample(
                            input,
                            idx0,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        let s1 = remix_channel_sample(
                            input,
                            idx1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        out.push(s0 + (s1 - s0) * frac);
                    }
                }
            }
            pos += step;
        }

        // 记录本块末帧并平移局部坐标至下一块坐标系（`pos - src_frames` 落在 `(-1.0, step)`）。
        let last_frame = src_frames - 1;
        for ch in 0..self.dst_channels {
            self.prev_frame[ch] =
                remix_channel_sample(input, last_frame, self.src_channels, self.dst_channels, ch);
        }
        self.local_pos = pos - (src_frames as f64);
        self.has_prev = true;
    }
}

/// 单次完整缓冲区的重采样与声道混音辅助函数（供离线帧转换与单块兼容测试调用；流式回调请使用 `StatefulResampler`）。
///
/// 约束说明：使用精确浮点比率并在首尾边界保持定长比例，保证单块 10ms `44.1kHz -> 48kHz` 转换产出精确 `480` 帧。
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }
    if src_rate == dst_rate && src_channels == dst_channels {
        out.extend_from_slice(&input[..src_frames * src_channels]);
        return;
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    out.reserve(dst_frames * dst_channels);
    let step = f64::from(src_rate) / f64::from(dst_rate);

    for df in 0..dst_frames {
        let pos = (df as f64) * step;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - (idx0 as f64)).clamp(0.0, 1.0) as f32;

        for ch in 0..dst_channels {
            let s0 = remix_channel_sample(input, idx0, src_channels, dst_channels, ch);
            let s1 = remix_channel_sample(input, idx1, src_channels, dst_channels, ch);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

use std::f32::consts::FRAC_1_SQRT_2;

/// 按源声道与目标声道拓扑提取或混音单个样本（符合 ITU-R BS.775 环绕声标准矩阵）：
/// - `5.1 (6ch)` / `7.1 (8ch)` / `4.0` 下混至双声道：保留前置左右主声道，并将中置 `FC`（`-3 dB`）与
///   后/侧环绕 `BL/BR/SL/SR`（`-3 dB`）混入对应声道（跳过 `LFE` 防止次低频相消），根治 5.1/7.1 电影人声丢失；
/// - 单/双声道上混至 `5.1 (6ch)` / `7.1 (8ch)` 播放端点：仅驱动前置 `FL (ch0)` 与 `FR (ch1)`，
///   其余 `FC / LFE / 环绕` 严格置 `0.0`，杜绝左声道串入低音炮轰头与声像偏斜；
/// - 多声道下混至单声道（Opus 麦克风 / AEC3 参考）：融合全部有效声道求均值，杜绝单边麦或中置人声哑音。
#[inline]
pub(crate) fn remix_channel_sample(
    input: &[f32],
    frame: usize,
    src_channels: usize,
    dst_channels: usize,
    dst_ch: usize,
) -> f32 {
    let base = frame * src_channels;
    if dst_channels == 1 {
        return downmix_frame_to_mono(&input[base..base + src_channels]);
    }
    if dst_channels == 2 {
        let (left, right) = downmix_or_upmix_frame_to_stereo(&input[base..base + src_channels]);
        return if dst_ch == 0 { left } else { right };
    }
    // 目标为多声道（4ch / 5.1 6ch / 7.1 8ch 等）：
    if src_channels == dst_channels {
        return input[base + dst_ch];
    }
    if src_channels <= 2 {
        return match dst_ch {
            0 => input[base],
            1 => {
                if src_channels == 2 {
                    input[base + 1]
                } else {
                    input[base]
                }
            }
            _ => 0.0,
        };
    }
    if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        0.0
    }
}

/// 将单帧任意声道切片按 ITU-R BS.775 规范转换为立体声 `(L, R)` 并做防削波限幅。
#[inline]
fn downmix_or_upmix_frame_to_stereo(frame_samples: &[f32]) -> (f32, f32) {
    match frame_samples.len() {
        0 => (0.0, 0.0),
        1 => (frame_samples[0], frame_samples[0]),
        2 => (frame_samples[0], frame_samples[1]),
        3 => {
            // 3.0: [FL, FR, FC]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c).clamp(-1.0, 1.0),
                (frame_samples[1] + c).clamp(-1.0, 1.0),
            )
        }
        4 => {
            // 4.0 Quad: [FL, FR, BL, BR]
            (
                (frame_samples[0] + frame_samples[2] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        5 => {
            // 5.0: [FL, FR, FC, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        6 => {
            // 5.1 Surround (WAVEFORMATEXTENSIBLE): [FL, FR, FC, LFE, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        7 => {
            // 6.1 Surround: [FL, FR, FC, LFE, BC, SL, SR]
            let mid = (frame_samples[2] + frame_samples[4] * FRAC_1_SQRT_2) * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + mid + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + mid + frame_samples[6] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        _ => {
            // 7.1 Surround 及更高阶: [FL, FR, FC, LFE, BL, BR, SL, SR, ...]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            let l = frame_samples[0] + c + (frame_samples[4] + frame_samples[6]) * FRAC_1_SQRT_2;
            let r = frame_samples[1] + c + (frame_samples[5] + frame_samples[7]) * FRAC_1_SQRT_2;
            (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
        }
    }
}

/// 将单帧任意声道切片下混为单声道样本（保留立体声与 5.1/7.1 中置及环绕声能量）。
#[inline]
pub(crate) fn downmix_frame_to_mono(frame_samples: &[f32]) -> f32 {
    match frame_samples.len() {
        0 => 0.0,
        1 => frame_samples[0],
        2 => 0.5 * (frame_samples[0] + frame_samples[1]),
        _ => {
            let (l, r) = downmix_or_upmix_frame_to_stereo(frame_samples);
            (0.5 * (l + r)).clamp(-1.0, 1.0)
        }
    }
}
