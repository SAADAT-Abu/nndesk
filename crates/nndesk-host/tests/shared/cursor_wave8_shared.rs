//! 桌面与无头宿主共用的副屏隔离、在途预留移交、延迟重放围栏与满队列初始呈现回归。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{ControlMessage, CursorCaptureMode, CursorMode, CursorStreamScope};
use nndesk_media::CursorMailbox;

use super::shared_contract::host_cursor::{CursorPublisher, HostCursorRegistry};
use super::shared_contract::{
    FakeMode, boundary, drain, next_generation, presentations, registry, snapshot, wire,
    wire_outcome,
};

/// 主屏 A→B 待确认期间不得拒绝或阻断无关副屏 C 的连续视频帧。
#[test]
fn subordinate_frames_survive_pending_primary_switch() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let primary_mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, _primary_feed) =
        snapshot(&primary_mailbox, CursorCaptureMode::Excluded, 0, 1);
    let primary_generation = next_generation();
    assert!(registry.attach_runner_with_generation(
        1,
        primary_generation,
        primary_snapshot.clone(),
    ));
    let _ = wire(&registry, 1, primary_generation, 1, 1);
    drain(&mut rx);

    let _ = registry.prepare_display(3, CursorMode::DesktopLocal, "SCK");
    let subordinate_mailbox = Arc::new(CursorMailbox::new());
    let (subordinate_snapshot, subordinate_feed) =
        snapshot(&subordinate_mailbox, CursorCaptureMode::Embedded, 0, 1);
    let subordinate_generation = next_generation();
    assert!(registry.attach_runner_with_generation(
        3,
        subordinate_generation,
        subordinate_snapshot,
    ));
    let _ = wire_outcome(&registry, 3, subordinate_generation, 1, 1);
    drain(&mut rx);

    subordinate_feed.send_boundary(boundary(1, CursorCaptureMode::Excluded, 2));
    let before = wire_outcome(&registry, 3, subordinate_generation, 2, 2);
    assert!(!before.display_switched);
    assert!(!before.backpressured);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("subordinate frame before switch");
    assert_eq!(update.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(update.effective_from_frame_seq, 2);

    assert!(registry.prepare_primary_display_switch(
        2,
        "SCK",
        primary_generation,
        primary_snapshot,
    ));
    assert!(registry.accepts_video_frame(3, subordinate_generation));
    assert!(!registry.accepts_video_frame(1, primary_generation));
    assert!(registry.accepts_video_frame(2, primary_generation));

    subordinate_feed.send_boundary(boundary(2, CursorCaptureMode::Embedded, 3));
    let during = wire_outcome(&registry, 3, subordinate_generation, 3, 3);
    assert!(registry.accepts_video_frame(3, subordinate_generation));
    assert!(!during.display_switched);
    assert!(!during.backpressured);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("subordinate frame during switch");
    assert_eq!(update.capture_mode, CursorCaptureMode::Embedded);
    assert_eq!(update.effective_from_frame_seq, 3);
    assert!(matches!(
        update.stream,
        CursorStreamScope::Display { display_id: 3, .. }
    ));

    let switched = wire_outcome(&registry, 2, primary_generation, 1, 10);
    assert!(switched.display_switched);
    assert_eq!(registry.primary_display_id(), Some(2));
    drain(&mut rx);

    assert!(registry.accepts_video_frame(3, subordinate_generation));
    subordinate_feed.send_boundary(boundary(3, CursorCaptureMode::Excluded, 4));
    let after = wire_outcome(&registry, 3, subordinate_generation, 4, 4);
    assert!(!after.display_switched);
    assert!(!after.backpressured);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("subordinate frame after switch");
    assert_eq!(update.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(update.effective_from_frame_seq, 4);
}

/// 被替换代次已成功传输的预留即使晚到 on_wire_frame，也必须保留边界并按 FIFO 出版。
#[test]
fn superseded_success_keeps_boundary_before_new_generation() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (old_snapshot, old_feed) = snapshot(&mailbox, CursorCaptureMode::Excluded, 0, 1);
    let old_generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, old_generation, old_snapshot,));
    let _ = wire(&registry, 1, old_generation, 1, 1);
    drain(&mut rx);
    old_feed.send_boundary(boundary(1, CursorCaptureMode::Embedded, 2));
    assert!(registry.prepare_wire_frame(1, old_generation, 2));

    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, _replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Excluded, 2, 3);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        1,
        replacement_generation,
        replacement_snapshot,
    ));
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("stream");
        assert_eq!(stream.prepared_wire_frame_seq, None);
        assert_eq!(stream.superseded_preparations.len(), 1);
    }

    let late = registry.on_wire_frame(1, old_generation, 2, 42);
    assert!(!late.backpressured);
    let old_update = presentations(&drain(&mut rx))
        .pop()
        .expect("old in-flight boundary published");
    assert_eq!(old_update.capture_mode, CursorCaptureMode::Embedded);
    assert_eq!(old_update.effective_from_frame_seq, 42);

    let replacement = wire_outcome(&registry, 1, replacement_generation, 3, 43);
    assert!(!replacement.backpressured);
    let new_update = presentations(&drain(&mut rx))
        .pop()
        .expect("replacement initial published after late old boundary");
    assert_eq!(new_update.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(new_update.effective_from_frame_seq, 43);
    assert!(new_update.epoch > old_update.epoch);
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("stream");
        assert!(stream.superseded_preparations.is_empty());
        assert!(stream.pending_initial_presentation.is_none());
    }
}

