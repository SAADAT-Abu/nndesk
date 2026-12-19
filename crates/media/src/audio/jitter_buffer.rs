//! 自适应音频抗抖动缓冲（`AdaptiveJitterBuffer`）与 5ms 线性交叉淡入淡出防爆音引擎（Declick）：
//! 1. 基于 `seq` 展开序号的轻量有序重排窗口，吸收 QUIC Datagram 乱序到达与重复包；
//! 2. 真正基于到达抖动的自适应播放延迟（RFC 3550 EWMA 抖动 + 到达延迟峰值 + 硬件回调量子余量）：
//!    初始 40ms、下限 `20ms + callback_margin`、上限 150ms；抖动突增/迟到/欠载时立即扩张，持续稳定后缓慢收缩；
//! 3. 包播放截止时间锚定在发送端采样/序号时间轴上：**绝不在数据包真正播放截止时间之前合成 PLC 并推进期望序号**，
//!    从根因上消除 30ms 突发到达 + 512/1024 帧声卡回调下把稍晚到达的有效包误判为迟到而丢弃的问题；
//! 4. 仅在截止时间到达仍缺包时才执行有界连续 PLC（`MAX_CONSECUTIVE_PLC`），持续断流后 5ms 平滑淡出至静音，
//!    恢复到达时 5ms 平滑淡入，全程无硬阶跃爆音；
//! 5. 超限积压仅在超过自适应上限 `max(target + 60ms, 120ms)` 时触发交叉淡化裁剪，且使用预分配 scratch
//!    精确裁掉目标帧数（无每次裁剪堆分配、无额外 fade 窗口过裁）。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

use super::monotonic_now_us;
use nndesk_application::AppError;

/// 默认起播预缓冲/最小延迟基准（20 ms）。
pub const DEFAULT_PREBUFFER_MS: usize = 20;
/// 默认最高允许缓冲水位（60 ms，保留兼容常量；实际自适应上限由 `upper_trim_frames` 动态计算）。
pub const DEFAULT_MAX_BUFFER_MS: usize = 60;
/// 默认超限裁剪回落目标水位（35 ms，保留兼容常量；自适应实现回落到动态 target delay）。
pub const DEFAULT_TRIM_TARGET_MS: usize = 35;
/// 自适应初始目标延迟（40 ms，覆盖 30ms 突发到达与声卡回调抖动）。
pub const DEFAULT_INITIAL_TARGET_MS: usize = 40;
/// 自适应最大目标延迟（150 ms）。
pub const DEFAULT_MAX_TARGET_MS: usize = 150;
/// 自适应最小目标延迟基准（20 ms，再叠加硬件回调量子余量）。
pub const DEFAULT_MIN_TARGET_MS: usize = 20;
/// 强制防爆音线性交叉淡入淡出窗口时长（5 ms = 48kHz 下严格 240 samples/ch）。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 乱序重排窗口最大包数上限。
const MAX_REORDER_WINDOW_PACKETS: usize = 64;
/// 突发空窗期最多连续生成的 PLC 帧数（3 × 10ms = 30ms），随后平滑淡出归零等待新预缓冲。
pub const MAX_CONSECUTIVE_PLC: usize = 3;
/// 序号跳变重锚定阈值：若发送端重绑重置序号导致偏移超过该窗口，需经确认后重锚定而非死锁丢包。
const SEQ_RESET_THRESHOLD: i32 = 120;
/// 持续无新包超过该时长（300ms）后的首个序号外跳变包可直接视为流重启，无需等待第二包确认。
const RESTART_GAP_US: u64 = 300_000;
/// 自适应收缩所需的持续稳定时长（500ms）。
const STABLE_SHRINK_US: u64 = 500_000;
/// 自适应收缩最小间隔（200ms）与单次收缩步长（1ms）。
const SHRINK_INTERVAL_US: u64 = 200_000;
/// 超限裁剪上限相对目标延迟的额外余量（60ms）。
const TRIM_HEADROOM_MS: usize = 60;
/// 超限裁剪绝对下限（120ms），避免小目标延迟下频繁裁剪。
const TRIM_FLOOR_MS: usize = 120;

/// 供 `AdaptiveJitterBuffer` 驱动的音频帧解码策略接口（支持真 Opus FEC/PLC 及测试解码器）。
pub trait JitterPacketDecoder {
    /// 在修改序号、到达锚点或播放时间轴之前，校验线缆 `frame_ms` 与载荷实际时长是否一致。
    /// 测试用裸 PCM 解码器可保留默认实现；真 Opus 解码器必须检查 TOC。
    fn validate_packet_duration(&self, _payload: &[u8], _frame_ms: u8) -> Result<(), AppError> {
        Ok(())
    }

    /// 解码正常到达的一包载荷，将交错 `f32` 样本（采样率与声道由解码器固定）写入 `out`。
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;

    /// 尝试使用紧邻下一包（`seq + 1`）携带的带内 FEC 信息恢复当前丢失包；
    /// 成功恢复时写入 `out` 并返回 `Ok(true)`，不支持或无真实 FEC 数据返回 `Ok(false)`。
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;

    /// 调用解码器原生丢包隐藏（PLC）合成 `frame_samples_per_ch` 帧平滑过渡波形写入 `out`。
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;

    /// 重置解码器历史状态；当确认流重启/序号重置时调用，避免旧流状态串入新流。
    fn reset(&mut self) {}
}

