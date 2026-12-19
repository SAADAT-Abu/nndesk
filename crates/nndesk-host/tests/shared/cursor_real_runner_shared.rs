//! 真实 HostMediaRunner 的 Move 不变身份、确认切屏和静态桌面边界契约。
//!
//! @author kongweiguang

#[path = "cursor_test_runner_support.rs"]
mod test_support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nndesk_application::{
    CursorCaptureMode, CursorMode, CursorStreamScope, ShutdownDeadline, ports::media::EncodedFrame,
};
use nndesk_media::HostMediaRunner;

use super::shared_contract::host_cursor::{
    CursorPublisher, CursorRunnerSnapshot, HostCursorRegistry, PrimaryCursorConfig,
};
use super::shared_contract::{drain, next_generation, presentations, wire_outcome};

/// 构造真实 runner 使用的主屏注册表。
fn real_registry(display_id: u16, requested_mode: CursorMode) -> HostCursorRegistry {
    let registry = HostCursorRegistry::default();
    registry.configure_primary(PrimaryCursorConfig {
        display_id,
        binding_generation: 4,
        requested_mode,
        backend_label: "DXGI",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    registry
}

/// 在生产相同的 Arc<Mutex<Option<HostMediaRunner>>> 存储中保证测试退出也回收 runner。
struct RunnerSlot(Arc<Mutex<Option<HostMediaRunner>>>);

impl Drop for RunnerSlot {
    /// 尽力停止脚本 runner，避免断言失败时留下后台线程。
    fn drop(&mut self) {
        let runner = self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut runner) = runner {
            let _ = runner.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
        }
    }
}

/// 从生产存储读取指定显示器的真实编码帧。
fn receive_display_frame(slot: &RunnerSlot, display_id: u16) -> EncodedFrame {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for display {display_id}"
        );
        let guard = slot.0.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard.as_ref().expect("runner in production slot");
        match runner.encoded_receiver().recv_timeout(remaining) {
            Ok(frame) if frame.header.display_id == display_id => return frame,
            Ok(_) => {}
            Err(err) => panic!("encoded receive failed for display {display_id}: {err}"),
        }
    }
}

#[test]
fn transition_frame_precedes_any_cursor_pump_on_static_desktop() {
    let (runner, capturer, _) = test_support::spawn_runner(CursorCaptureMode::Excluded, true);
    test_support::set_cursor_command_delay(&capturer, Duration::ZERO);
    assert!(!test_support::cursor_command_entered(&capturer));
    let registry = real_registry(0, CursorMode::GameRelativeLocked);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(
        0,
        generation,
        CursorRunnerSnapshot::from_runner(&runner),
    ));
    let first = runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("initial real frame");
    let _ = wire_outcome(&registry, 0, generation, first.header.frame_seq, 1);
    drain(&mut rx);

    registry.set_requested_mode(CursorMode::DesktopLocal);
    let _ = registry.apply_runner_cursor_mode(0, generation, &runner);
    assert_eq!(
        runner.applied_cursor_capture_state(),
        (1, CursorCaptureMode::Separate)
    );
    test_support::release_frame(&capturer);
    let frame = runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("first Separate frame");
    let outcome = wire_outcome(&registry, 0, generation, frame.header.frame_seq, 42);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("synchronously drained transition presentation");
    assert_eq!(update.epoch, 2);
    assert_eq!(update.requested_mode, CursorMode::DesktopLocal);
    assert_eq!(update.capture_mode, CursorCaptureMode::Separate);
    assert_eq!(update.effective_from_frame_seq, 42);
    assert!(!outcome.backpressured);
    test_support::shutdown(runner);
}

/// 真实 runner 移入生产存储后，ID、确认切屏和光标绑定必须保持有效。
pub(crate) fn assert_real_runner_move_and_display_switch(target_display: u16) {
    let (runner, capturer, _) = test_support::spawn_runner(CursorCaptureMode::Separate, false);
    let runner_id = runner.runner_id();
    let slot = RunnerSlot(Arc::new(Mutex::new(Some(runner))));
    let registry = real_registry(0, CursorMode::DesktopLocal);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let generation = next_generation();
    let snapshot = {
        let guard = slot.0.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard.as_ref().expect("runner before move");
        let snapshot = CursorRunnerSnapshot::from_runner(runner);
        assert_eq!(snapshot.identity, runner_id);
        snapshot
    };
    assert!(registry.attach_runner_with_generation(0, generation, snapshot));
    let first = receive_display_frame(&slot, 0);
    let _ = wire_outcome(&registry, 0, generation, first.header.frame_seq, 1);
    drain(&mut rx);

    let switch_slot = Arc::clone(&slot.0);
    let switch = std::thread::spawn(move || {
        let guard = switch_slot.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .expect("runner during confirmed switch")
            .switch_display_confirmed(target_display)
    });
    assert!(test_support::wait_for_display_selection(
        &capturer,
        target_display
    ));
    test_support::release_frame(&capturer);
    let actual = switch
        .join()
        .expect("confirmed switch thread")
        .expect("confirmed display identity");
    assert_eq!(actual, target_display);

    let snapshot = {
        let guard = slot.0.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard.as_ref().expect("moved runner after switch");
        assert_eq!(runner.runner_id(), runner_id);
        CursorRunnerSnapshot::from_runner(runner)
    };
    assert_eq!(snapshot.identity, runner_id);
    assert!(registry.prepare_primary_display_switch(actual, "DXGI", generation, snapshot,));
    let frame = receive_display_frame(&slot, actual);
    assert!(registry.accepts_video_frame(actual, generation));
    let outcome = wire_outcome(&registry, actual, generation, frame.header.frame_seq, 1);
    assert!(outcome.display_switched);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("post-move display presentation");
    assert!(matches!(
        update.stream,
        CursorStreamScope::Display { display_id, .. } if display_id == target_display
    ));
    assert_eq!(update.effective_from_frame_seq, 1);
    assert_eq!(registry.primary_display_id(), Some(target_display));
}
