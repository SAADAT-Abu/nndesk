//! Windows 系统服务控制面命名管道 IPC 帧编解码、上限防护与本机命名管道回环集成测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_SDDL, HostAssistAuthModeDto, HostHardwareCodecDto, HostHardwareCodecModeDto,
    HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest, HostServiceSnapshot,
    MAX_HOST_CONTROL_IPC_FRAME_BYTES, PatchValue, decode_host_ipc_frame, decode_host_secret_b64,
    encode_host_ipc_frame, encode_host_secret_b64,
};

/// P0-04 回归测试：`PatchValue<T>` 三态（Unchanged/Clear/Set）经真实
/// `encode_host_ipc_frame -> decode_host_ipc_frame` 完整链路必须精准往返，
/// 且与旧版 `Option<Option<T>>` 线缆格式向后兼容（旧 `null` 解码为 `Clear`）。
#[test]
fn patch_value_tristate_roundtrip_through_real_ipc_frame_codec() {
    // Unchanged：字段必须从 JSON 中完全省略。
    let patch_unchanged = HostServiceConfigPatch::default();
    let json = serde_json::to_value(&patch_unchanged).expect("serialize unchanged");
    let obj = json.as_object().expect("object");
    assert!(!obj.contains_key("unattended_secret_b64"));
    assert!(!obj.contains_key("account_session_json"));
    assert!(!obj.contains_key("preferred_virtual_display"));
    assert!(!obj.contains_key("preferred_virtual_audio"));

    // Clear：必须编码为显式 null，且解码回 Clear（旧版 Some(None) 会丢失此语义）。
    let patch_clear = HostServiceConfigPatch {
        unattended_secret_b64: PatchValue::Clear,
        account_session_json: PatchValue::Clear,
        preferred_virtual_display: PatchValue::Clear,
        preferred_virtual_audio: PatchValue::Clear,
        ..HostServiceConfigPatch::default()
    };
    let framed = encode_host_ipc_frame(&HostServiceRequest::UpdateConfig(patch_clear.clone()))
        .expect("encode clear patch");
    let decoded: HostServiceRequest = decode_host_ipc_frame(&framed).expect("decode clear patch");
    let HostServiceRequest::UpdateConfig(decoded_patch) = decoded else {
        panic!("expected UpdateConfig");
    };
    assert_eq!(decoded_patch.unattended_secret_b64, PatchValue::Clear);
    assert_eq!(decoded_patch.account_session_json, PatchValue::Clear);
    assert_eq!(decoded_patch.preferred_virtual_display, PatchValue::Clear);
    assert_eq!(decoded_patch.preferred_virtual_audio, PatchValue::Clear);
    // 线缆上 Clear 必须是显式 null（不是字段缺失）。UpdateConfig 为 internally-tagged 枚举，
    // 补丁字段与 "op" 同层扁平化。
    let raw_json: serde_json::Value = serde_json::from_slice(&framed[4..]).expect("parse raw json");
    assert!(
        raw_json
            .get("unattended_secret_b64")
            .is_some_and(|v| v.is_null())
    );
    assert!(
        raw_json
            .get("account_session_json")
            .is_some_and(|v| v.is_null())
    );

    // Set：必须精准往返非空值。
    let patch_set = HostServiceConfigPatch {
        unattended_secret_b64: PatchValue::Set("c2VjcmV0".to_owned()),
        account_session_json: PatchValue::Set("{\"token\":\"abc\"}".to_owned()),
        preferred_virtual_display: PatchValue::Set("mtt_vdd".to_owned()),
        preferred_virtual_audio: PatchValue::Set("vb_cable".to_owned()),
        ..HostServiceConfigPatch::default()
    };
    let framed = encode_host_ipc_frame(&HostServiceRequest::UpdateConfig(patch_set.clone()))
        .expect("encode set patch");
    let decoded: HostServiceRequest = decode_host_ipc_frame(&framed).expect("decode set patch");
    let HostServiceRequest::UpdateConfig(decoded_patch) = decoded else {
        panic!("expected UpdateConfig");
    };
    assert_eq!(
        decoded_patch.unattended_secret_b64,
        PatchValue::Set("c2VjcmV0".to_owned())
    );
    assert_eq!(
        decoded_patch.preferred_virtual_display,
        PatchValue::Set("mtt_vdd".to_owned())
    );

    // 向后兼容：旧版线缆 JSON（字段缺失 / 显式 null / 字符串）必须精准解码。
    let legacy_missing = r#"{"op":"update_config"}"#;
    let decoded: HostServiceRequest =
        serde_json::from_str(legacy_missing).expect("decode legacy missing");
    let HostServiceRequest::UpdateConfig(p) = decoded else {
        panic!("expected UpdateConfig");
    };
    assert_eq!(p.unattended_secret_b64, PatchValue::Unchanged);

    let legacy_null = r#"{"op":"update_config","unattended_secret_b64":null}"#;
    let decoded: HostServiceRequest =
        serde_json::from_str(legacy_null).expect("decode legacy null");
    let HostServiceRequest::UpdateConfig(p) = decoded else {
        panic!("expected UpdateConfig");
    };
    assert_eq!(p.unattended_secret_b64, PatchValue::Clear);

    let legacy_value = r#"{"op":"update_config","unattended_secret_b64":"b2xk"}"#;
    let decoded: HostServiceRequest =
        serde_json::from_str(legacy_value).expect("decode legacy value");
    let HostServiceRequest::UpdateConfig(p) = decoded else {
        panic!("expected UpdateConfig");
    };
    assert_eq!(p.unattended_secret_b64, PatchValue::Set("b2xk".to_owned()));
}

