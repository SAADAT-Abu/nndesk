//! Standalone app control wire regression. @author kongweiguang

use nndesk_protocol::*;

/// Locks the full window metadata, message numbers and feature bit; video frames still only
/// reference existing display slots.
#[test]
fn standalone_messages_round_trip() {
    let window = RemoteAppWindowDescriptor {
        window_id: 7,
        parent_window_id: Some(1),
        app_id: "editor".into(),
        title: "编辑".into(),
        kind: RemoteAppWindowKind::ModalDialog,
        x: -30,
        y: 24,
        width: 800,
        height: 600,
        dpi_scale_percent: 125,
        minimized: false,
        maximized: false,
        focused: true,
        stream_slot: Some(9),
        generation: 2,
        state: RemoteAppWindowState::Streaming,
    };
    let messages = [
        ControlMessage::SessionReconnectClaim {
            logical_session_id: uuid::Uuid::from_u128(42),
            session_generation: 5,
        },
        ControlMessage::GetAppIcons {
            paths: vec!["app.exe".into()],
        },
        ControlMessage::AppIconsResponse {
            icons: vec![AppIconPayload {
                path: "app.exe".into(),
                png_bytes: vec![1, 2, 3],
            }],
        },
        ControlMessage::AppLaunchOrAttach {
            request_id: 1,
            app_id: "editor".into(),
            executable_path: "app.exe".into(),
            args: vec!["file".into()],
            target_window_id: Some(7),
        },
        ControlMessage::AppLaunchResult {
            request_id: 1,
            status: AppLaunchStatus::Attached,
            windows: vec![window.clone()],
            message: None,
        },
        ControlMessage::AppWindowCatalogUpdate {
            windows: vec![window],
        },
        ControlMessage::AppWindowStreamBound {
            window_id: 7,
            stream_slot: 9,
            generation: 2,
            width: 800,
            height: 600,
            dpi_scale_percent: 125,
        },
        ControlMessage::AppWindowCommand {
            window_id: 7,
            generation: 2,
            command: RemoteAppWindowCommand::Resize {
                width: 500,
                height: 400,
                commit: true,
            },
        },
        ControlMessage::AppWindowInput {
            window_id: 7,
            stream_slot: 9,
            generation: 2,
            event: AppWindowInputEvent::ReleaseAll,
        },
        ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 2,
            reason: AppWindowPauseReason::Locked,
        },
        ControlMessage::AppCancelLaunch { request_id: 2 },
        ControlMessage::AppReattach {
            request_id: 3,
            app_id: "editor".into(),
            executable_path: "app.exe".into(),
        },
    ];
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 75);
    assert_eq!((FEAT_STANDALONE_APP, FEAT_APP_ICONS), (128, 256));
    assert_eq!(FEAT_STANDALONE_LIVE_PREVIEW, 1 << 11);
    assert_eq!(FEAT_STANDALONE_INPUT_EPOCH, 1 << 13);
    assert_ne!(KNOWN_FEATURE_BITS & FEAT_STANDALONE_INPUT_EPOCH, 0);
    let bits = KNOWN_FEATURE_BITS;
    assert_eq!(
        bits & FEAT_STANDALONE_LIVE_PREVIEW,
        FEAT_STANDALONE_LIVE_PREVIEW
    );
    for (index, message) in messages.into_iter().enumerate() {
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(wire[4], 56 + index as u8);
        assert_eq!(
            message.required_feature_bit(),
            if matches!(index, 1 | 2) {
                FEAT_APP_ICONS
            } else {
                FEAT_STANDALONE_APP
            }
        );
        assert_eq!(decode_control_frame(&wire).unwrap(), message);
    }
    assert!(try_decode_control_frame_tolerant(&[0, 0, 0, 1, 56]).is_err());
    assert_eq!(
        try_decode_control_frame_tolerant(&[0, 0, 0, 1, 76]).unwrap(),
        Some((None, 5))
    );
}

/// The new epoch input only appends wire tags; existing message numbers and fields stay unchanged.
#[test]
fn standalone_input_epoch_round_trips_as_append_only_extension() {
    let message = ControlMessage::AppWindowInputEpoch {
        window_id: 7,
        stream_slot: 9,
        generation: 2,
        input_epoch: 41,
        event: AppWindowInputEvent::ReleaseAll,
    };
    let wire = encode_control_frame(&message).unwrap();
    assert_eq!(wire[4], 73);
    assert_eq!(message.required_feature_bit(), FEAT_STANDALONE_INPUT_EPOCH);
    assert_eq!(decode_control_frame(&wire).unwrap(), message);
}

/// The standalone catalog appends protocol tags, ensuring requests and empty results never change
/// the existing wire layout.
#[test]
fn standalone_catalog_messages_round_trip() {
    assert_eq!(FEAT_STANDALONE_APP_CATALOG, 512);
    for (tag, message) in [
        (68, ControlMessage::ListStandaloneApps { request_id: 42 }),
        (
            69,
            ControlMessage::StandaloneApps {
                request_id: 42,
                apps: Vec::new(),
                error: Some("error".into()),
            },
        ),
    ] {
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(wire[4], tag);
        assert_eq!(message.required_feature_bit(), FEAT_STANDALONE_APP_CATALOG);
        assert_eq!(decode_control_frame(&wire).unwrap(), message);
    }
}

/// Builds an out-of-range postcard payload directly, ensuring a malicious peer cannot bypass the
/// sender-side budget.
#[test]
fn icon_limits_apply_in_both_directions() {
    for message in [
        ControlMessage::AppReattach {
            request_id: 1,
            app_id: "x".repeat(MAX_APP_PATH_BYTES + 1),
            executable_path: "app.exe".into(),
        },
        ControlMessage::GetAppIcons {
            paths: vec![String::new(); MAX_APP_ICONS + 1],
        },
        ControlMessage::GetAppIcons {
            paths: vec!["x".repeat(MAX_APP_PATH_BYTES + 1)],
        },
        ControlMessage::AppIconsResponse {
            icons: vec![AppIconPayload {
                path: "app".into(),
                png_bytes: vec![0; MAX_APP_ICON_BYTES + 1],
            }],
        },
    ] {
        assert!(encode_control_frame(&message).is_err());
        let payload = postcard::to_allocvec(&message).unwrap();
        let mut wire = (payload.len() as u32).to_be_bytes().to_vec();
        wire.extend(payload);
        assert!(try_decode_control_frame_tolerant(&wire).is_err());
    }
}
