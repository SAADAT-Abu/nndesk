//! 扩展虚拟屏回执与拓扑乱序回归，直接调用会话私有登记逻辑，避免为测试暴露新接口。
//!
//! @author kongweiguang

use std::{collections::HashMap, time::Duration};

use nndesk_application::SystemControlKind;

use super::{
    BannerTone, DisplayDescriptor, Instant, SYSTEM_CONTROL_ACK_TIMEOUT, SystemControlAckTracker,
};
use crate::{
    bridge::SystemControlAck,
    session::{
        find_next_available_virtual_slot,
        topbar_tabs::{reconcile_session_slots, reconcile_snapshot_slots},
    },
};

/// 模拟没有可区分设备名的旧宿主，验证同名屏仍能按 ID 降级识别。
fn virtual_display(id: u16) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        is_virtual: true,
        is_primary: id == 7,
        ..DisplayDescriptor::default()
    }
}

/// 桌面宿主会复用独占屏回执类型，两个动作都须走真实回执分支。
fn ack(action: SystemControlKind, accepted: bool) -> SystemControlAck {
    SystemControlAck {
        action,
        accepted,
        detail: None,
    }
}

/// DXGI 按枚举顺序编号，原屏换号后仍须按设备名识别，不能把复用原 ID 的新屏排除。
#[test]
fn virtual_attach_tracks_device_names_across_dxgi_renumbering() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::new();
    let original = DisplayDescriptor {
        name: r"\\.\DISPLAY7".to_owned(),
        ..virtual_display(1)
    };
    let before = [original];
    tracker.begin_virtual_attach_at(0, &before, Instant::now());
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    let moved = DisplayDescriptor {
        name: r"\\.\display7".to_owned(),
        ..virtual_display(2)
    };
    let new_screen = DisplayDescriptor {
        name: r"\\.\DISPLAY8".to_owned(),
        ..virtual_display(1)
    };
    for snapshot in [&before[..], std::slice::from_ref(&moved), &before[..]] {
        reconcile_session_slots(snapshot, &mut slots, &mut tracker);
        assert!(slots.is_empty());
        assert!(tracker.has_any_pending());
    }
    let after = [new_screen, moved];
    reconcile_session_slots(&after, &mut slots, &mut tracker);
    assert_eq!(slots, HashMap::from([(1, 0)]));
    assert!(!tracker.has_any_pending());
}

/// 拔除第一屏后第二屏可能复用它的编号。下一次新建应复用已释放的槽位，不能覆盖还在使用的屏幕。
#[test]
fn virtual_attach_reuses_removed_slot_after_dxgi_compaction() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::new();
    let first = DisplayDescriptor {
        name: r"\\.\DISPLAY7".to_owned(),
        ..virtual_display(1)
    };
    let second = DisplayDescriptor {
        name: r"\\.\DISPLAY8".to_owned(),
        ..virtual_display(2)
    };
    let before = [first, second];
    let start = Instant::now();
    for slot in [0u8, 1] {
        let index = usize::from(slot);
        tracker.begin_virtual_attach_at(slot, &before[..index], start);
        tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
        reconcile_session_slots(&before[..=index], &mut slots, &mut tracker);
    }
    assert_eq!(slots, HashMap::from([(1, 0), (2, 1)]));
    tracker.begin_virtual_display_at(start);
    tracker.apply_ack(&ack(SystemControlKind::DetachVirtualDisplay, true));
    let remaining = [DisplayDescriptor {
        id: 1,
        ..before[1].clone()
    }];
    reconcile_snapshot_slots(&before, &remaining, &mut slots, &mut tracker);
    assert_eq!(slots, HashMap::from([(1, 1)]));
    let used: Vec<_> = slots.values().copied().collect();
    let free = find_next_available_virtual_slot(&remaining, &used, 3).unwrap();
    assert_eq!(free, 0);
    tracker.begin_virtual_attach_at(free, &remaining, start + Duration::from_secs(1));
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    let after = [
        remaining[0].clone(),
        DisplayDescriptor {
            name: r"\\.\DISPLAY9".to_owned(),
            ..virtual_display(2)
        },
    ];
    let attached = reconcile_snapshot_slots(&remaining, &after, &mut slots, &mut tracker);
    assert!(attached);
    assert_eq!(slots, HashMap::from([(1, 1), (2, 0)]));
    assert!(!tracker.has_any_pending());
}