/// 抖动缓冲内部等待重排的未解码数据包。
#[derive(Clone, Debug)]
struct QueuedPacket {
    frame_ms: u8,
    payload: Vec<u8>,
}

/// 待确认的流重启候选包：单包序号大幅回跳可能是极迟到旧包，需连续下一序号确认才真正重置流状态。
#[derive(Clone, Debug)]
struct RestartProbe {
    raw_seq: u32,
    frame_ms: u8,
    payload: Vec<u8>,
    arrival_us: u64,
    /// 没有 generation 时，只有大幅序号跳变才允许旧式双包确认；短回跳必须等待显式 generation。
    allow_legacy_confirmation: bool,
}

/// 抖动缓冲运行统计指标（供诊断日志与确定性单元测试断言）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterBufferStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    /// 真实通过带内 LBRR FEC 恢复的帧数（CELT-only 的 PLC 回退绝不计入）。
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub underrun_events: u64,
    pub overrun_trim_events: u64,
    /// 确认发生的发送端流序号重置次数。
    pub sequence_resets: u64,
    /// 持续欠载进入平滑淡出静音状态的次数。
    pub sustained_underrun_events: u64,
    /// 收到但解码失败的畸形音频包数量（已由 PLC 兜底恢复，不中断流）。
    pub decode_errors: u64,
}

