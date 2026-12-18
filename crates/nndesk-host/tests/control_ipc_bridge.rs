//! 无头系统服务被控端控制面命名管道桥接端到端集成测试：
//! 验证 `GetSnapshot`、`RotatePin`、`UpdateConfig` 与首次 `AdoptAndSync` 触发重启及种子持久化闭环。
//!
//! @author kongweiguang

mod control_ipc_wire;

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use nndesk_application::{AssistAuthMode, ShutdownDeadline};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    control_ipc::{IDENTITY_ADOPTED_MARKER_FILENAME, execute_control_request},
};
use nndesk_infrastructure::{
    DataDirLayout, HostAssistAuthModeDto, HostHardwareCodecModeDto, HostServiceAdoptPayload,
    HostServiceConfigPatch, HostServiceRequest, HostServiceResponse, LocalSealedKeyFileProvider,
    encode_host_secret_b64,
};
use tempfile::tempdir;

static CONTROL_IPC_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

#[tokio::test]
async fn control_ipc_handles_snapshot_rotate_pin_update_config_and_adopt_restart() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start headless host");
    let orig_ep = host.local_endpoint_id();

    let (resp, restart) = execute_control_request(&host, HostServiceRequest::GetSnapshot).await;
    assert!(!restart);
    let snap = match resp {
        HostServiceResponse::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(snap.endpoint_id, orig_ep);
    assert!(!snap.identity_adopted);
    assert_eq!(snap.current_pin.len(), 6);

    let (pin_resp, restart) = execute_control_request(&host, HostServiceRequest::RotatePin).await;
    assert!(!restart);
    let rotated_pin = match pin_resp {
        HostServiceResponse::PinRotated { pin } => pin,
        other => panic!("expected PinRotated, got {other:?}"),
    };
    assert_eq!(rotated_pin.len(), 6);

    let (upd_resp, restart) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            device_name: Some("Adopted-Workstation".to_owned()),
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            allow_file_transfer: Some(false),
            unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(encode_host_secret_b64(
                b"secret-pass-999",
            )),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert!(!restart);
    assert_eq!(upd_resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::Both);

    let (snap2, _) = execute_control_request(&host, HostServiceRequest::GetSnapshot).await;
    let snap2 = match snap2 {
        HostServiceResponse::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(snap2.host_name, "Adopted-Workstation");
    assert!(!snap2.allow_file_transfer);
    assert_eq!(snap2.current_pin, rotated_pin);

    // 首次身份移交新 32 字节种子 -> 写入 Vault + 标记文件并请求 Worker 优雅重启
    let adopted_seed = [0x42u8; 32];
    let (adopt_resp, should_restart) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch {
                device_name: Some("Adopted-Final".to_owned()),
                ..HostServiceConfigPatch::default()
            },
        }),
    )
    .await;
    assert_eq!(adopt_resp, HostServiceResponse::AdoptedRestarting);
    assert!(should_restart);
    assert!(dir.path().join(IDENTITY_ADOPTED_MARKER_FILENAME).is_file());
    let stored = host
        .identity_store()
        .load_seed()
        .await
        .expect("load adopted seed")
        .expect("seed present");
    assert_eq!(*stored, adopted_seed);

    // 幂等重复 AdoptAndSync 同一把种子不再触发重启
    let (adopt_again, should_restart_again) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch::default(),
        }),
    )
    .await;
    assert!(!should_restart_again);
    assert!(matches!(adopt_again, HostServiceResponse::Snapshot(_)));

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