/// 旧屏换号时应立即迁移原槽位，回执与拓扑无论谁先到，都只能提交一次新增屏。
#[test]
fn virtual_attach_remaps_tracked_slots_when_the_new_screen_reuses_an_id() {
    let before = [DisplayDescriptor {
        name: r"\\.\DISPLAY7".to_owned(),
        ..virtual_display(1)
    }];
    let after = [
        DisplayDescriptor {
            name: r"\\.\DISPLAY8".to_owned(),
            ..virtual_display(1)
        },
        DisplayDescriptor {
            id: 2,
            ..before[0].clone()
        },
    ];
    for topology_first in [true, false] {
        let mut tracker = SystemControlAckTracker::default();
        let mut slots = HashMap::from([(1, 0)]);
        tracker.begin_virtual_attach_at(1, &before, Instant::now());
        if topology_first {
            reconcile_snapshot_slots(&before, &after, &mut slots, &mut tracker);
            assert_eq!(slots, HashMap::from([(2, 0)]));
        }
        tracker.apply_ack(&ack(SystemControlKind::AttachVirtualDisplay, true));
        if topology_first {
            assert!(reconcile_session_slots(&after, &mut slots, &mut tracker));
        } else {
            assert!(!reconcile_session_slots(&before, &mut slots, &mut tracker));
            let attached = reconcile_snapshot_slots(&before, &after, &mut slots, &mut tracker);
            assert!(attached);
        }
        assert_eq!(slots, HashMap::from([(2, 0), (1, 1)]));
        assert!(!tracker.has_any_pending());
    }
}

/// 先到的拓扑已经改变旧屏编号，即使挂载失败也要保留旧设备的槽位，不能让新屏继承它。
#[test]
fn virtual_attach_failure_after_renumbering_keeps_the_confirmed_device() {
    let before = [DisplayDescriptor {
        name: r"\\.\DISPLAY7".to_owned(),
        ..virtual_display(1)
    }];
    let after = [
        DisplayDescriptor {
            name: r"\\.\DISPLAY8".to_owned(),
            ..virtual_display(1)
        },
        DisplayDescriptor {
            id: 2,
            ..before[0].clone()
        },
    ];
    for rejected in [true, false] {
        let mut tracker = SystemControlAckTracker::default();
        let mut slots = HashMap::from([(1, 0)]);
        let start = Instant::now();
        tracker.begin_virtual_attach_at(1, &before, start);
        reconcile_snapshot_slots(&before, &after, &mut slots, &mut tracker);
        if rejected {
            tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, false));
        } else {
            let expired = tracker.expire_stale_pending(start + SYSTEM_CONTROL_ACK_TIMEOUT);
            assert_eq!(expired.len(), 1);
        }
        reconcile_snapshot_slots(&after, &after, &mut slots, &mut tracker);
        assert_eq!(slots, HashMap::from([(2, 0)]));
        assert!(tracker.virtual_display_wait_message().is_none());
    }
}