#[test]
fn host_ipc_frame_roundtrip_and_length_guards() {
    let seed = [0x5Au8; 32];
    let b64 = encode_host_secret_b64(&seed);
    assert_eq!(decode_host_secret_b64(&b64).expect("decode b64"), seed);

    let req = HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
        node_seed_b64: b64,
        config: HostServiceConfigPatch {
            device_name: Some("Office-PC".to_owned()),
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            allow_file_transfer: Some(true),
            allow_same_account: Some(true),
            ..HostServiceConfigPatch::default()
        },
    });
    let framed = encode_host_ipc_frame(&req).expect("encode request");
    let decoded: HostServiceRequest = decode_host_ipc_frame(&framed).expect("decode request");
    assert_eq!(decoded, req);

    // 0 长度与超 256KiB 长度帧必须 fail-closed 拒绝
    assert!(decode_host_ipc_frame::<HostServiceRequest>(&[0, 0, 0, 0]).is_err());
    let oversized_len = ((MAX_HOST_CONTROL_IPC_FRAME_BYTES + 1) as u32).to_le_bytes();
    assert!(decode_host_ipc_frame::<HostServiceRequest>(&oversized_len).is_err());
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;SY)"));
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;BA)"));
    assert!(HOST_CONTROL_PIPE_SDDL.contains("(A;;GA;;;IU)"));
}

