//! 主控端带 WebRTC AEC3 参考旁路的独立音频播放工作线程子模块（`viewer_pumps_control` 拆分子模块）。
//!
//! 设计约束：设备切换等控制指令与可丢弃的高频音频帧使用**独立通道**，音频帧队列满时丢弃最旧帧保留最新帧
//! 并显式累计丢弃计数，确保任何音频突发都不会挤占/丢弃控制命令。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::ports::media::{AudioFrame, AudioPlayer};
use nndesk_media::{
    CpalAudioPlayer,
    audio::{AudioRenderReferenceTap, monotonic_now_us},
};
use tracing::warn;

/// 控制命令通道容量（设备切换/兼容 Frame 指令，绝不被高频音频帧挤占）。
const AUDIO_CONTROL_QUEUE_CAPACITY: usize = 32;
/// 可丢弃音频帧队列容量（8 × 10ms = 80ms，满时丢弃最旧帧保留最新音频）。
const AUDIO_FRAME_QUEUE_CAPACITY: usize = 8;
/// 音频队列项同时保留 ingress 时钟与可选会话代次；旧兼容入口的 None 仍走遗留播放路径。
type ViewerAudioQueueItem = (AudioFrame, f32, u64, Option<u64>);

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量（保留兼容入口；高频帧优先走独立帧队列）。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

impl ViewerAudioCommand {
    /// 启动控制/音频帧双通道隔离的播放线程，返回控制通道发送端与可丢弃音频帧发送端。
    ///
    /// 设计原因：通过 `ViewerAudioCommand` 关联函数暴露给父模块，无需改动既有 `viewer_pumps_control`
    /// 仅重导出 `ViewerAudioCommand` 的模块边界。
    pub(crate) fn spawn_worker_split(
        initial_device: Option<String>,
        aec_tap: Arc<AudioRenderReferenceTap>,
    ) -> (Sender<ViewerAudioCommand>, ViewerAudioFrameSender) {
        spawn_split(initial_device, aec_tap)
    }
}

/// 可丢弃音频帧发送端：队列满时弹出最旧帧再写入最新帧，并原子累计丢弃帧数。
#[derive(Clone)]
pub struct ViewerAudioFrameSender {
    tx: Sender<ViewerAudioQueueItem>,
    rx_for_drop: Receiver<ViewerAudioQueueItem>,
    dropped_frames: Arc<AtomicU64>,
    generation: Option<u64>,
}