/// 自适应抗抖动缓冲与 5ms 交叉淡入淡出防爆音器。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    min_target_frames: usize,
    initial_target_frames: usize,
    max_target_frames: usize,
    target_frames: usize,
    fade_frames: usize,
    callback_quantum_frames: usize,
    default_frame_samples_per_ch: usize,
    frame_duration_us: u64,
    reorder_map: BTreeMap<i64, QueuedPacket>,
    pcm_queue: VecDeque<f32>,
    anchor_raw_seq: Option<u32>,
    generation: Option<u64>,
    anchor_unwrapped: i64,
    stream_anchor_seq: i64,
    anchor_arrival_us: u64,
    anchor_playout_us: u64,
    expected_seq: Option<i64>,
    restart_probe: Option<RestartProbe>,
    playing: bool,
    in_sustained_underrun: bool,
    consecutive_plc: usize,
    /// 每个声道最近一次输出的线性样本值（未乘外部音量），用于欠载/恢复 5ms 平滑斜坡。
    last_output_frame: Vec<f32>,
    /// 欠载衰减起点与当前已执行的衰减帧数（`fade_frames` 表示已衰减至 `0.0`）。
    underrun_fade_start: Vec<f32>,
    underrun_fade_pos: usize,
    /// 起播/恢复交叉淡入起点与已执行帧数（`< fade_frames` 时处于 5ms 交叉淡入期）。
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    decode_scratch: Vec<f32>,
    trim_scratch: Vec<f32>,
    fec_payload_scratch: Vec<u8>,
    /// RFC 3550 EWMA 到达抖动（微秒）与最近一次到达时间/序号。
    jitter_us: f64,
    last_jitter_arrival_us: Option<u64>,
    last_jitter_seq: Option<i64>,
    /// 相对发送端序号时间轴的最小到达传输时间与峰值超额延迟（微秒）。
    min_transit_us: i64,
    peak_transit_us: f64,
    last_packet_arrival_us: u64,
    last_instability_us: u64,
    last_shrink_us: u64,
    /// 旧版拉取式 `pop_samples` 使用的虚拟播放时钟（按已弹出帧数推进）。
    legacy_now_us: Option<u64>,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// 创建默认自适应抗抖动缓冲（初始目标 40ms / 下限 20ms+callback_margin / 上限 150ms / 5ms Declick）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::build(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_INITIAL_TARGET_MS,
            DEFAULT_MAX_TARGET_MS,
        )
    }

    /// 按自定义水位毫秒数创建抗抖动缓冲（兼容旧调用：prebuffer 作为最小延迟基准，max_buffer 作为目标上限）。
    pub fn with_watermarks(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        max_buffer_ms: usize,
        _trim_target_ms: usize,
    ) -> Self {
        let initial_ms = DEFAULT_INITIAL_TARGET_MS.max(prebuffer_ms);
        let max_ms = max_buffer_ms.max(initial_ms);
        Self::build(sample_rate, channels, prebuffer_ms, initial_ms, max_ms)
    }

    /// 内部构造器：统一初始化自适应目标延迟、预分配缓冲与 5ms Declick 状态。
    fn build(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        initial_ms: usize,
        max_ms: usize,
    ) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        let ch = channels.max(1);
        let fade_frames = ((sr * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let prebuffer_frames = ((sr * prebuffer_ms) / 1000).max(fade_frames);
        let min_target_frames = prebuffer_frames.max((sr * DEFAULT_MIN_TARGET_MS) / 1000);
        let initial_target_frames = ((sr * initial_ms) / 1000).max(min_target_frames);
        let max_target_frames = ((sr * max_ms) / 1000).max(initial_target_frames);
        let default_frame_samples_per_ch = (sr * 10) / 1000;
        let capacity_frames = max_target_frames + (sr * TRIM_FLOOR_MS) / 1000 + fade_frames * 4;
        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            min_target_frames,
            initial_target_frames,
            max_target_frames,
            target_frames: initial_target_frames,
            fade_frames,
            callback_quantum_frames: 0,
            default_frame_samples_per_ch,
            frame_duration_us: 10_000,
            reorder_map: BTreeMap::new(),
            pcm_queue: VecDeque::with_capacity(capacity_frames * ch),
            anchor_raw_seq: None,
            generation: None,
            anchor_unwrapped: 0,
            stream_anchor_seq: 0,
            anchor_arrival_us: 0,
            anchor_playout_us: 0,
            expected_seq: None,
            restart_probe: None,
            playing: false,
            in_sustained_underrun: false,
            consecutive_plc: 0,
            last_output_frame: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_pos: fade_frames,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            decode_scratch: Vec::with_capacity(default_frame_samples_per_ch * ch * 2),
            trim_scratch: vec![0.0; fade_frames * ch],
            fec_payload_scratch: Vec::with_capacity(256),
            jitter_us: 0.0,
            last_jitter_arrival_us: None,
            last_jitter_seq: None,
            min_transit_us: i64::MAX,
            peak_transit_us: 0.0,
            last_packet_arrival_us: 0,
            last_instability_us: 0,
            last_shrink_us: 0,
            legacy_now_us: None,
            stats: JitterBufferStats::default(),
        }
    }

    /// 返回当前累计统计快照。
    pub const fn stats(&self) -> JitterBufferStats {
        self.stats
    }

    /// 返回 5ms Declick 窗口对应的每声道帧数（48kHz 下为 `240`）。
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 返回当前已解码 PCM 队列中缓存的每声道帧数。
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm_queue.len() / self.channels
    }

    /// 返回重排窗口待解码包与已解码 PCM 的总缓存帧数（不含下游 SPSC 环形）。
    pub fn total_queued_frames(&self) -> usize {
        self.total_available_frames()
    }

    /// 返回当前自适应目标延迟（每声道帧数）。
    pub const fn target_delay_frames(&self) -> usize {
        self.target_frames
    }

    /// 返回当前自适应目标延迟（毫秒）。
    pub fn target_delay_ms(&self) -> f32 {
        (self.target_frames as f64 * 1000.0 / f64::from(self.sample_rate)) as f32
    }

    /// 返回当前估计的到达抖动（毫秒）。
    pub fn jitter_ms(&self) -> f32 {
        (self.jitter_us / 1000.0) as f32
    }

    /// 返回当前硬件回调量子余量（48kHz 每声道帧数）。
    pub const fn callback_quantum_frames(&self) -> usize {
        self.callback_quantum_frames
    }

    /// 返回自适应超限裁剪上限（帧数）：`max(target + 60ms, 120ms)`。
    pub fn upper_trim_frames(&self) -> usize {
        let sr = self.sample_rate as usize;
        (self.target_frames + (sr * TRIM_HEADROOM_MS) / 1000)
            .max((sr * TRIM_FLOOR_MS) / 1000)
            .max(self.target_frames + self.fade_frames * 2)
    }

    /// 更新硬件输出回调量子对应的余量（48kHz 每声道帧数），并同步抬高最小/初始目标延迟。
    ///
    /// 设计原因：512/1024 帧 CoreAudio/CPAL 回调的块大小大于 10ms 音频帧，必须把回调块时长计入
    /// 最小目标延迟，否则回调跨包边界时会在下一包到达前误触发 PLC。
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.callback_quantum_frames = frames_48k;
        let sr = self.sample_rate as usize;
        self.min_target_frames = self
            .prebuffer_frames
            .max((sr * DEFAULT_MIN_TARGET_MS) / 1000 + frames_48k);
        self.initial_target_frames =
            ((sr * DEFAULT_INITIAL_TARGET_MS) / 1000).max(self.min_target_frames);
        self.max_target_frames = self
            .max_target_frames
            .max(self.initial_target_frames)
            .max(self.min_target_frames);
        self.target_frames = self
            .target_frames
            .clamp(self.min_target_frames, self.max_target_frames);
        self.recompute_anchor_playout();
    }

    /// 返回当前是否已进入播放态。
    pub const fn is_playing(&self) -> bool {
        self.playing
    }

    /// 返回当前是否处于持续欠载淡出/静音等待恢复状态。
    pub const fn is_in_sustained_underrun(&self) -> bool {
        self.in_sustained_underrun
    }

    /// 推入一包到达的网络音频帧（使用进程单调时钟作为到达时间）。
    pub fn push_packet<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        let now_us = monotonic_now_us();
        self.push_packet_at(seq, frame_ms, payload, now_us, decoder)
    }

    /// 推入一包带显式到达时间戳（微秒）的网络音频帧；用于确定性时序测试与实时工作线程。
    pub fn push_packet_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, None, decoder)
    }

    /// 推入带明确 stream generation 的包。generation 变化是权威重启边界，
    /// 可区分真正的 `100 -> 1` 短重启与健康流中的连续迟到旧包。
    pub fn push_packet_with_generation_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, Some(generation), decoder)
    }

    fn push_packet_internal<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: Option<u64>,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if payload.is_empty() {
            return Ok(());
        }
        self.stats.received_packets += 1;
        // 解码器最大支持 20ms/包；拒绝 0 或超长 frame_ms，避免畸形 Datagram
        // 把 PLC/暂存缓冲撑到非法尺寸或破坏发送端时间轴。
        if frame_ms == 0 || frame_ms > 20 {
            self.stats.decode_errors += 1;
            return Ok(());
        }
        if decoder.validate_packet_duration(payload, frame_ms).is_err() {
            // 元数据与 TOC 不一致的包在 begin_stream/序号展开之前拒绝，绝不能污染时间轴。
            self.stats.decode_errors += 1;
            return Ok(());
        }

        if let Some(next_generation) = generation {
            let generation_changed = self.generation != Some(next_generation);
            if generation_changed && self.anchor_raw_seq.is_some() {
                // Explicit generation 是唯一能无歧义区分短重启与迟到旧包的身份边界。
                self.generation = Some(next_generation);
                self.begin_stream(seq, now_us, decoder, true);
                self.enqueue_packet_internal(i64::from(seq), frame_ms, payload, now_us, decoder)?;
                return Ok(());
            }
            self.generation = Some(next_generation);
        }

        // 1. 先处理待确认的流重启候选：仅当连续下一序号到达时才确认重启，单包极迟到旧包绝不重置健康流。
        if self.restart_probe.is_some() {
            let is_continuation = self
                .restart_probe
                .as_ref()
                .is_some_and(|p| seq == p.raw_seq.wrapping_add(1));
            if is_continuation && self.anchor_raw_seq.is_some() {
                let probe = self
                    .restart_probe
                    .take()
                    .expect("restart probe checked above");
                if !probe.allow_legacy_confirmation {
                    // 短回跳没有 generation 时无法与连续迟到旧包区分：宁可丢弃候选，
                    // 也绝不能把健康流误重置。
                    self.stats.late_dropped_packets += 2;
                    return Ok(());
                }
                self.begin_stream(probe.raw_seq, probe.arrival_us, decoder, true);
                self.enqueue_packet_internal(
                    i64::from(probe.raw_seq),
                    probe.frame_ms,
                    &probe.payload,
                    probe.arrival_us,
                    decoder,
                )?;
                // 当前包继续走下方常规展开路径（此时与新锚点连续）。
            } else if let Some(prev_raw) = self.anchor_raw_seq {
                let delta = seq.wrapping_sub(prev_raw) as i32;
                if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
                    // 健康流收到正常序号包：丢弃此前的迟到候选。
                    self.restart_probe = None;
                    self.stats.late_dropped_packets += 1;
                }
            }
        }

        // 2. 首包初始化新流锚点。
        if self.anchor_raw_seq.is_none() {
            self.begin_stream(seq, now_us, decoder, false);
            self.enqueue_packet_internal(i64::from(seq), frame_ms, payload, now_us, decoder)?;
            return Ok(());
        }

        // 短回跳（例如 100 -> 1）先进入不可确认候选，绝不直接按普通乱序包处理；
        // 只有显式 generation 或后续大跳/长空窗路径才能确认重启。
        let short_delta = seq.wrapping_sub(self.anchor_raw_seq.unwrap_or(seq)) as i32;
        let short_candidate = self.anchor_unwrapped + i64::from(short_delta);
        let short_expected = self.expected_seq.unwrap_or(self.anchor_unwrapped);
        if short_delta < 0
            && (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&short_delta)
            && short_candidate < short_expected - MAX_REORDER_WINDOW_PACKETS as i64
        {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            self.restart_probe = Some(RestartProbe {
                raw_seq: seq,
                frame_ms,
                payload: payload.to_vec(),
                arrival_us: now_us,
                allow_legacy_confirmation: false,
            });
            return Ok(());
        }

        // 3. 序号展开与流重启/迟到判定。
        let prev_raw = self.anchor_raw_seq.unwrap_or(seq);
        let delta = seq.wrapping_sub(prev_raw) as i32;
        let unwrapped = if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            let candidate = self.anchor_unwrapped + i64::from(delta);
            if delta > 0 {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = candidate;
            }
            candidate
        } else {
            let candidate = self.anchor_unwrapped + i64::from(delta);
            let expected = self.expected_seq.unwrap_or(self.anchor_unwrapped);
            if candidate < expected - MAX_REORDER_WINDOW_PACKETS as i64 {
                // 序号大幅回退：可能是极迟到旧包，也可能是发送端重启到较小起始序号。
                if now_us.saturating_sub(self.last_packet_arrival_us) >= RESTART_GAP_US {
                    if self.restart_probe.take().is_some() {
                        self.stats.late_dropped_packets += 1;
                    }
                    self.begin_stream(seq, now_us, decoder, true);
                    self.enqueue_packet_internal(
                        i64::from(seq),
                        frame_ms,
                        payload,
                        now_us,
                        decoder,
                    )?;
                    return Ok(());
                }
                if self.restart_probe.is_some() {
                    self.restart_probe = None;
                    self.stats.late_dropped_packets += 1;
                }
                self.restart_probe = Some(RestartProbe {
                    raw_seq: seq,
                    frame_ms,
                    payload: payload.to_vec(),
                    arrival_us: now_us,
                    allow_legacy_confirmation: true,
                });
                return Ok(());
            }
            // 序号大幅前跳（长丢包/断流后恢复）：接受为未来包，不重置流状态。
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            if delta > 0 {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = candidate;
            }
            candidate
        };

        // 4. 已经播放/隐藏过的序号（极迟到旧包）直接丢弃，并轻微抬高抖动目标防再犯；
        //    但起播预缓冲期（尚未解码/播放任何帧）允许更早序号的乱序首包回填并修正起播锚点。
        if let Some(exp) = self.expected_seq
            && unwrapped < exp
        {
            if !self.playing
                && self.buffered_pcm_frames() == 0
                && exp - unwrapped <= MAX_REORDER_WINDOW_PACKETS as i64
            {
                self.expected_seq = Some(unwrapped);
                if unwrapped < self.stream_anchor_seq {
                    self.stream_anchor_seq = unwrapped;
                }
            } else {
                self.stats.late_dropped_packets += 1;
                self.note_instability(now_us, 5);
                return Ok(());
            }
        }

        // 5. 持续欠载恢复：接受新包并重置恢复淡入状态；若序号前跳则直接对齐新包。
        if self.in_sustained_underrun {
            if let Some(exp) = self.expected_seq
                && unwrapped > exp
            {
                self.expected_seq = Some(unwrapped);
                self.reorder_map.retain(|&k, _| k >= unwrapped);
            }
            self.in_sustained_underrun = false;
            self.consecutive_plc = 0;
            self.resume_fade_start
                .copy_from_slice(&self.last_output_frame);
            self.resume_fade_pos = 0;
        } else if !self.playing
            && self.pcm_queue.is_empty()
            && self.reorder_map.is_empty()
            && let Some(exp) = self.expected_seq
            && unwrapped > exp
        {
            // 空窗缓冲态下收到序号前跳的首包：直接作为新起播锚点，免除对已流逝静音期的无效等待。
            self.expected_seq = Some(unwrapped);
        }

        self.enqueue_packet_internal(unwrapped, frame_ms, payload, now_us, decoder)
    }

    /// 推入已展开序号的包：更新到达抖动/自适应目标、入重排窗口、满足条件时按序解码并裁剪超限积压。
    fn enqueue_packet_internal<D: JitterPacketDecoder>(
        &mut self,
        unwrapped: i64,
        frame_ms: u8,
        payload: &[u8],
        arrival_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if frame_ms > 0 {
            self.default_frame_samples_per_ch =
                ((self.sample_rate as usize) * usize::from(frame_ms) / 1000).max(1);
            self.frame_duration_us = u64::from(frame_ms) * 1000;
        }
        self.last_packet_arrival_us = arrival_us;
        self.update_jitter_and_target(unwrapped, arrival_us, arrival_us);

        if let Some(exp) = self.expected_seq
            && unwrapped != exp
        {
            self.stats.reordered_packets += 1;
        }
        self.reorder_map
            .entry(unwrapped)
            .or_insert_with(|| QueuedPacket {
                frame_ms: frame_ms.max(1),
                payload: payload.to_vec(),
            });

        // 限制重排窗口内存上限：仅丢弃最远的未来包，绝不在截止时间之前提前消费/推进期望序号。
        while self.reorder_map.len() > MAX_REORDER_WINDOW_PACKETS {
            let Some((&furthest, _)) = self.reorder_map.last_key_value() else {
                break;
            };
            if Some(furthest) == self.expected_seq {
                break;
            }
            self.reorder_map.remove(&furthest);
            self.stats.late_dropped_packets += 1;
        }

        // 仅在已播放或攒满自适应目标预缓冲后才解码出窗，为起播期首包乱序留足重排窗口。
        if self.playing || self.total_available_frames() >= self.target_frames {
            self.drain_in_order_packets(decoder)?;
            self.trim_overrun_with_crossfade();
        }
        Ok(())
    }

    /// 旧版拉取式弹出交错 `f32` 播放样本填充整个 `dst`（供移动端与同步测试调用）：
    /// 内部使用按弹出帧数推进的虚拟播放时钟，保持与真实时间线一致的截止时间/PLC/淡出语义。
    pub fn pop_samples<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if dst.is_empty() {
            return Ok(());
        }
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if requested_frames == 0 {
            dst.fill(0.0);
            return Ok(());
        }
        let start_now = self.legacy_now_us.unwrap_or(self.anchor_playout_us);
        let mut produced = 0usize;
        while produced < requested_frames {
            let now_us = start_now.saturating_add(
                (produced as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
            );
            let slice = &mut dst[produced * ch..];
            let written = self.pop_available_at(slice, now_us, decoder)?;
            if written == 0 {
                break;
            }
            produced += written;
        }
        if produced < requested_frames {
            for sample in &mut dst[produced * ch..] {
                *sample = 0.0;
            }
        }
        // 硬件回调期间即使本次没有可播放样本，真实时间也已流逝；虚拟时钟必须按
        // 整个请求帧数推进，否则欠载时 now_us 永远停留在同一截止时间前，PLC/恢复会永久卡死。
        self.legacy_now_us = Some(start_now.saturating_add(
            (requested_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
        ));
        Ok(())
    }

    /// 从抖动缓冲弹出当前可立即播放的样本（使用进程单调时钟作为播放时间）。
    pub fn pop_available<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        let now_us = monotonic_now_us();
        self.pop_available_at(dst, now_us, decoder)
    }

    /// 在显式播放时间 `now_us` 下弹出可播放的样本，返回实际写入的每声道帧数。
    ///
    /// 核心不变量：
    /// - 仅在 `now_us >= anchor_playout_us` 且攒够目标预缓冲后起播；
    /// - 若下一期望包尚未到达且 `now_us < deadline(expected)`，立即停止返回（等待），绝不提前生成 PLC 或推进序号；
    /// - 仅当 `now_us >= deadline(expected)` 才执行有界 FEC/PLC，超过 `MAX_CONSECUTIVE_PLC` 后平滑淡出至静音。
    pub fn pop_available_at<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if requested_frames == 0 {
            dst.fill(0.0);
            return Ok(0);
        }
        let mut produced = 0usize;
        while produced < requested_frames {
            if !self.playing {
                if self.anchor_raw_seq.is_some()
                    && now_us >= self.anchor_playout_us
                    && self.total_available_frames() >= self.target_frames
                {
                    // 预缓冲完成时刻晚于原 anchor 时，旧时间轴尚未实际播放；以本次真实起播时刻
                    // 重新锚定，避免把 worker/relay 排队延迟误算成已流逝的音频而提前 PLC。
                    // anchor_arrival 仅用于 recompute_anchor_playout，调整它可让后续 target 变更保留本次 rebase。
                    if now_us > self.anchor_playout_us {
                        let target_us = (self.target_frames as u64).saturating_mul(1_000_000)
                            / u64::from(self.sample_rate);
                        self.anchor_arrival_us = now_us.saturating_sub(target_us);
                        self.recompute_anchor_playout();
                    }
                    if self.pcm_queue.is_empty() {
                        self.drain_in_order_packets(decoder)?;
                    }
                    // 起播期若首个期望包已丢失：截止时间到达后执行有界 PLC；
                    // 连续丢失达到上限时跳到重排窗口中最早的有效包，避免永久等待首包。
                    loop {
                        if self.buffered_pcm_frames() > 0 {
                            break;
                        }
                        let Some(exp) = self.expected_seq else {
                            break;
                        };
                        if now_us < self.packet_deadline_us(exp) {
                            break;
                        }
                        if self.consecutive_plc < MAX_CONSECUTIVE_PLC {
                            self.conceal_or_advance_one(decoder, now_us)?;
                        } else if let Some((&next, _)) = self.reorder_map.first_key_value() {
                            self.expected_seq = Some(next);
                            self.consecutive_plc = 0;
                            self.drain_in_order_packets(decoder)?;
                        } else {
                            break;
                        }
                    }
                    if self.buffered_pcm_frames() == 0 {
                        break;
                    }
                    self.playing = true;
                    self.in_sustained_underrun = false;
                    self.consecutive_plc = 0;
                    self.resume_fade_start
                        .copy_from_slice(&self.last_output_frame);
                    self.resume_fade_pos = 0;
                } else {
                    break;
                }
            }

            if self.pcm_queue.len() < ch {
                self.drain_in_order_packets(decoder)?;
            }
            if self.pcm_queue.len() >= ch {
                while produced < requested_frames && self.pcm_queue.len() >= ch {
                    let base = produced * ch;
                    let fade_in_alpha = if self.resume_fade_pos < self.fade_frames {
                        let alpha = (self.resume_fade_pos + 1) as f32 / (self.fade_frames as f32);
                        self.resume_fade_pos += 1;
                        Some(alpha)
                    } else {
                        None
                    };
                    for c in 0..ch {
                        let raw = self.pcm_queue.pop_front().unwrap_or(0.0);
                        let smoothed = match fade_in_alpha {
                            Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                            None => raw,
                        };
                        dst[base + c] = smoothed;
                        self.last_output_frame[c] = smoothed;
                    }
                    produced += 1;
                }
                continue;
            }

            // 已解码 PCM 队列耗尽。
            if self.in_sustained_underrun {
                if self.underrun_fade_pos < self.fade_frames {
                    self.underrun_fade_pos += 1;
                    let gain = 1.0 - (self.underrun_fade_pos as f32 / self.fade_frames as f32);
                    let base = produced * ch;
                    for c in 0..ch {
                        let value = self.underrun_fade_start[c] * gain;
                        dst[base + c] = value;
                        self.last_output_frame[c] = value;
                    }
                    produced += 1;
                    continue;
                }
                break;
            }

            let Some(exp) = self.expected_seq else {
                break;
            };
            let deadline_us = self.packet_deadline_us(exp);
            if now_us < deadline_us {
                // 包尚未到播放截止时间：等待而不是提前合成 PLC/推进 expected_seq。
                break;
            }
            if self.consecutive_plc >= MAX_CONSECUTIVE_PLC {
                self.enter_sustained_underrun(now_us);
                continue;
            }
            self.conceal_or_advance_one(decoder, now_us)?;
            if self.pcm_queue.len() < ch {
                break;
            }
        }

        if produced * ch < dst.len() {
            for sample in &mut dst[produced * ch..] {
                *sample = 0.0;
            }
        }
        Ok(produced)
    }

    /// 重置/初始化一条流的时间轴与全部缓冲状态（确认重启时同时重置解码器历史）。
    fn begin_stream<D: JitterPacketDecoder>(
        &mut self,
        raw_seq: u32,
        arrival_us: u64,
        decoder: &mut D,
        is_restart: bool,
    ) {
        if is_restart {
            self.stats.sequence_resets += 1;
            decoder.reset();
            // 流重启彻底清零上一流的最后输出电平，避免淡入起点携带旧流音频样本。
            self.last_output_frame.fill(0.0);
        }
        let unwrapped = i64::from(raw_seq);
        self.anchor_raw_seq = Some(raw_seq);
        self.anchor_unwrapped = unwrapped;
        self.stream_anchor_seq = unwrapped;
        self.anchor_arrival_us = arrival_us;
        self.expected_seq = Some(unwrapped);
        self.target_frames = self.initial_target_frames;
        self.recompute_anchor_playout();
        self.reorder_map.clear();
        self.pcm_queue.clear();
        self.restart_probe = None;
        self.playing = false;
        self.in_sustained_underrun = false;
        self.consecutive_plc = 0;
        self.jitter_us = 0.0;
        self.last_jitter_arrival_us = None;
        self.last_jitter_seq = None;
        self.min_transit_us = i64::MAX;
        self.peak_transit_us = 0.0;
        self.last_packet_arrival_us = arrival_us;
        self.last_instability_us = arrival_us;
        self.last_shrink_us = arrival_us;
        self.legacy_now_us = None;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = self.fade_frames;
        self.resume_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.resume_fade_pos = self.fade_frames;
        self.default_frame_samples_per_ch = (self.sample_rate as usize * 10) / 1000;
        self.frame_duration_us = 10_000;
    }

    /// 依据当前目标延迟重新计算流锚点的起播时间（`anchor_arrival + target_delay`）。
    fn recompute_anchor_playout(&mut self) {
        if self.anchor_raw_seq.is_some() {
            let target_us =
                (self.target_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate);
            self.anchor_playout_us = self.anchor_arrival_us.saturating_add(target_us);
        }
    }

    /// 计算指定发送序号的播放截止时间：`anchor_playout_us + (seq - anchor_seq) * frame_duration_us`。
    fn packet_deadline_us(&self, seq: i64) -> u64 {
        let delta = seq.saturating_sub(self.stream_anchor_seq).max(0) as u64;
        self.anchor_playout_us
            .saturating_add(delta.saturating_mul(self.frame_duration_us))
    }

    /// 更新 RFC 3550 EWMA 到达抖动、到达延迟峰值与自适应目标延迟。
    ///
    /// 扩张即时生效（抖动峰值/迟到/欠载），收缩仅在持续稳定 500ms 后每 200ms 收缩 1ms，
    /// 避免目标延迟在边界来回震荡导致反复欠载/裁剪。
    fn update_jitter_and_target(&mut self, unwrapped: i64, arrival_us: u64, now_us: u64) {
        let seq_delta = unwrapped.saturating_sub(self.stream_anchor_seq).max(0);
        let sender_offset_us = seq_delta.saturating_mul(self.frame_duration_us as i64);
        let transit_us = (arrival_us as i64).saturating_sub(sender_offset_us);
        if self.min_transit_us == i64::MAX || transit_us < self.min_transit_us {
            self.min_transit_us = transit_us;
        }
        let delay_us = (transit_us - self.min_transit_us).max(0) as f64;
        self.peak_transit_us = (self.peak_transit_us - 1_000.0).max(0.0).max(delay_us);

        if let (Some(prev_arrival), Some(prev_seq)) =
            (self.last_jitter_arrival_us, self.last_jitter_seq)
            && unwrapped > prev_seq
        {
            let arrival_delta_us = arrival_us.saturating_sub(prev_arrival) as f64;
            let sender_delta_us = ((unwrapped - prev_seq) as f64) * (self.frame_duration_us as f64);
            let d = (arrival_delta_us - sender_delta_us).abs();
            self.jitter_us += (d - self.jitter_us) / 16.0;
        }
        if self.last_jitter_seq.is_none_or(|prev| unwrapped > prev) {
            self.last_jitter_seq = Some(unwrapped);
            self.last_jitter_arrival_us = Some(arrival_us);
        }

        let jitter_margin_us = (2.0 * self.jitter_us).max(self.peak_transit_us);
        let margin_frames =
            ((jitter_margin_us * f64::from(self.sample_rate)) / 1_000_000.0).ceil() as usize;
        let desired = (self.min_target_frames + margin_frames)
            .clamp(self.min_target_frames, self.max_target_frames);
        let old_target = self.target_frames;
        if desired > self.target_frames {
            self.target_frames = desired;
            self.last_instability_us = now_us;
        } else if self.target_frames > desired
            && now_us.saturating_sub(self.last_instability_us) >= STABLE_SHRINK_US
            && now_us.saturating_sub(self.last_shrink_us) >= SHRINK_INTERVAL_US
        {
            let step = ((self.sample_rate as usize) / 1000).max(1);
            self.target_frames = self.target_frames.saturating_sub(step).max(desired);
            self.last_shrink_us = now_us;
        }
        if self.target_frames != old_target {
            self.recompute_anchor_playout();
        }
    }

    /// 记录一次不稳定事件（迟到/欠载/PLC）并立即小幅抬高目标延迟，重置稳定收缩计时。
    fn note_instability(&mut self, now_us: u64, extra_ms: usize) {
        self.last_instability_us = now_us;
        let extra_frames = (self.sample_rate as usize * extra_ms) / 1000;
        let raised = self
            .target_frames
            .saturating_add(extra_frames)
            .min(self.max_target_frames);
        if raised > self.target_frames {
            self.target_frames = raised;
            self.recompute_anchor_playout();
        }
    }

    /// 估算已解码 PCM 帧与重排窗口待解码包合计可用的每声道总帧数。
    fn total_available_frames(&self) -> usize {
        let queued_pkt_frames: usize = self
            .reorder_map
            .values()
            .map(|p| (self.sample_rate as usize * usize::from(p.frame_ms)) / 1000)
            .sum();
        self.buffered_pcm_frames() + queued_pkt_frames
    }

    /// 将重排窗口中所有连续命中的 `expected_seq` 数据包依次解码推入 `pcm_queue`。
    /// 畸形包解码失败时用 PLC 兜底并计数，绝不向调用方传播错误中断整个音频流。
    fn drain_in_order_packets<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        while let Some(exp) = self.expected_seq {
            let Some(pkt) = self.reorder_map.remove(&exp) else {
                break;
            };
            self.decode_scratch.clear();
            let decoded_ok = decoder
                .decode_packet(&pkt.payload, &mut self.decode_scratch)
                .is_ok()
                && !self.decode_scratch.is_empty();
            if decoded_ok {
                self.consecutive_plc = 0;
            } else {
                self.stats.decode_errors += 1;
                self.decode_scratch.clear();
                // 畸形包的 PLC 兜底也失败时，重置解码器并填充等长静音，
                // 保持 expected_seq 与播放时间线继续前进，绝不让单个坏包卡死整条流。
                if decoder
                    .decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)
                    .is_err()
                    || self.decode_scratch.is_empty()
                {
                    self.stats.decode_errors += 1;
                    decoder.reset();
                    self.decode_scratch.clear();
                    self.decode_scratch
                        .resize(self.default_frame_samples_per_ch * self.channels, 0.0);
                }
                self.stats.plc_concealed_frames += 1;
                self.consecutive_plc += 1;
            }
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
            self.expected_seq = Some(exp + 1);
        }
        Ok(())
    }

    /// 针对当前缺失的 `expected_seq` 在截止时间执行一次真 FEC 恢复或有界原生 PLC 补偿并推进期望序号。
    fn conceal_or_advance_one<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
        now_us: u64,
    ) -> Result<(), AppError> {
        let Some(exp) = self.expected_seq else {
            return Ok(());
        };
        self.decode_scratch.clear();
        let recovered_via_fec = if let Some(next_pkt) = self.reorder_map.get(&(exp + 1)) {
            self.fec_payload_scratch.clear();
            self.fec_payload_scratch
                .extend_from_slice(&next_pkt.payload);
            let samples_per_ch =
                ((self.sample_rate as usize) * usize::from(next_pkt.frame_ms) / 1000).max(1);
            match decoder.decode_inband_fec(
                &self.fec_payload_scratch,
                samples_per_ch,
                &mut self.decode_scratch,
            ) {
                Ok(recovered) => recovered,
                Err(_) => {
                    // FEC 数据损坏只计入错误并回退 PLC，不能阻止后续包播放。
                    self.stats.decode_errors += 1;
                    false
                }
            }
        } else {
            false
        };

        if recovered_via_fec && !self.decode_scratch.is_empty() {
            self.stats.fec_recovered_frames += 1;
            self.consecutive_plc = 0;
        } else {
            self.decode_scratch.clear();
            if decoder
                .decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)
                .is_err()
                || self.decode_scratch.is_empty()
            {
                self.stats.decode_errors += 1;
                decoder.reset();
                self.decode_scratch.clear();
                self.decode_scratch
                    .resize(self.default_frame_samples_per_ch * self.channels, 0.0);
            }
            self.stats.plc_concealed_frames += 1;
            self.consecutive_plc += 1;
            self.note_instability(now_us, 5);
        }

        self.pcm_queue.extend(self.decode_scratch.iter().copied());
        self.expected_seq = Some(exp + 1);
        Ok(())
    }

    /// 进入持续欠载态：停止 PLC 生成，从最后输出样本开始 5ms 线性淡出至静音，等待后续包恢复淡入。
    fn enter_sustained_underrun(&mut self, now_us: u64) {
        if self.in_sustained_underrun {
            return;
        }
        self.in_sustained_underrun = true;
        self.stats.sustained_underrun_events += 1;
        self.stats.underrun_events += 1;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = 0;
        self.resume_fade_pos = self.fade_frames;
        self.note_instability(now_us, 10);
    }

    /// 当已缓冲样本超过自适应上限时，用预分配 scratch 做 5ms 交叉淡化并**精确**净裁掉 `trim_frames` 帧。
    ///
    /// 正确裁剪语义：将队首 `A[0..fade]` 与跳过 `trim_frames` 后的 `B[trim..trim+fade]` 线性融合，
    /// 删除 `old[0..trim+fade]`，再把融合后的 `fade` 帧放回队首；最终队列长度 = 原长度 - trim_frames，
    /// 彻底修复旧实现 drain 掉 `fade + trim_frames` 导致额外多裁 5ms 窗口的缺陷。
    fn trim_overrun_with_crossfade(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        let upper = self.upper_trim_frames();
        if pcm_frames <= upper {
            return;
        }
        let fade = self.fade_frames;
        if pcm_frames <= fade {
            return;
        }
        let desired_drop = pcm_frames.saturating_sub(self.target_frames);
        let max_drop = pcm_frames.saturating_sub(fade);
        let trim_frames = desired_drop.min(max_drop);
        if trim_frames == 0 {
            return;
        }

        let ch = self.channels;
        let denom = (fade + 1) as f32;
        for f in 0..fade {
            let alpha = ((f + 1) as f32) / denom;
            let a_base = f * ch;
            let b_base = (trim_frames + f) * ch;
            for c in 0..ch {
                let sample_a = self.pcm_queue[a_base + c];
                let sample_b = self.pcm_queue[b_base + c];
                self.trim_scratch[f * ch + c] = sample_a * (1.0 - alpha) + sample_b * alpha;
            }
        }

        self.pcm_queue.drain(..(trim_frames + fade) * ch);
        for f in (0..fade).rev() {
            for c in (0..ch).rev() {
                self.pcm_queue.push_front(self.trim_scratch[f * ch + c]);
            }
        }
        self.stats.overrun_trim_events += 1;
    }
}