#[test]
fn host_hardware_codec_dto_roundtrip_covers_all_modes_and_legacy_snapshot_compat() {
    let modes = [
        HostHardwareCodecModeDto::Active,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
        HostHardwareCodecModeDto::DisabledByUser,
        HostHardwareCodecModeDto::DisabledByEnvOrCli,
        HostHardwareCodecModeDto::DriverFaultFallback,
        HostHardwareCodecModeDto::ProbeUnavailable,
    ];
    for (index, mode) in modes.into_iter().enumerate() {
        let dto = HostHardwareCodecDto {
            mode,
            user_enabled: index % 2 == 0,
            hw_encoder: mode == HostHardwareCodecModeDto::Active,
            fault_code_hex: (mode == HostHardwareCodecModeDto::DriverFaultFallback)
                .then(|| "0xC0000094".to_owned()),
            fault_stage: (mode == HostHardwareCodecModeDto::DriverFaultFallback
                || mode == HostHardwareCodecModeDto::ProbeUnavailable)
                .then(|| "mf_hevc_encoder_format".to_owned()),
            fault_reason: (mode == HostHardwareCodecModeDto::DriverFaultFallback
                || mode == HostHardwareCodecModeDto::ProbeUnavailable)
                .then(|| "测试故障原因".to_owned()),
            fault_recorded_at_unix: (mode == HostHardwareCodecModeDto::DriverFaultFallback)
                .then_some(1_760_000_000),
            freshly_tripped_fault: mode == HostHardwareCodecModeDto::DriverFaultFallback,
        };
        let json = serde_json::to_string(&dto).expect("serialize dto");
        let decoded: HostHardwareCodecDto = serde_json::from_str(&json).expect("deserialize dto");
        assert_eq!(decoded, dto);
        let serialized_mode = serde_json::to_value(mode).expect("serialize mode");
        assert!(
            serialized_mode.as_str().is_some_and(|s| s.contains('_'))
                || mode == HostHardwareCodecModeDto::Active
        );
    }

    let endpoint_id = nndesk_domain::EndpointIdentity::parse("a".repeat(64)).expect("endpoint");
    let snapshot = HostServiceSnapshot {
        endpoint_id,
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Legacy-PC".to_owned(),
        current_pin: "123456".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: Some(HostHardwareCodecDto {
            mode: HostHardwareCodecModeDto::DriverFaultFallback,
            user_enabled: true,
            hw_encoder: false,
            fault_code_hex: Some("0xC0000094".to_owned()),
            fault_stage: Some("mf_hevc_encoder_format".to_owned()),
            fault_reason: Some("硬件编解码探测异常退出".to_owned()),
            fault_recorded_at_unix: Some(1_760_000_001),
            freshly_tripped_fault: true,
        }),
        config_revision: None,
    };
    let mut value = serde_json::to_value(&snapshot).expect("serialize snapshot");
    let back: HostServiceSnapshot =
        serde_json::from_value(value.clone()).expect("roundtrip snapshot");
    assert_eq!(back, snapshot);

    // 模拟旧版服务端快照（完全不含 hardware_codec 字段）应向后兼容反序列化为 None。
    value
        .as_object_mut()
        .expect("object")
        .remove("hardware_codec");
    let legacy: HostServiceSnapshot =
        serde_json::from_value(value).expect("deserialize legacy snapshot");
    assert!(legacy.hardware_codec.is_none());

    let without_codec = HostServiceSnapshot {
        hardware_codec: None,
        ..snapshot
    };
    let serialized = serde_json::to_string(&without_codec).expect("serialize none codec");
    assert!(!serialized.contains("hardware_codec"));
}

#[cfg(windows)]
#[tokio::test]
async fn host_control_named_pipe_roundtrip_succeeds_with_self_client_verification() {
    use std::time::Duration;

    use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, SessionId};
    use nndesk_infrastructure::{
        HostIncomingControllerDto, HostServiceResponse, HostServiceSnapshot,
        create_host_control_pipe_server, read_host_ipc_frame, send_host_control_request,
        verify_host_control_pipe_client, write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-host-ctrl-{}", uuid::Uuid::new_v4());
    let server = create_host_control_pipe_server(&pipe_name, true).expect("create server pipe");
    let expected_ep = EndpointIdentity::parse("a".repeat(64)).expect("valid ep");
    let expected_snap = HostServiceSnapshot {
        endpoint_id: expected_ep.clone(),
        direct_addrs: vec!["127.0.0.1:4567".to_owned()],
        relay_url: Some("https://relay.example.com".to_owned()),
        relay_connected: true,
        observed_public_addrs: 1,
        relay_last_error: None,
        host_name: "Test-Host".to_owned(),
        current_pin: "654321".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: vec![HostIncomingControllerDto {
            session_id: SessionId::new(),
            peer_endpoint: EndpointIdentity::parse("b".repeat(64)).expect("peer ep"),
            client_name: "MacBook".to_owned(),
            client_os: DeviceOs::MacOs,
            access_mode: AccessMode::FullControl,
            same_account: true,
            connected_secs: 12,
        }],
        hardware_codec: None,
        config_revision: None,
    };
    let snap_for_server = expected_snap.clone();

    let srv_task = tokio::spawn(async move {
        let mut pipe = server;
        pipe.connect().await.expect("accept pipe client");
        verify_host_control_pipe_client(&pipe, true).expect("verify self client");
        let req: HostServiceRequest = read_host_ipc_frame(&mut pipe)
            .await
            .expect("read req")
            .expect("some req");
        assert_eq!(req, HostServiceRequest::GetSnapshot);
        write_host_ipc_frame(
            &mut pipe,
            &HostServiceResponse::Snapshot(Box::new(snap_for_server)),
        )
        .await
        .expect("write resp");
    });

    let resp = send_host_control_request(
        &pipe_name,
        &HostServiceRequest::GetSnapshot,
        Duration::from_secs(3),
    )
    .await
    .expect("send request");
    srv_task.await.expect("server join");

    assert_eq!(resp, HostServiceResponse::Snapshot(Box::new(expected_snap)));
}
