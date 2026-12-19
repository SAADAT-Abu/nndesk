//! 桌面与无头宿主共用的替换代次、切屏捕获重放与预留退役回归。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{CursorCaptureMode, CursorMode, CursorStreamScope};
use nndesk_media::CursorMailbox;

use super::shared_contract::host_cursor::{CursorPublisher, HostCursorRegistry};
use super::shared_contract::{
    FakeMode, attach, boundary, drain, next_generation, presentations, registry, snapshot, wire,
    wire_outcome,
};

/// 替换主屏运行器以显式目标屏接管已确认切屏，旧代次帧失效而新代次首帧能安装路由。
#[test]
fn replacement_primary_target_preserves_confirmed_switch() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let primary_mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, _primary_feed) =
        snapshot(&primary_mailbox, CursorCaptureMode::Excluded, 0, 1);
    let old_generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, old_generation, primary_snapshot.clone(),));
    let _ = wire(&registry, 1, old_generation, 1, 1);
    drain(&mut rx);
    assert!(registry.prepare_primary_display_switch(2, "SCK", old_generation, primary_snapshot,));

    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, _replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Embedded, 1, 2);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        2,
        replacement_generation,
        replacement_snapshot,
    ));
    assert!(registry.accepts_video_frame(2, replacement_generation));
    assert!(!registry.accepts_video_frame(2, old_generation));
    assert!(!registry.accepts_video_frame(1, old_generation));
    assert!(!registry.primary_cursor_route_needs_recovery(2));

    let outcome = wire_outcome(&registry, 2, replacement_generation, 2, 1);
    assert!(outcome.display_switched);
    assert_eq!(registry.primary_display_id(), Some(2));
    assert!(registry.accepts_video_frame(2, replacement_generation));
    assert!(!registry.accepts_video_frame(1, replacement_generation));
    assert!(!registry.primary_cursor_route_needs_recovery(2));
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("replacement target presentation");
    assert_eq!(update.capture_mode, CursorCaptureMode::Embedded);
    assert!(matches!(
        update.stream,
        CursorStreamScope::Display { display_id: 2, .. }
    ));
}

/// 待切屏期间到达的桌面本地模式变化在目标首帧安装后重放为 Excluded 捕获命令。
#[test]
fn pending_switch_replays_mode_change_on_target_first_frame() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, feed) = snapshot(&mailbox, CursorCaptureMode::Excluded, 0, 1);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, generation, primary_snapshot.clone()));
    let _ = wire(&registry, 1, generation, 1, 1);
    drain(&mut rx);

    let old_backend = FakeMode::new(CursorCaptureMode::Excluded);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);
    assert_eq!(old_backend.commands(), vec![CursorCaptureMode::Embedded]);
    feed.send_boundary(boundary(1, CursorCaptureMode::Embedded, 2));
    let _ = wire(&registry, 1, generation, 2, 2);
    drain(&mut rx);
    assert!(registry.prepare_primary_display_switch(2, "SCK", generation, primary_snapshot,));

    registry.set_requested_mode(CursorMode::DesktopLocal);
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);
    assert_eq!(
        old_backend.commands(),
        vec![CursorCaptureMode::Embedded],
        "切屏待确认期间不得对旧屏发送延迟命令"
    );

    let outcome = wire_outcome(&registry, 2, generation, 2, 10);
    assert!(outcome.display_switched);
    assert!(outcome.needs_capture_reconcile);
    let live_target = FakeMode::new(CursorCaptureMode::Embedded);
    let _ = registry.apply_runner_cursor_mode(2, generation, &live_target);
    assert_eq!(live_target.commands(), vec![CursorCaptureMode::Excluded]);
}

/// 待切屏期间进入隐私态后，目标首帧安装触发重放并把捕获形态切换为 Excluded。
#[test]
fn pending_switch_replays_privacy_policy_on_target_first_frame() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, _feed) = snapshot(&mailbox, CursorCaptureMode::Embedded, 0, 1);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, generation, primary_snapshot.clone()));
    let _ = wire(&registry, 1, generation, 1, 1);
    drain(&mut rx);
    let old_backend = FakeMode::new(CursorCaptureMode::Embedded);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);
    assert!(old_backend.commands().is_empty());
    assert!(registry.prepare_primary_display_switch(2, "SCK", generation, primary_snapshot,));

    assert!(registry.set_privacy_active(true));
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);
    assert!(old_backend.commands().is_empty());

    let outcome = wire_outcome(&registry, 2, generation, 1, 10);
    assert!(outcome.display_switched);
    assert!(outcome.needs_capture_reconcile);
    let live_target = FakeMode::new(CursorCaptureMode::Embedded);
    let _ = registry.apply_runner_cursor_mode(2, generation, &live_target);
    assert_eq!(live_target.commands(), vec![CursorCaptureMode::Excluded]);
}

/// 替换同一主屏代次退役尚未提交的 prepared 预留，新代次首帧必须能重新预留并出版。
#[test]
fn replacement_retires_uncommitted_preparation_before_new_frame() {
    let registry = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (old_generation, old_feed) = attach(&registry, 1, &mailbox, CursorCaptureMode::Excluded);
    let _ = wire(&registry, 1, old_generation, 1, 1);
    drain(&mut rx);
    old_feed.send_boundary(boundary(1, CursorCaptureMode::Embedded, 2));
    assert!(registry.prepare_wire_frame(1, old_generation, 2));

    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Embedded, 1, 2);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        1,
        replacement_generation,
        replacement_snapshot,
    ));
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("primary stream");
        assert_eq!(stream.prepared_wire_frame_seq, None);
        assert_eq!(stream.prepared_wire_generation, 0);
        assert!(stream.prepared_wire_boundaries.is_empty());
    }
    // 旧代次迟到取消必须是无害空操作，不得清除新代次随后建立的预留。
    registry.cancel_wire_frame(1, old_generation, 2);
    replacement_feed.send_boundary(boundary(2, CursorCaptureMode::Excluded, 3));
    let outcome = wire_outcome(&registry, 1, replacement_generation, 3, 52);
    assert!(!outcome.backpressured);
    let updates = presentations(&drain(&mut rx));
    let latest = updates.last().expect("replacement boundary published");
    assert_eq!(latest.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(latest.effective_from_frame_seq, 52);
}
