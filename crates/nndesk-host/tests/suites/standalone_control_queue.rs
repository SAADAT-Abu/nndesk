//! 控制队列合并顺序回归：目录全量快照必须原位替换，始终排在同窗 `AppWindowStreamBound` 之前。
//!
//! @author kongweiguang

use super::*;

/// 构造一条目录快照消息，只需要能被识别为 `AppWindowCatalogUpdate`。
fn catalog(title: &str) -> nndesk_application::ControlMessage {
    nndesk_application::ControlMessage::AppWindowCatalogUpdate {
        windows: vec![nndesk_protocol::RemoteAppWindowDescriptor {
            window_id: 1,
            parent_window_id: None,
            app_id: "dbx".to_owned(),
            title: title.to_owned(),
            kind: nndesk_protocol::RemoteAppWindowKind::Main,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            stream_slot: Some(1),
            generation: 1,
            state: nndesk_protocol::RemoteAppWindowState::Streaming,
        }],
    }
}

/// 一段目录绑定消息，用于验证其相对目录的先后位置。
fn bound() -> nndesk_application::ControlMessage {
    nndesk_application::ControlMessage::AppWindowStreamBound {
        window_id: 1,
        stream_slot: 1,
        generation: 1,
        width: 800,
        height: 600,
        dpi_scale_percent: 100,
    }
}

/// 队满后的标题变更只能原位替换目录，绝不得把目录挪到绑定之后。
#[test]
fn catalog_update_stays_before_binding_after_coalescing() {
    let mut queue = VecDeque::new();
    coalesce_pending_control(&mut queue, catalog("旧标题"));
    coalesce_pending_control(&mut queue, bound());
    coalesce_pending_control(&mut queue, catalog("新标题"));

    let kinds: Vec<&'static str> = queue
        .iter()
        .map(|message| match message {
            nndesk_application::ControlMessage::AppWindowCatalogUpdate { .. } => "catalog",
            nndesk_application::ControlMessage::AppWindowStreamBound { .. } => "bound",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        vec!["catalog", "bound"],
        "目录必须原位替换并保持在绑定之前"
    );
    match &queue[0] {
        nndesk_application::ControlMessage::AppWindowCatalogUpdate { windows } => {
            assert_eq!(windows[0].title, "新标题");
        }
        other => panic!("首项必须是刷新后的目录快照，实际为 {other:?}"),
    }
}

/// 同一窗口的暂停通告也原位覆盖，不得因为重复通告把次序推到最后。
#[test]
fn pause_notice_replaces_in_place() {
    let mut queue = VecDeque::new();
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::FocusLost,
        },
    );
    coalesce_pending_control(&mut queue, bound());
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::Minimized,
        },
    );
    assert_eq!(queue.len(), 2);
    assert!(matches!(
        queue[0],
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            reason: nndesk_protocol::AppWindowPauseReason::Minimized,
            ..
        }
    ));
}
