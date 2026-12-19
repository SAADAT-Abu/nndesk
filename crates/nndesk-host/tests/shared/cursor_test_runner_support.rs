//! Host 契约测试专用的最小脚本采集器与编码器；仅保留真实 runner 测试使用的路径。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        PixelFormat, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::{CursorCaptureMode, VideoCodecKind};
use nndesk_media::{HostMediaConfig, HostMediaRunner};
use nndesk_protocol::CursorShapeUpdate;

pub(super) struct SharedCapturer {
    state: Mutex<CaptureState>,
    changed: Condvar,
    cursor_command_entered: AtomicBool,
}

struct CaptureState {
    mode: CursorCaptureMode,
    initialized: bool,
    emit_cursor: bool,
    serial: u32,
    pending: Option<CursorInfo>,
    selected_display: u16,
    force_frame: bool,
    frame_release: bool,
    frame_serial: u64,
    cursor_command_delay: Duration,
}

pub(super) struct ScriptedCapturer {
    shared: Arc<SharedCapturer>,
}

impl SharedCapturer {
    fn lock(&self) -> MutexGuard<'_, CaptureState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl ScreenCapturer for ScriptedCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo {
                id: 0,
                name: "PolicyDisplay0".to_owned(),
                width: 64,
                height: 64,
                is_primary: true,
                ..DisplayInfo::default()
            },
            DisplayInfo {
                id: 7,
                name: "PolicyDisplay7".to_owned(),
                width: 64,
                height: 64,
                is_primary: false,
                ..DisplayInfo::default()
            },
            DisplayInfo {
                id: 8,
                name: "PolicyDisplay8".to_owned(),
                width: 64,
                height: 64,
                is_primary: false,
                ..DisplayInfo::default()
            },
        ])
    }

    /// 记录真实选择并等待测试显式放行下一帧。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let mut state = self.shared.lock();
        state.selected_display = display_id;
        state.force_frame = true;
        state.frame_release = false;
        self.shared.changed.notify_all();
        Ok(())
    }

    /// 只在测试放行时返回新帧，其他时候返回 Unchanged并按需生成光标。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(1))));
        let mut state = self.shared.lock();
        if state.force_frame {
            if !state.frame_release {
                return Ok(CaptureOutcome::Unchanged);
            }
            state.force_frame = false;
            state.frame_release = false;
            state.frame_serial = state.frame_serial.saturating_add(1);
            let marker = state.frame_serial as u8;
            let display_id = state.selected_display;
            self.shared.changed.notify_all();
            return Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id,
                width: 64,
                height: 64,
                stride: 64 * 4,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: state.frame_serial.saturating_mul(1_000),
                dirty_rects: Vec::new(),
                data: vec![marker; 16],
                cursor: None,
            }));
        }
        if state.emit_cursor && state.mode != CursorCaptureMode::Excluded {
            state.serial = state.serial.saturating_add(1);
            let serial = state.serial;
            state.pending = Some(CursorInfo {
                x: (serial % 64) as i32,
                y: (serial % 32) as i32,
                visible: !serial.is_multiple_of(4),
                shape_update: (serial == 1).then(|| CursorShapeUpdate {
                    shape_id: 99,
                    visible: true,
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    rgba_pixels: vec![1, 2, 3, 255],
                }),
            });
            self.shared.changed.notify_all();
        }
        Ok(CaptureOutcome::Unchanged)
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        let mut state = self.shared.lock();
        if state.mode == CursorCaptureMode::Excluded {
            state.pending = None;
            None
        } else {
            state.pending.take()
        }
    }

    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.shared.lock().mode
    }

    /// 应用请求形态，后续迁移必须由测试放行真实新帧。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let delay = self.shared.lock().cursor_command_delay;
        if !delay.is_zero() {
            self.shared
                .cursor_command_entered
                .store(true, Ordering::SeqCst);
            thread::sleep(delay);
            self.shared
                .cursor_command_entered
                .store(false, Ordering::SeqCst);
        }
        let mut state = self.shared.lock();
        let initial = !state.initialized;
        state.initialized = true;
        state.mode = mode;
        state.pending = None;
        if !initial {
            state.force_frame = true;
            state.frame_release = false;
        }
        self.shared.changed.notify_all();
        Ok(mode)
    }
}