impl ViewerAudioFrameSender {
    /// 为当前会话绑定权威 generation；同 sender 的后续帧都携带该身份，短序号重启可安全重置。
    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = Some(generation);
        self
    }

    /// 非阻塞投递一帧音频：在接收线程入口采样 ingress 时间；队列满时丢弃最旧帧。
    pub fn try_send_frame(&self, frame: AudioFrame, volume: f32) -> bool {
        self.try_send_frame_at(frame, volume, monotonic_now_us())
    }

    /// 按显式 ingress 时间投递，供确定性时序测试和已时间戳化的接收路径使用。
    pub fn try_send_frame_at(&self, frame: AudioFrame, volume: f32, arrived_us: u64) -> bool {
        let mut item = (frame, volume, arrived_us, self.generation);
        for _ in 0..(AUDIO_FRAME_QUEUE_CAPACITY + 2) {
            match self.tx.try_send(item) {
                Ok(()) => return true,
                Err(TrySendError::Full(returned)) => {
                    item = returned;
                    if self.rx_for_drop.try_recv().is_ok() {
                        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        // 极端并发下仍未写入：明确计入丢弃而不是静默吞掉。
        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        false
    }

    /// 返回累计因音频帧队列满载而被丢弃的帧数。
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

/// 音频工作线程的可变播放状态与固定 AEC/重开配置；分组后控制面和帧路径共享同一所有权边界。
struct ViewerAudioWorkerContext {
    player: Option<CpalAudioPlayer>,
    selected_device: Option<String>,
    last_open_attempt: Option<Instant>,
    aec_tap: Arc<AudioRenderReferenceTap>,
    reopen_backoff: Duration,
}

/// 内部启动双通道音频播放线程并返回 `(控制发送端, 音频帧发送端)`：绑定会话专属 WebRTC AEC3 参考音频句柄
/// （`AudioRenderReferenceTap`），支持设备打开失败 2s 退避及运行期输出声卡热切换。
fn spawn_split(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> (Sender<ViewerAudioCommand>, ViewerAudioFrameSender) {
    const AUDIO_REOPEN_BACKOFF: Duration = Duration::from_secs(2);
    let (control_tx, control_rx) = bounded::<ViewerAudioCommand>(AUDIO_CONTROL_QUEUE_CAPACITY);
    let (frame_tx, frame_rx) = bounded::<ViewerAudioQueueItem>(AUDIO_FRAME_QUEUE_CAPACITY);
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let frame_sender = ViewerAudioFrameSender {
        tx: frame_tx.clone(),
        rx_for_drop: frame_rx.clone(),
        dropped_frames: Arc::clone(&dropped_frames),
        generation: None,
    };

    let _ = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            let mut context = ViewerAudioWorkerContext {
                player: None,
                selected_device: initial_device,
                last_open_attempt: None,
                aec_tap,
                reopen_backoff: AUDIO_REOPEN_BACKOFF,
            };

            let handle_control =
                |cmd: ViewerAudioCommand, context: &mut ViewerAudioWorkerContext| match cmd {
                    ViewerAudioCommand::SelectOutputDevice(next_dev) => {
                        context.selected_device = next_dev;
                        if let Some(p) = context.player.as_mut() {
                            if let Err(err) = p.select_device(context.selected_device.as_deref()) {
                                warn!("Failed to hot switch the local playback output sound card; it will be rebuilt on the next packet: {err}");
                                context.player = None;
                                context.last_open_attempt = None;
                            }
                        } else {
                            context.last_open_attempt = None;
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
                        handle_audio_frame(frame, volume, monotonic_now_us(), None, context);
                    }
                };

            let mut control_open = true;
            let mut frame_open = true;
            loop {
                if !control_open && !frame_open {
                    break;
                }
                if control_open && frame_open {
                    // 两个通道均活跃时优先处理控制命令，避免高频音频帧抢占设备切换。
                    crossbeam_channel::select_biased! {
                        recv(control_rx) -> msg => match msg {
                            Ok(cmd) => handle_control(cmd, &mut context),
                            Err(_) => control_open = false,
                        },
                        recv(frame_rx) -> msg => match msg {
                            Ok((frame, volume, arrived_us, generation)) => handle_audio_frame(
                                frame,
                                volume,
                                arrived_us,
                                generation,
                                &mut context,
                            ),
                            Err(_) => frame_open = false,
                        },
                    }
                } else if control_open {
                    match control_rx.recv() {
                        Ok(cmd) => handle_control(cmd, &mut context),
                        Err(_) => control_open = false,
                    }
                } else {
                    match frame_rx.recv() {
                        Ok((frame, volume, arrived_us, generation)) => {
                            handle_audio_frame(frame, volume, arrived_us, generation, &mut context)
                        }
                        Err(_) => frame_open = false,
                    }
                }
            }
        });

    (control_tx, frame_sender)
}

/// 处理单帧远端音频：本地静音/音量为 0 时跳过解码；播放器按 2s 退避延迟打开并在失败时重建。
fn handle_audio_frame(
    frame: AudioFrame,
    volume: f32,
    arrived_us: u64,
    generation: Option<u64>,
    context: &mut ViewerAudioWorkerContext,
) {
    // 本地静音或音量为 0 时直接跳过 Opus 解码与播放管线，节省空转 CPU。
    if !volume.is_finite() || volume <= f32::EPSILON {
        return;
    }
    if context.player.is_none()
        && context
            .last_open_attempt
            .is_none_or(|prev| prev.elapsed() >= context.reopen_backoff)
    {
        context.last_open_attempt = Some(Instant::now());
        context.player = CpalAudioPlayer::new_with_reference_tap(
            context.selected_device.as_deref(),
            Some(Arc::clone(&context.aec_tap)),
        )
        .ok();
    }
    if let Some(p) = context.player.as_mut() {
        p.set_volume(volume);
        let play_result = match generation {
            Some(generation) => p.play_with_generation_at(&frame, arrived_us, generation),
            None => p.play_at(&frame, arrived_us),
        };
        if play_result.is_err() {
            context.player = None;
            context.last_open_attempt = Some(Instant::now());
        }
    }
}

#[cfg(test)]
#[path = "../tests/suites/viewer_audio_frame_queue.rs"]
mod audio_frame_queue_tests;
