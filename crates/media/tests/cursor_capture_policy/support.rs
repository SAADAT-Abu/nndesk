//! `cursor_capture_policy` 的可编程采集器与标记编码器，支持真实帧门禁和命令竞态回归。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, EncodedFrame, EncodedPacketMeta,
        EncoderConfig, PixelFormat, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::{CursorCaptureMode, VideoCodecKind};
use nndesk_media::{CursorCaptureBoundary, HostMediaConfig, HostMediaRunner};
use nndesk_protocol::CursorShapeUpdate;
use tokio::sync::watch;

/// 采集器共享脚本；条件变量只保护测试状态，不在持锁时执行编码或通道发送。
pub(super) struct SharedCapturer {
    state: Mutex<CaptureState>,
    changed: Condvar,
}

struct CaptureState {
    mode: CursorCaptureMode,
    initialized: bool,
    emit_cursor: bool,
    fail_changes: bool,
    fallback_separate_to_excluded: bool,
    serial: u32,
    cursor_publications: u64,
    pending: Option<CursorInfo>,
    selected_display: u16,
    display_fallback: Option<u16>,
    display_enumeration_lag: bool,
    force_frame: bool,
    frame_release: bool,
    frame_delay: Duration,
    delayed_frame_started: bool,
    frame_serial: u64,
    display_selections: Vec<u16>,
    block_next_mode: bool,
    mode_change_entered: bool,
    release_mode_change: bool,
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
        let primary = DisplayInfo {
            id: 0,
            name: "PolicyDisplay0".to_owned(),
            width: 64,
            height: 64,
            is_primary: true,
            ..DisplayInfo::default()
        };
        if self.shared.lock().display_enumeration_lag {
            return Ok(vec![primary]);
        }
        Ok(vec![
            primary,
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

    /// 记录实际选中 ID，供确认切屏回复验证；不伪造真实帧确认。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let mut state = self.shared.lock();
        state.display_selections.push(display_id);
        state.selected_display = state.display_fallback.unwrap_or(display_id);
        state.force_frame = true;
        state.frame_release = false;
        self.shared.changed.notify_all();
        Ok(())
    }

    /// 只在测试显式放行时返回真实帧；未放行时返回 `Unchanged`，从而验证管线不得用旧静帧补位。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(1))));
        let mut state = self.shared.lock();
        if state.force_frame {
            if !state.frame_release {
                return Ok(CaptureOutcome::Unchanged);
            }
            let delay = state.frame_delay;
            state.frame_delay = Duration::ZERO;
            if !delay.is_zero() {
                state.delayed_frame_started = true;
                self.shared.changed.notify_all();
                drop(state);
                thread::sleep(delay);
                state = self.shared.lock();
                state.delayed_frame_started = false;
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
            state.cursor_publications = state.cursor_publications.saturating_add(1);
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

    /// 可阻塞首个运行期命令、注入结构化失败，或把 `Separate` 诚实回落为 `Excluded`。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let mut state = self.shared.lock();
        if state.fail_changes {
            return Err(AppError::InvalidState(
                "injected cursor mode failure".to_owned(),
            ));
        }
        if state.block_next_mode {
            state.block_next_mode = false;
            state.mode_change_entered = true;
            self.shared.changed.notify_all();
            let started = Instant::now();
            while !state.release_mode_change {
                let (next, _) = self
                    .shared
                    .changed
                    .wait_timeout(state, Duration::from_millis(20))
                    .unwrap_or_else(|p| p.into_inner());
                state = next;
                if started.elapsed() >= Duration::from_secs(1) {
                    state.mode_change_entered = false;
                    return Err(AppError::Timeout("scripted mode change timeout".to_owned()));
                }
            }
            state.mode_change_entered = false;
        }

        let initial = !state.initialized;
        state.initialized = true;
        let actual = if state.fallback_separate_to_excluded && mode == CursorCaptureMode::Separate {
            CursorCaptureMode::Excluded
        } else {
            mode
        };
        state.mode = actual;
        state.pending = None;
        if !initial {
            state.force_frame = true;
            state.frame_release = false;
        }
        self.shared.changed.notify_all();
        Ok(actual)
    }
}

#[derive(Default)]
pub(super) struct EncoderState {
    calls: usize,
    markers: Vec<u8>,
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

    /// Payload 首字节直接携带采集帧标记，测试因此能区分新鲜 IDR 与旧静帧重编。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let marker = frame.data.first().copied().unwrap_or(0);
        let call = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.calls = state.calls.saturating_add(1);
            state.markers.push(marker);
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

/// 启动带真实首帧的运行器；后续模式命令默认都需要测试显式放行新帧。
pub(super) fn spawn_runner(
    initial_mode: CursorCaptureMode,
    emit_cursor: bool,
    fallback_separate_to_excluded: bool,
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
            fail_changes: false,
            fallback_separate_to_excluded,
            serial: 0,
            cursor_publications: 0,
            pending: None,
            selected_display: 0,
            display_fallback: None,
            display_enumeration_lag: false,
            force_frame: true,
            frame_release: true,
            frame_delay: Duration::ZERO,
            delayed_frame_started: false,
            frame_serial: 0,
            display_selections: Vec::new(),
            block_next_mode: false,
            mode_change_entered: false,
            release_mode_change: false,
        }),
        changed: Condvar::new(),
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

pub(super) fn wait_for_cursor_publications(shared: &SharedCapturer, count: u64) -> bool {
    wait_state(shared, |state| state.cursor_publications >= count)
}

pub(super) fn cursor_publications(shared: &SharedCapturer) -> u64 {
    shared.lock().cursor_publications
}

pub(super) fn set_fail_changes(shared: &SharedCapturer, fail: bool) {
    shared.lock().fail_changes = fail;
}

pub(super) fn set_display_fallback(shared: &SharedCapturer, display_id: Option<u16>) {
    shared.lock().display_fallback = display_id;
}

/// 模拟新挂载显示器已可采集、但拓扑枚举尚未刷新的瞬态。
pub(super) fn set_display_enumeration_lag(shared: &SharedCapturer, lag: bool) {
    shared.lock().display_enumeration_lag = lag;
}

pub(super) fn wait_for_display_selection(shared: &SharedCapturer, display_id: u16) -> bool {
    wait_state(shared, |state| {
        state.selected_display == display_id && state.force_frame
    })
}

/// 放行一个真实帧并返回它的 payload 标记。
pub(super) fn release_frame(shared: &SharedCapturer) -> u8 {
    let mut state = shared.lock();
    state.frame_release = true;
    let marker = state.frame_serial.saturating_add(1) as u8;
    drop(state);
    shared.changed.notify_all();
    marker
}

/// 放行一个延迟真实帧，并允许测试确认采集线程已经进入延迟窗口。
pub(super) fn release_frame_with_delay(shared: &SharedCapturer, delay: Duration) {
    let mut state = shared.lock();
    state.frame_release = true;
    state.frame_delay = delay;
    state.delayed_frame_started = false;
    drop(state);
    shared.changed.notify_all();
}

/// 等待延迟帧确实进入采集线程的阻塞窗口，避免回滚抢先发生而让测试失效。
pub(super) fn wait_for_delayed_frame_started(shared: &SharedCapturer) -> bool {
    wait_state(shared, |state| state.delayed_frame_started)
}

/// 返回按调用顺序记录的请求显示器 ID，用于验证超时后确实执行了恢复选择。
pub(super) fn display_selections(shared: &SharedCapturer) -> Vec<u16> {
    shared.lock().display_selections.clone()
}

pub(super) fn block_next_mode_change(shared: &SharedCapturer) {
    let mut state = shared.lock();
    state.block_next_mode = true;
    state.mode_change_entered = false;
    state.release_mode_change = false;
}

pub(super) fn wait_mode_change_entered(shared: &SharedCapturer) -> bool {
    wait_state(shared, |state| state.mode_change_entered)
}

pub(super) fn release_mode_change(shared: &SharedCapturer) {
    let mut state = shared.lock();
    state.release_mode_change = true;
    drop(state);
    shared.changed.notify_all();
}

pub(super) fn encoder_markers(state: &Arc<Mutex<EncoderState>>) -> Vec<u8> {
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .markers
        .clone()
}

pub(super) fn wait_encoder_calls(state: &Arc<Mutex<EncoderState>>, calls: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if state.lock().unwrap_or_else(|p| p.into_inner()).calls >= calls {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

pub(super) fn drain_encoded(host: &HostMediaRunner) {
    while host.encoded_receiver().try_recv().is_ok() {}
}

fn wait_boundary(
    receiver: &mut watch::Receiver<CursorCaptureBoundary>,
    revision: u64,
) -> CursorCaptureBoundary {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current = *receiver.borrow_and_update();
        if current.revision == revision {
            return current;
        }
        assert!(
            current.revision < revision,
            "boundary revision advanced past expected {revision}: {current:?}"
        );
        assert!(
            Instant::now() < deadline,
            "boundary revision {revision} timeout"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// 等待指定 revision 的边界，再取它指向的真实编码帧，逐一核对序号而非预估水位。
pub(super) fn wait_boundary_packet(
    host: &HostMediaRunner,
    receiver: &mut watch::Receiver<CursorCaptureBoundary>,
    revision: u64,
) -> EncodedFrame {
    let boundary = wait_boundary(receiver, revision);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let packet = host
            .encoded_receiver()
            .recv_timeout(remaining)
            .expect("encoded packet for cursor boundary");
        if packet.header.frame_seq == boundary.first_runner_frame_seq {
            return packet;
        }
        assert!(
            packet.header.frame_seq < boundary.first_runner_frame_seq,
            "encoded seq passed boundary without exact match: {boundary:?}"
        );
    }
}

/// 在新帧放行前，任何达到迁移基线序号的包都会直接失败测试。
pub(super) fn assert_no_packet_at_or_after(
    host: &HostMediaRunner,
    baseline_seq: u64,
    duration: Duration,
) {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        match host.encoded_receiver().recv_timeout(remaining) {
            Ok(packet) if packet.header.frame_seq >= baseline_seq => {
                panic!(
                    "pre-release packet seq {} marker {:?} crossed baseline {baseline_seq}",
                    packet.header.frame_seq,
                    packet.payload.first()
                );
            }
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => return,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("encoded channel disconnected before fresh frame release")
            }
        }
    }
}

/// 测试 panic 时也尽量停止运行器，避免脚本线程滞留影响后续用例。
pub(super) fn shutdown(mut host: HostMediaRunner) {
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean scripted runner shutdown");
}