/// 重放标记在 runner 槽为空或身份不匹配时保持待命，仅匹配活实例执行后清除。
#[test]
fn reconcile_flag_survives_until_matching_live_runner_executes() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (primary_snapshot, feed) = snapshot(&mailbox, CursorCaptureMode::Excluded, 0, 1);
    let runner_identity = primary_snapshot.identity;
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, generation, primary_snapshot.clone(),));
    let _ = wire(&registry, 1, generation, 1, 1);
    drain(&mut rx);
    let old_backend = FakeMode::new(CursorCaptureMode::Excluded);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);
    feed.send_boundary(boundary(1, CursorCaptureMode::Embedded, 2));
    let _ = wire(&registry, 1, generation, 2, 2);
    drain(&mut rx);
    assert!(registry.prepare_primary_display_switch(2, "SCK", generation, primary_snapshot,));
    registry.set_requested_mode(CursorMode::DesktopLocal);
    let _ = registry.apply_runner_cursor_mode(1, generation, &old_backend);

    let outcome = wire_outcome(&registry, 2, generation, 2, 10);
    assert!(outcome.display_switched);
    assert!(outcome.needs_capture_reconcile);
    assert!(registry.has_pending_capture_reconcile());
    let live_target = FakeMode::new(CursorCaptureMode::Embedded);
    assert!(!registry.reconcile_primary_capture_with(
        2,
        generation,
        runner_identity.wrapping_add(999),
        &live_target,
    ));
    assert!(registry.has_pending_capture_reconcile());
    assert!(live_target.commands().is_empty());

    assert!(registry.reconcile_primary_capture_with(2, generation, runner_identity, &live_target,));
    assert_eq!(live_target.commands(), vec![CursorCaptureMode::Excluded]);
    assert!(!registry.has_pending_capture_reconcile());
}

/// 128 项已转发 FIFO 满载时，同屏替换运行器的初始呈现仍按序到达且零丢失。
#[test]
fn replacement_initial_survives_full_fifo_backlog() {
    let registry = registry("DXGI", true);
    let (publisher, mut rx) = CursorPublisher::channel(1);
    registry.attach_publisher(publisher.clone());
    let mailbox = Arc::new(CursorMailbox::new());
    let (old_snapshot, old_feed) = snapshot(&mailbox, CursorCaptureMode::Excluded, 0, 1);
    let old_generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, old_generation, old_snapshot,));
    publisher
        .try_reserve()
        .expect("fill sole publisher slot")
        .send(ControlMessage::Ping {
            seq: 777,
            client_ts_us: 0,
        });
    for runner_seq in 1..=128u64 {
        if runner_seq > 1 {
            old_feed.send_boundary(boundary(
                runner_seq,
                CursorCaptureMode::Embedded,
                runner_seq,
            ));
        }
        let outcome = wire_outcome(&registry, 1, old_generation, runner_seq, runner_seq);
        assert!(outcome.backpressured);
    }
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("stream");
        assert_eq!(stream.publication.presentations.len(), 128);
    }

    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, _replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Separate, 128, 129);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        1,
        replacement_generation,
        replacement_snapshot,
    ));
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("stream");
        assert_eq!(stream.publication.presentations.len(), 128);
        let initial = stream
            .pending_initial_presentation
            .as_ref()
            .expect("replacement initial retained outside full FIFO");
        assert_eq!(initial.actual_mode, CursorCaptureMode::Separate);
    }
    let first_replacement = wire_outcome(&registry, 1, replacement_generation, 129, 129);
    assert!(first_replacement.backpressured);
    {
        let state = registry.lock();
        let stream = HostCursorRegistry::stream_ref(&state, 1).expect("stream");
        let initial = stream
            .pending_initial_presentation
            .as_ref()
            .expect("initial waits for capacity");
        assert_eq!(initial.wire_frame_seq, Some(129));
    }

    assert!(matches!(
        drain(&mut rx).as_slice(),
        [ControlMessage::Ping { seq: 777, .. }]
    ));
    let mut updates = Vec::new();
    for _ in 0..129 {
        publisher.notify_capacity();
        updates.extend(presentations(&drain(&mut rx)));
    }
    assert_eq!(updates.len(), 129);
    assert_eq!(updates[0].capture_mode, CursorCaptureMode::Excluded);
    for (index, update) in updates[..128].iter().enumerate() {
        assert_eq!(update.effective_from_frame_seq, (index + 1) as u64);
    }
    assert_eq!(updates[128].capture_mode, CursorCaptureMode::Separate);
    assert_eq!(updates[128].effective_from_frame_seq, 129);
    assert!(updates[128].epoch > updates[127].epoch);
}
