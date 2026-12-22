//! Regression tests for merging, the confirmation cursor, snapshot reset and async wakeup of the
//! latest cursor state mailbox.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::media::{CursorInfo, CursorObservation};
use nndesk_domain::CursorCaptureMode;
use nndesk_media::{CursorMailbox, cursor_observation_from_info};
use nndesk_protocol::CursorShapeUpdate;

/// Builds a minimal legal RGBA cursor, whose pixel content also tells different shape identities
/// apart.
fn shape(shape_id: u64, visible: bool) -> CursorShapeUpdate {
    CursorShapeUpdate {
        shape_id,
        visible,
        width: 1,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![shape_id as u8, 2, 3, 255],
    }
}

/// Builds an observation with an explicitly controlled shape identity; `shape_id = 0` with no
/// bitmap means an old pure position update.
fn observation(x_norm: u16, visible: bool, shape_id: u64, with_shape: bool) -> CursorObservation {
    CursorObservation {
        x_norm,
        y_norm: 0,
        visible,
        shape_id,
        shape: with_shape.then(|| {
            Arc::new(nndesk_protocol::CursorBitmap {
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_pixels: vec![shape_id as u8, 2, 3, 255],
            })
        }),
        capture_mode: Some(CursorCaptureMode::Separate),
    }
}

#[test]
fn movement_coalesces_without_losing_pending_shape_or_visibility() {
    let mailbox = CursorMailbox::new();
    mailbox.publish(observation(1, true, 7, true));
    for x in 2..32 {
        mailbox.publish(observation(x, true, 0, false));
    }

    let latest = mailbox.take_pending().expect("latest dirty observation");
    assert_eq!(latest.x_norm, 31, "纯位置更新必须只保留最新值");
    assert_eq!(latest.shape_id, 7, "位置更新不得清空当前形状身份");
    assert!(latest.shape.is_some(), "尚未消费的形状位图必须保留");
    assert_eq!(mailbox.acked_seq(), mailbox.publish_seq());
    assert!(mailbox.take_pending().is_none());

    mailbox.publish(observation(32, false, 0, false));
    let hidden = mailbox.take_pending().expect("visibility transition");
    assert!(!hidden.visible);
    assert_eq!(hidden.shape_id, 7);
    assert!(hidden.shape.is_none(), "已交付形状不得随每个位置帧重复传输");

    mailbox.publish(observation(33, true, 7, true));
    let restored = mailbox.take_pending().expect("restore transition");
    assert!(
        restored.visible,
        "相同 shape_id 恢复显示也必须产生可见性迁移"
    );
    assert_eq!(restored.shape_id, 7);
}

#[test]
fn identity_without_bitmap_remains_pending_until_shape_arrives() {
    let mailbox = CursorMailbox::new();
    mailbox.publish(observation(1, true, 99, false));
    let identity_only = mailbox.take_pending().expect("identity update");
    assert_eq!(identity_only.shape_id, 99);
    assert!(identity_only.shape.is_none());
    assert!(
        mailbox.has_pending_shape_change(),
        "没有位图时不得把形状误标记为已交付"
    );
    assert!(
        mailbox.take_pending().is_none(),
        "同一 publish_seq 不得被重复消耗，即使位图仍未就绪"
    );

    mailbox.publish(observation(2, true, 99, true));
    let complete = mailbox.take_pending().expect("completed shape");
    assert!(complete.shape.is_some());
    assert!(!mailbox.has_pending_shape_change());
}

#[test]
fn snapshot_contains_cached_shape_and_reset_preserves_monotonic_sequence() {
    let mailbox = CursorMailbox::new();
    mailbox.publish(observation(10, true, 42, true));
    let before_take = mailbox.snapshot().expect("initial handshake snapshot");
    assert!(before_take.shape.is_some());
    assert_eq!(mailbox.acked_seq(), 0, "snapshot 不得消耗确认游标");

    let _ = mailbox.take_pending();
    let reconnect = mailbox.snapshot().expect("reconnect snapshot");
    assert!(reconnect.shape.is_some(), "重连快照必须包含缓存位图");

    let previous_seq = mailbox.publish_seq();
    mailbox.reset();
    assert!(mailbox.snapshot().is_none());
    assert!(mailbox.take_pending().is_none());
    assert!(mailbox.publish_seq() > previous_seq, "reset 不得让序号倒退");
    assert_eq!(mailbox.acked_seq(), mailbox.publish_seq());
}

#[tokio::test]
async fn notify_wakes_async_consumer_without_polling_loss() {
    let mailbox = Arc::new(CursorMailbox::new());
    let waiter_mailbox = Arc::clone(&mailbox);
    let waiter = tokio::spawn(async move { waiter_mailbox.wait_for_update(0).await });
    tokio::task::yield_now().await;
    mailbox.publish(CursorObservation::default());
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("notify timeout")
        .expect("waiter task");
}

#[test]
fn cursor_info_helper_normalizes_hotspot_coordinates_and_shape() {
    let info = CursorInfo {
        x: 50,
        y: -10,
        visible: true,
        shape_update: Some(shape(1234, true)),
    };
    let observation =
        cursor_observation_from_info(info, 101, 100, Some(CursorCaptureMode::Separate));
    assert_eq!(observation.x_norm, 32_768);
    assert_eq!(observation.y_norm, 0);
    assert_eq!(observation.shape_id, 1234);
    assert_eq!(observation.capture_mode, Some(CursorCaptureMode::Separate));
    let bitmap = observation.shape.expect("bitmap");
    assert_eq!((bitmap.width, bitmap.height), (1, 1));
    assert_eq!(bitmap.rgba_pixels, vec![0xD2, 2, 3, 255]);

    let hidden = cursor_observation_from_info(
        CursorInfo {
            x: i32::MAX,
            y: i32::MAX,
            visible: false,
            shape_update: Some(CursorShapeUpdate {
                shape_id: 77,
                visible: false,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_pixels: Vec::new(),
            }),
        },
        0,
        0,
        None,
    );
    assert_eq!((hidden.x_norm, hidden.y_norm), (0, 0));
    assert_eq!(hidden.shape_id, 77);
    assert!(hidden.shape.is_none());
}