/// 无名旧屏的编号可能被具名旧屏复用，不能按遍历顺序抢走已知设备，留下两个无名候选时须等待。
#[test]
fn virtual_attach_reserves_named_devices_before_id_fallback() {
    let unnamed = DisplayDescriptor {
        name: String::new(),
        ..virtual_display(1)
    };
    let named = DisplayDescriptor {
        name: r"\\.\DISPLAY7".to_owned(),
        ..virtual_display(2)
    };
    let ambiguous = [
        DisplayDescriptor {
            id: 1,
            ..named.clone()
        },
        DisplayDescriptor {
            id: 2,
            ..unnamed.clone()
        },
        DisplayDescriptor {
            id: 3,
            ..unnamed.clone()
        },
    ];
    let mut before = [unnamed.clone(), named.clone()];
    let resolved = [unnamed, named, ambiguous[2].clone()];
    for _ in 0..2 {
        let mut tracker = SystemControlAckTracker::default();
        let mut slots = HashMap::from([(1, 0), (2, 1)]);
        tracker.begin_virtual_attach_at(2, &before, Instant::now());
        tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
        assert!(!reconcile_snapshot_slots(
            &before,
            &ambiguous,
            &mut slots,
            &mut tracker
        ));
        assert_eq!(slots, HashMap::from([(1, 0), (2, 1)]));
        assert!(tracker.has_any_pending());
        reconcile_snapshot_slots(&ambiguous, &[], &mut slots, &mut tracker);
        assert_eq!(slots, HashMap::from([(1, 0), (2, 1)]));
        let attached = reconcile_snapshot_slots(&[], &resolved, &mut slots, &mut tracker);
        assert!(attached);
        assert_eq!(slots, HashMap::from([(1, 0), (2, 1), (3, 2)]));
        assert!(!tracker.has_any_pending());
        before.reverse();
    }
}

/// 空白名称没有设备身份信息，复用同一个空串不能把所有未命名屏都排除。
#[test]
fn virtual_attach_falls_back_to_ids_for_unnamed_displays() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::new();
    let mut displays = [virtual_display(7), virtual_display(8)];
    displays[0].name.clear();
    displays[1].name = "  ".to_owned();
    tracker.begin_virtual_attach_at(0, &displays[..1], Instant::now());
    tracker.apply_ack(&ack(SystemControlKind::AttachVirtualDisplay, true));
    reconcile_session_slots(&displays, &mut slots, &mut tracker);
    assert_eq!(slots, HashMap::from([(8, 0)]));
}

/// 还原未确认时即使收到临时空拓扑，也不能丢掉原槽位或被重复请求延长等待。
#[test]
fn virtual_attach_restore_keeps_slots_until_confirmation_and_allows_retry() {
    for rejected in [true, false] {
        let mut tracker = SystemControlAckTracker::default();
        let mut slots = HashMap::from([(7, 0)]);
        let start = Instant::now();
        tracker.begin_restore_displays_at(start);
        assert!(tracker.virtual_display_wait_message().is_some());
        tracker.begin_restore_displays_at(start + Duration::from_secs(1));
        assert_eq!(tracker.pending_restore_displays, Some(start));
        reconcile_snapshot_slots(&[virtual_display(7)], &[], &mut slots, &mut tracker);
        assert_eq!(slots, HashMap::from([(7, 0)]));
        let retry = start + SYSTEM_CONTROL_ACK_TIMEOUT;
        if rejected {
            let outcome = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, false));
            assert!(!outcome.displays_restored);
        } else {
            assert_eq!(tracker.expire_stale_pending(retry).len(), 1);
        }
        assert!(tracker.virtual_display_wait_message().is_none());
        tracker.begin_restore_displays_at(retry);
        assert_eq!(tracker.pending_restore_displays, Some(retry));
        assert!(
            tracker
                .apply_ack(&ack(SystemControlKind::RestoreDisplays, true))
                .displays_restored
        );
        assert!(tracker.virtual_display_wait_message().is_none());
    }
}

/// 重复旧拓扑不能抢绑无头主屏，拓扑先到也必须等回执后才提交最新快照。
#[test]
fn virtual_attach_ignores_existing_headless_display() {
    let before = [virtual_display(7)];
    let after = [virtual_display(7), virtual_display(8)];
    for topology_first in [true, false] {
        let mut tracker = SystemControlAckTracker::default();
        let mut slots = HashMap::new();
        let start = Instant::now();
        tracker.begin_virtual_attach_at(0, &before, start);
        reconcile_session_slots(&before, &mut slots, &mut tracker);
        if topology_first {
            reconcile_session_slots(&after, &mut slots, &mut tracker);
        }
        assert!(slots.is_empty());
        tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
        if !topology_first {
            reconcile_session_slots(&before, &mut slots, &mut tracker);
            assert!(slots.is_empty());
            assert!(tracker.has_any_pending());
        }
        assert!(reconcile_session_slots(&after, &mut slots, &mut tracker));
        assert_eq!(slots, HashMap::from([(8, 0)]));
        assert!(!tracker.has_any_pending());
        assert!(tracker.virtual_display_wait_message().is_none());
        assert!(!reconcile_session_slots(&after, &mut slots, &mut tracker));
        assert!(
            tracker
                .expire_stale_pending(start + SYSTEM_CONTROL_ACK_TIMEOUT)
                .is_empty()
        );
    }
}

