//! 桌面与无头宿主共用的初始呈现移交与隐私重放身份围栏回归。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{CursorCaptureMode, CursorMode};
use nndesk_media::CursorMailbox;

use super::shared_contract::host_cursor::CursorPublisher;
use super::shared_contract::{
    FakeMode, drain, next_generation, presentations, registry, snapshot, wire, wire_outcome,
};

/// 被替换运行器的首个 initial 呈现（wire_runner_frame_seq=None）在传输成功后也不得丢失。
#[test]
fn superseded_initial_presentation_survives_replacement() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (initial_snapshot, _feed) = snapshot(&mailbox, CursorCaptureMode::Embedded, 0, 1);
    let old_generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, old_generation, initial_snapshot,));
    assert!(registry.prepare_wire_frame(1, old_generation, 1));

    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, _replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Excluded, 1, 2);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        1,
        replacement_generation,
        replacement_snapshot,
    ));
    {
        let state = registry.lock();
        let stream = super::shared_contract::host_cursor::HostCursorRegistry::stream_ref(&state, 1)
            .expect("stream");
        assert_eq!(stream.superseded_preparations.len(), 1);
        assert_eq!(stream.superseded_preparations[0].presentations.len(), 1);
    }

    let late = registry.on_wire_frame(1, old_generation, 1, 41);
    assert!(!late.backpressured);
    let update = presentations(&drain(&mut rx))
        .pop()
        .expect("old initial presentation published despite replacement");
    assert_eq!(update.capture_mode, CursorCaptureMode::Embedded);
    assert_eq!(update.effective_from_frame_seq, 41);

    let replacement = wire_outcome(&registry, 1, replacement_generation, 2, 42);
    assert!(!replacement.backpressured);
    let next = presentations(&drain(&mut rx))
        .pop()
        .expect("replacement initial follows old initial");
    assert_eq!(next.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(next.effective_from_frame_seq, 42);
    assert!(next.epoch > update.epoch);
}

/// 隐私重放只允许命中注册身份匹配的活运行器，退役实例不得接命令或清除待办。
#[test]
fn privacy_reconcile_ignores_retiring_runner_until_matching_instance() {
    let registry = registry("SCK", true);
    let (publisher, mut rx) = CursorPublisher::channel(16);
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (old_snapshot, _feed) = snapshot(&mailbox, CursorCaptureMode::Embedded, 0, 1);
    let old_generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, old_generation, old_snapshot.clone(),));
    let _ = wire(&registry, 1, old_generation, 1, 1);
    drain(&mut rx);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let retiring = FakeMode::new(CursorCaptureMode::Embedded);
    assert!(registry.reconcile_primary_capture_with(
        1,
        old_generation,
        old_snapshot.identity,
        &retiring,
    ));
    assert!(retiring.commands().is_empty());
    assert!(!registry.has_pending_capture_reconcile());

    registry.set_requested_mode(CursorMode::RemoteRendered);
    assert!(registry.has_pending_capture_reconcile());
    let replacement_mailbox = Arc::new(CursorMailbox::new());
    let (replacement_snapshot, _replacement_feed) =
        snapshot(&replacement_mailbox, CursorCaptureMode::Embedded, 1, 2);
    let replacement_generation = next_generation();
    assert!(registry.attach_primary_runner_with_generation(
        1,
        replacement_generation,
        replacement_snapshot.clone(),
    ));
    assert!(
        registry.has_pending_capture_reconcile(),
        "same-display replacement must not consume deferred reconciliation"
    );
    registry.set_privacy_active(true);

    assert!(!registry.reconcile_primary_capture_with(
        1,
        replacement_generation,
        old_snapshot.identity,
        &retiring,
    ));
    assert!(retiring.commands().is_empty());
    assert!(registry.has_pending_capture_reconcile());

    let live = FakeMode::new(CursorCaptureMode::Embedded);
    assert!(registry.reconcile_primary_capture_with(
        1,
        replacement_generation,
        replacement_snapshot.identity,
        &live,
    ));
    assert_eq!(live.commands(), vec![CursorCaptureMode::Excluded]);
    assert!(!registry.has_pending_capture_reconcile());
}