#[derive(Default)]
pub(super) struct EncoderState {
    calls: usize,
}

pub(super) struct ScriptedEncoder {
    state: Arc<Mutex<EncoderState>>,
    keyframe_requested: bool,
}

impl VideoEncoder for ScriptedEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.keyframe_requested = true;
    }

    /// Payload 首字节携带帧标记，调用序号用于首帧关键帧判定。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let marker = frame.data.first().copied().unwrap_or(0);
        let call = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.calls = state.calls.saturating_add(1);
            state.calls
        };
        out.clear();
        out.extend_from_slice(&[marker, call as u8]);
        let is_keyframe = self.keyframe_requested || call == 1;
        self.keyframe_requested = false;
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 启动带真实首帧的 runner；后续迁移帧由测试显式放行。
pub(super) fn spawn_runner(
    initial_mode: CursorCaptureMode,
    emit_cursor: bool,
) -> (
    HostMediaRunner,
    Arc<SharedCapturer>,
    Arc<Mutex<EncoderState>>,
) {
    let shared = Arc::new(SharedCapturer {
        state: Mutex::new(CaptureState {
            mode: initial_mode,
            initialized: false,
            emit_cursor,
            serial: 0,
            pending: None,
            selected_display: 0,
            force_frame: true,
            frame_release: true,
            frame_serial: 0,
            cursor_command_delay: Duration::ZERO,
        }),
        changed: Condvar::new(),
        cursor_command_entered: AtomicBool::new(false),
    });
    let encoder_state = Arc::new(Mutex::new(EncoderState::default()));
    let encoder = ScriptedEncoder {
        state: Arc::clone(&encoder_state),
        keyframe_requested: false,
    };
    let host = HostMediaRunner::spawn(
        Box::new(ScriptedCapturer {
            shared: Arc::clone(&shared),
        }),
        Box::new(encoder),
        HostMediaConfig {
            target_fps: 240,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            cursor_queue_depth: 1,
            keepalive_interval: Duration::from_secs(60),
            ..HostMediaConfig::default()
        }
        .with_cursor_capture_mode(initial_mode),
        None,
    )
    .expect("spawn scripted policy runner");
    (host, shared, encoder_state)
}

fn wait_state(shared: &SharedCapturer, predicate: impl Fn(&CaptureState) -> bool) -> bool {
    let state = shared.lock();
    let (state, waited) = shared
        .changed
        .wait_timeout_while(state, Duration::from_secs(2), |state| !predicate(state))
        .unwrap_or_else(|p| p.into_inner());
    predicate(&state) && !waited.timed_out()
}

/// 等待采集器确认目标显示器并等待新帧放行。
pub(super) fn wait_for_display_selection(shared: &SharedCapturer, display_id: u16) -> bool {
    wait_state(shared, |state| {
        state.selected_display == display_id && state.force_frame
    })
}

/// 放行一个真实帧。
pub(super) fn release_frame(shared: &SharedCapturer) {
    let mut state = shared.lock();
    state.frame_release = true;
    drop(state);
    shared.changed.notify_all();
}

/// 给真实采集线程注入同步光标命令延迟，用于验证宿主锁外执行。
pub(super) fn set_cursor_command_delay(shared: &SharedCapturer, delay: Duration) {
    shared.lock().cursor_command_delay = delay;
}

/// 查询真实采集线程是否仍在模拟阻塞的光标命令中。
pub(super) fn cursor_command_entered(shared: &SharedCapturer) -> bool {
    shared.cursor_command_entered.load(Ordering::SeqCst)
}

/// 清理脚本 runner。
pub(super) fn shutdown(mut host: HostMediaRunner) {
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean scripted runner shutdown");
}