/// 先到的静音超时与重复快照都不能缩短或延长等待，重试也不能被旧定时器取消。
#[test]
fn virtual_attach_ack_without_topology_still_expires() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::from([(8, 0)]);
    let before = [virtual_display(7), virtual_display(8)];
    let mute = Instant::now();
    let start = mute + Duration::from_secs(1);
    let deadline = start + SYSTEM_CONTROL_ACK_TIMEOUT;
    tracker.begin_host_mute_at(true, mute);
    tracker.begin_virtual_attach_at(1, &before, start);
    tracker.apply_ack(&ack(SystemControlKind::AttachVirtualDisplay, true));
    let other = tracker.expire_stale_pending(mute + SYSTEM_CONTROL_ACK_TIMEOUT);
    assert_eq!(other.len(), 1);
    assert_eq!(tracker.pending_virtual_display, Some(start));
    reconcile_session_slots(&before, &mut slots, &mut tracker);
    assert!(tracker.has_any_pending());
    let expired = tracker.expire_stale_pending(deadline);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].tone, BannerTone::Error);
    assert!(
        expired[0].message.contains("retry"),
        "{}",
        expired[0].message
    );
    assert!(!tracker.has_any_pending());
    assert!(tracker.pending_attach.is_none());
    assert_eq!(slots, HashMap::from([(8, 0)]));
    assert!(tracker.virtual_display_wait_message().is_none());
    let late = tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    assert!(!late.virtual_display_accepted);
    assert!(late.message.is_empty());

    let used: Vec<_> = slots.values().copied().collect();
    let slot = find_next_available_virtual_slot(&before, &used, 3).unwrap();
    assert_eq!(slot, 1);
    tracker.begin_virtual_attach_at(slot, &before, deadline);
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    assert!(
        tracker
            .expire_stale_pending(deadline + Duration::from_millis(50))
            .is_empty()
    );
    let after = [virtual_display(8), virtual_display(7), virtual_display(9)];
    reconcile_session_slots(&after, &mut slots, &mut tracker);
    assert_eq!(slots, HashMap::from([(8, 0), (9, 1)]));
    assert!(!tracker.has_any_pending());
}

/// 恢复物理屏会替代在途挂载，提示和新建入口须一同切换到恢复阶段并在回执后释放。
#[test]
fn virtual_attach_wait_follows_the_active_operation() {
    let mut tracker = SystemControlAckTracker::default();
    let start = Instant::now();
    tracker.begin_virtual_attach_at(0, &[], start);
    assert_eq!(
        tracker.virtual_display_wait_message(),
        Some("Waiting for the virtual display operation to be confirmed…")
    );
    let accepted = tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    assert_eq!(accepted.tone, BannerTone::Info);
    assert!(!accepted.message.contains("enabled"));
    assert_eq!(
        tracker.virtual_display_wait_message(),
        Some("Request confirmed, waiting for the new virtual display…")
    );
    tracker.begin_restore_displays_at(start + Duration::from_secs(1));
    assert!(tracker.pending_attach.is_none());
    assert_eq!(
        tracker.virtual_display_wait_message(),
        Some("Restoring displays, please wait…")
    );
    let restored = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, true));
    assert!(restored.displays_restored);
    assert!(tracker.virtual_display_wait_message().is_none());
    assert!(!tracker.has_any_pending());
}