#[tokio::test]
async fn control_ipc_preserves_security_prefs_across_partial_patches_and_cold_restart() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_host::host_prefs::HostRuntimePrefs;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host #1");

    // 显式收紧策略：关闭同账号免密、关闭文件传输、仅允许无人值守密码，并设置首选虚拟屏
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
            allow_file_transfer: Some(false),
            allow_same_account: Some(false),
            unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(encode_host_secret_b64(
                b"strict-pass-42",
            )),
            preferred_virtual_display: nndesk_infrastructure::PatchValue::Set("mtt_vdd".to_owned()),
            hardware_codec_enabled: Some(false),
            keep_virtual_displays_on_disconnect: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);

    // 随后发送不含 allow_same_account 的增量更新（如仅改名）绝不能将 allow_same_account 覆写回 true！
    let (resp2, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            device_name: Some("Renamed-Host".to_owned()),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp2, HostServiceResponse::Ok);

    let saved_prefs = HostRuntimePrefs::load_from_root(dir.path());
    assert!(!saved_prefs.allow_same_account);
    assert!(!saved_prefs.allow_file_transfer);
    assert_eq!(
        saved_prefs.assist_auth_mode,
        Some(HostAssistAuthModeDto::UnattendedOnly)
    );
    assert_eq!(
        saved_prefs.preferred_virtual_display.as_deref(),
        Some("mtt_vdd")
    );
    assert!(
        !saved_prefs.hardware_codec_enabled,
        "部分配置补丁不得将已落盘的 hardware_codec_enabled = false 覆写回 true"
    );
    assert!(
        saved_prefs.keep_virtual_displays_on_disconnect,
        "部分配置补丁不得将已落盘的 keep_virtual_displays_on_disconnect = true 覆写回 false"
    );

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host #1");

    // 模拟 AdoptAndSync 重启或远端电脑重启未登录：冷启动新实例应 100% 恢复全部收紧的安全策略！
    let mut cfg2 = HeadlessHostConfig::production(layout.clone(), true);
    cfg2.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg2.displays_override = Some(Vec::new());
    let host2 = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg2)
        .await
        .expect("start host #2");

    assert_eq!(host2.assist_auth_mode(), AssistAuthMode::UnattendedOnly);
    let (snap_resp, _) = execute_control_request(&host2, HostServiceRequest::GetSnapshot).await;
    let snap = match snap_resp {
        HostServiceResponse::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert!(!snap.allow_file_transfer);
    assert_eq!(snap.host_name, "Renamed-Host");

    host2
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host #2");
}

async fn receive_snapshot(
    host: &Arc<HeadlessHostRuntime>,
) -> nndesk_infrastructure::HostServiceSnapshot {
    let (resp, restart) = execute_control_request(host, HostServiceRequest::GetSnapshot).await;
    assert!(!restart);
    match resp {
        HostServiceResponse::Snapshot(snapshot) => *snapshot,
        other => panic!("expected Snapshot, got {other:?}"),
    }
}