/// 挂载已进入等待拓扑阶段，迟到的拔除回执及重复回执都不应覆盖提示或再次决定本次操作结果。
#[test]
fn virtual_attach_consumes_only_one_ack_while_waiting_for_topology() {
    let mut tracker = SystemControlAckTracker::default();
    let start = Instant::now();
    tracker.begin_virtual_attach_at(0, &[], start);
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    for late in [
        ack(SystemControlKind::DetachVirtualDisplay, true),
        ack(SystemControlKind::AttachVirtualDisplay, true),
        ack(SystemControlKind::VirtualDisplay, false),
    ] {
        let outcome = tracker.apply_ack(&late);
        assert!(outcome.message.is_empty());
        assert!(!outcome.virtual_display_accepted);
        assert_eq!(tracker.pending_virtual_display, Some(start));
    }
    let mut slots = HashMap::new();
    let after = [virtual_display(8)];
    assert!(reconcile_session_slots(&after, &mut slots, &mut tracker));
    assert_eq!(slots, HashMap::from([(8, 0)]));
}

/// 恢复请求超时后启动新挂载，旧恢复回执不能再清空槽位映射或取消新的等待。
#[test]
fn virtual_attach_survives_late_restore_ack() {
    let mut tracker = SystemControlAckTracker::default();
    let start = Instant::now();
    tracker.begin_restore_displays_at(start);
    let retry = start + SYSTEM_CONTROL_ACK_TIMEOUT;
    assert_eq!(tracker.expire_stale_pending(retry).len(), 1);
    tracker.begin_virtual_attach_at(0, &[], retry);
    let stale = tracker.apply_ack(&ack(SystemControlKind::RestoreDisplays, true));
    assert!(!stale.displays_restored);
    assert_eq!(tracker.pending_virtual_display, Some(retry));
    assert!(tracker.pending_attach.is_some());
}

/// 同一次快照出现多个候选屏时，枚举顺序不能决定槽位归属，须等候能唯一辨认的拓扑。
#[test]
fn virtual_attach_does_not_guess_between_multiple_new_displays() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::new();
    tracker.begin_virtual_attach_at(0, &[virtual_display(7)], Instant::now());
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, true));
    let ambiguous = [virtual_display(7), virtual_display(8), virtual_display(9)];
    reconcile_session_slots(&ambiguous, &mut slots, &mut tracker);
    assert!(slots.is_empty());
    assert!(tracker.has_any_pending());
    let resolved = [virtual_display(7), virtual_display(9)];
    reconcile_session_slots(&resolved, &mut slots, &mut tracker);
    assert_eq!(slots, HashMap::from([(9, 0)]));
    assert!(!tracker.has_any_pending());
}

/// 拒绝、缺失回执及断线换代都须撤销挂载，迟到拓扑不能复活已取消的槽位。
#[test]
fn virtual_attach_cancellation_discards_unconfirmed_topology() {
    let mut tracker = SystemControlAckTracker::default();
    let mut slots = HashMap::new();
    let start = Instant::now();
    let after = [virtual_display(8)];
    tracker.begin_virtual_attach_at(0, &[], start);
    reconcile_session_slots(&after, &mut slots, &mut tracker);
    tracker.apply_ack(&ack(SystemControlKind::VirtualDisplay, false));
    assert!(!tracker.has_any_pending());
    assert!(tracker.pending_attach.is_none());
    assert!(slots.is_empty());

    tracker.begin_virtual_attach_at(0, &[], start);
    assert_eq!(
        tracker
            .expire_stale_pending(start + SYSTEM_CONTROL_ACK_TIMEOUT)
            .len(),
        1
    );
    assert!(!tracker.has_any_pending());
    assert!(tracker.pending_attach.is_none());

    tracker.begin_virtual_attach_at(0, &[], start);
    tracker.apply_ack(&ack(SystemControlKind::AttachVirtualDisplay, true));
    tracker.clear_virtual_display();
    assert!(!tracker.has_any_pending());
    reconcile_session_slots(&after, &mut slots, &mut tracker);
    assert!(slots.is_empty());
    tracker.begin_virtual_attach_at(0, &[], start);
    tracker.reset_for_new_session();
    assert!(!tracker.has_any_pending());
    assert!(tracker.pending_attach.is_none());
}