/// P1-10：确定性轮询等待后台硬编探测完成。
/// 由于硬编探测已解耦为后台任务（最长 15s），测试不能再假设 UpdateConfig 返回后状态立即可用。
/// 本函数在快照之间仅 `yield_now`，直到 `predicate` 满足或有界超时，
/// 不用固定 sleep 猜测后台探测时序，同时允许探测任务在同运行时取得执行权。
async fn wait_for_codec_state(
    host: &Arc<HeadlessHostRuntime>,
    predicate: impl Fn(&nndesk_infrastructure::HostHardwareCodecDto) -> bool,
    timeout: Duration,
) -> nndesk_infrastructure::HostHardwareCodecDto {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snap = receive_snapshot(host).await;
        if let Some(hw) = snap.hardware_codec.as_ref()
            && predicate(hw)
        {
            return hw.clone();
        }
        if tokio::time::Instant::now() >= deadline {
            let snap = receive_snapshot(host).await;
            panic!(
                "等待硬编状态收敛超时（{:?}），最终状态：{:?}",
                timeout, snap.hardware_codec
            );
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn control_ipc_publishes_hardware_codec_dto_across_toggle_and_reprobe() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let startup = receive_snapshot(&host).await;
    let startup_hw = startup
        .hardware_codec
        .expect("启动快照必须携带硬件编解码权威 DTO");
    assert!(startup_hw.user_enabled);
    assert!(matches!(
        startup_hw.mode,
        HostHardwareCodecModeDto::Active | HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    ));
    assert_eq!(
        host.effective_session_prefer_hardware_encoder(),
        startup_hw.hw_encoder
    );

    // 关闭用户开关：服务必须立即发布 DisabledByUser 并关闭硬编偏好与对外能力。
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let disabled = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("关闭后快照必须携带 DTO");
    assert_eq!(disabled.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert!(!disabled.user_enabled);
    assert!(!disabled.hw_encoder);
    assert!(!host.effective_session_prefer_hardware_encoder());

    // 重新开启：保持非强制探测并发布与真实探针能力一致的状态。
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let enabled = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("开启后快照必须携带 DTO");
    assert!(enabled.user_enabled);
    assert!(!matches!(
        enabled.mode,
        HostHardwareCodecModeDto::DisabledByUser | HostHardwareCodecModeDto::DisabledByEnvOrCli
    ));
    assert_eq!(
        host.effective_session_prefer_hardware_encoder(),
        enabled.hw_encoder
    );

    // 强制重测：返回 Ok，成功后快照必须立即刷新且保持策略一致。
    let (resp, _) = execute_control_request(&host, HostServiceRequest::ReprobeHardwareCodecs).await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let reprobed = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("重测后快照必须携带 DTO");
    assert!(reprobed.user_enabled);
    assert_ne!(reprobed.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert_eq!(
        host.effective_session_prefer_hardware_encoder(),
        reprobed.hw_encoder
    );

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

#[tokio::test]
async fn control_ipc_preserves_configured_policy_disable_in_dto_and_reprobe() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    cfg.prefer_hardware_encoder = false;

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");
    let startup = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("启动快照必须携带 DTO");
    assert_eq!(startup.mode, HostHardwareCodecModeDto::DisabledByPolicy);
    assert!(!startup.hw_encoder);
    assert!(startup.user_enabled);
    assert!(!host.effective_session_prefer_hardware_encoder());

    let (resp, _) = execute_control_request(&host, HostServiceRequest::ReprobeHardwareCodecs).await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let reprobed = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("重测后快照必须携带 DTO");
    assert_eq!(reprobed.mode, HostHardwareCodecModeDto::DisabledByPolicy);
    assert!(!reprobed.hw_encoder);
    assert!(!host.effective_session_prefer_hardware_encoder());

    // 即便用户偏好开关变化，启动配置禁用仍必须保持最高优先级。
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let off = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("关闭后快照必须携带 DTO");
    assert_eq!(off.mode, HostHardwareCodecModeDto::DisabledByPolicy);
    assert!(!off.user_enabled);
    assert!(!host.effective_session_prefer_hardware_encoder());

    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    let on = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("开启后快照必须携带 DTO");
    assert_eq!(on.mode, HostHardwareCodecModeDto::DisabledByPolicy);
    assert!(on.user_enabled);
    assert!(!host.effective_session_prefer_hardware_encoder());

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

#[tokio::test]
async fn control_ipc_serializes_concurrent_codec_mutations_and_never_resurrects_disabled_state() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let disable = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    );
    let reprobe = execute_control_request(&host, HostServiceRequest::ReprobeHardwareCodecs);
    let ((disable_resp, _), (reprobe_resp, _)) = tokio::join!(disable, reprobe);
    assert_eq!(disable_resp, HostServiceResponse::Ok);
    assert_eq!(reprobe_resp, HostServiceResponse::Ok);

    let final_hw = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("并发变更后快照必须携带 DTO");
    assert!(!final_hw.user_enabled);
    assert_eq!(final_hw.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert!(!final_hw.hw_encoder);
    assert!(!host.effective_session_prefer_hardware_encoder());

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// M2 回归：偏好落盘失败时内存、运行时偏好与外部行为均保持不变，解除阻塞后相同补丁可成功重试。
#[tokio::test]
async fn failed_prefs_persistence_leaves_runtime_unchanged_and_identical_retry_succeeds() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_host::host_prefs::HostRuntimePrefs;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let startup = receive_snapshot(&host).await;
    let startup_hw = startup
        .hardware_codec
        .clone()
        .expect("启动快照应包含硬件编解码状态");

    // 将偏好目标路径占为目录以稳定阻断原子替换。
    let prefs_path = HostRuntimePrefs::file_path(dir.path());
    if prefs_path.is_file() {
        std::fs::remove_file(&prefs_path).expect("remove existing prefs file");
    }
    std::fs::create_dir_all(&prefs_path).expect("create blocking directory");

    let patch = HostServiceConfigPatch {
        allow_file_transfer: Some(false),
        hardware_codec_enabled: Some(false),
        ..HostServiceConfigPatch::default()
    };
    let (failed, _) =
        execute_control_request(&host, HostServiceRequest::UpdateConfig(patch.clone())).await;
    assert!(
        matches!(failed, HostServiceResponse::Error { .. }),
        "偏好写入失败必须如实返回错误，实际为 {failed:?}"
    );

    let after_fail = receive_snapshot(&host).await;
    assert_eq!(after_fail.allow_file_transfer, startup.allow_file_transfer);
    let after_fail_hw = after_fail
        .hardware_codec
        .expect("失败后快照应包含硬件编解码状态");
    assert_eq!(after_fail_hw.user_enabled, startup_hw.user_enabled);
    assert_eq!(after_fail_hw.mode, startup_hw.mode);
    assert_eq!(after_fail_hw.hw_encoder, startup_hw.hw_encoder);
    assert_eq!(
        host.effective_session_prefer_hardware_encoder(),
        startup_hw.hw_encoder
    );

    std::fs::remove_dir(&prefs_path).expect("remove blocking directory");
    let (retried, _) =
        execute_control_request(&host, HostServiceRequest::UpdateConfig(patch)).await;
    assert_eq!(retried, HostServiceResponse::Ok);
    let retry_snap = receive_snapshot(&host).await;
    assert!(!retry_snap.allow_file_transfer);
    let retry_hw = retry_snap
        .hardware_codec
        .expect("重试成功快照应包含硬件编解码状态");
    assert!(!retry_hw.user_enabled);
    assert_eq!(retry_hw.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert!(!host.effective_session_prefer_hardware_encoder());
    let saved = HostRuntimePrefs::load_from_root(dir.path());
    assert!(!saved.allow_file_transfer);
    assert!(!saved.hardware_codec_enabled);
    let leftover_tmp = std::fs::read_dir(dir.path())
        .expect("list root")
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftover_tmp, "成功或失败后不得残留偏好临时文件");

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// M2 回归：无关偏好补丁与硬编开关补丁并发执行时，不得因共享临时文件竞争或丢失任一修改。
#[tokio::test]
async fn concurrent_unrelated_and_codec_prefs_patches_do_not_race_on_temp_file() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_host::host_prefs::HostRuntimePrefs;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let unrelated = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            allow_file_transfer: Some(false),
            allow_same_account: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    );
    let codec = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    );
    let ((unrelated_resp, _), (codec_resp, _)) = tokio::join!(unrelated, codec);
    assert_eq!(unrelated_resp, HostServiceResponse::Ok);
    assert_eq!(codec_resp, HostServiceResponse::Ok);

    let saved = HostRuntimePrefs::load_from_root(dir.path());
    assert!(!saved.allow_file_transfer);
    assert!(!saved.allow_same_account);
    assert!(!saved.hardware_codec_enabled);
    let snap = receive_snapshot(&host).await;
    assert!(!snap.allow_file_transfer);
    assert!(!snap.hardware_codec.expect("快照应含硬件状态").user_enabled);
    let leftover_tmp = std::fs::read_dir(dir.path())
        .expect("list root")
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftover_tmp, "并发保存后不得残留临时文件");

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// M4 回归：服务已处于 ProbeUnavailable 且用户偏好本为 true 时，显式 UpdateConfig(true) 仍必须触发一次非强制恢复探测。
#[tokio::test]
async fn explicit_enable_on_already_enabled_probe_unavailable_service_triggers_recovery_probe() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    nndesk_media::set_hardware_codec_driver_fault(None);
    nndesk_media::set_hardware_codec_disabled_by_cli(false);
    nndesk_media::set_hardware_codec_user_enabled(true);
    nndesk_media::clear_hardware_codec_probe_unavailable();
    nndesk_media::clear_admitted_native_nvenc_codecs();

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    nndesk_media::set_hardware_codec_probe_unavailable(
        "hardware_encoder_admission".to_owned(),
        "模拟临时探测超时".to_owned(),
    );
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let startup_hw = receive_snapshot(&host)
        .await
        .hardware_codec
        .expect("启动快照应含硬件状态");
    assert!(startup_hw.user_enabled);
    assert_eq!(startup_hw.mode, HostHardwareCodecModeDto::ProbeUnavailable);
    assert!(!host.effective_session_prefer_hardware_encoder());

    // 模拟临时故障已消除但尚未重新探测；已发布状态仍为 ProbeUnavailable。
    nndesk_media::clear_hardware_codec_probe_unavailable();
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    // P1-10：恢复探测已解耦为后台任务，确定性轮询等待状态收敛（零固定 sleep）。
    let recovered_hw = wait_for_codec_state(
        &host,
        |hw| hw.mode != HostHardwareCodecModeDto::ProbeUnavailable,
        Duration::from_secs(20),
    )
    .await;
    assert!(recovered_hw.user_enabled);
    assert_eq!(
        host.effective_session_prefer_hardware_encoder(),
        recovered_hw.hw_encoder
    );

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    nndesk_media::set_hardware_codec_driver_fault(None);
    nndesk_media::clear_hardware_codec_probe_unavailable();
    nndesk_media::clear_admitted_native_nvenc_codecs();
}

#[cfg(windows)]
#[tokio::test]
async fn control_ipc_named_pipe_end_to_end_triggers_restart_cancel() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_host::control_ipc::run_host_control_pipe_server;
    use nndesk_infrastructure::send_host_control_request;
    use tokio_util::sync::CancellationToken;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let pipe_name = format!(r"\\.\pipe\nndesk-test-ctrl-srv-{}", uuid::Uuid::new_v4());
    let restart_trigger = CancellationToken::new();
    let cancel = CancellationToken::new();

    let srv_handle = tokio::spawn({
        let pipe = pipe_name.clone();
        let h = Arc::clone(&host);
        let rt_trig = restart_trigger.clone();
        let c = cancel.clone();
        async move { run_host_control_pipe_server(&pipe, h, rt_trig, true, c).await }
    });

    // 以成功的真实 GetSnapshot 作为服务器就绪信号，失败时仅 yield，不用固定 sleep 猜测启动时序。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let resp = loop {
        match send_host_control_request(
            &pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(200),
        )
        .await
        {
            Ok(response) => break response,
            Err(err) if tokio::time::Instant::now() >= deadline => {
                panic!("ipc get snapshot: {err}");
            }
            Err(_) => tokio::task::yield_now().await,
        }
    };
    assert!(matches!(resp, HostServiceResponse::Snapshot(_)));

    let adopt_resp = send_host_control_request(
        &pipe_name,
        &HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x77u8; 32]),
            config: HostServiceConfigPatch::default(),
        }),
        Duration::from_secs(3),
    )
    .await
    .expect("ipc adopt");
    assert_eq!(adopt_resp, HostServiceResponse::AdoptedRestarting);

    tokio::time::timeout(Duration::from_secs(2), restart_trigger.cancelled())
        .await
        .expect("restart_trigger should fire after AdoptedRestarting");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_handle).await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}
