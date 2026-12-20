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

/// 控制面用例共享进程级硬编护盾；锁守卫在获取和释放时均复位，防止真实探测或 panic 跨用例污染。
pub(crate) struct ControlIpcTestLock {
    inner: tokio::sync::Mutex<()>,
}

pub(crate) struct ControlIpcTestGuard<'a> {
    _inner: tokio::sync::MutexGuard<'a, ()>,
}

impl ControlIpcTestLock {
    fn new() -> Self {
        Self {
            inner: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) async fn lock(&self) -> ControlIpcTestGuard<'_> {
        let inner = self.inner.lock().await;
        reset_codec_guard();
        ControlIpcTestGuard { _inner: inner }
    }
}

impl Drop for ControlIpcTestGuard<'_> {
    fn drop(&mut self) {
        reset_codec_guard();
    }
}

/// 只重置测试替身可控的进程级状态，不修改调用方环境变量。
fn reset_codec_guard() {
    nndesk_media::set_hardware_codec_driver_fault(None);
    nndesk_media::set_hardware_codec_disabled_by_cli(false);
    nndesk_media::set_hardware_codec_user_enabled(true);
    nndesk_media::clear_hardware_codec_probe_unavailable();
    nndesk_media::set_guard_state_snapshot(
        nndesk_media::HardwareCodecGuardState::SoftwareOnlyNoHardware,
    );
    nndesk_media::clear_admitted_native_nvenc_codecs();
}

static CONTROL_IPC_TEST_LOCK: LazyLock<ControlIpcTestLock> = LazyLock::new(ControlIpcTestLock::new);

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
    assert_eq!(snap.assist_auth_mode, Some(HostAssistAuthModeDto::PinOnly));
    assert_eq!(snap.allow_same_account, Some(true));
    assert_eq!(snap.unattended_password_configured, Some(false));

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
    assert_eq!(snap2.assist_auth_mode, Some(HostAssistAuthModeDto::Both));
    assert_eq!(snap2.allow_same_account, Some(true));
    assert_eq!(snap2.unattended_password_configured, Some(true));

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

    // 未冷重启的旧 Worker 尽管已在 Vault 保存目标种子，其运行期 Endpoint 仍未切换，
    // 此时重复 AdoptAndSync 不得假冒 Snapshot（否则桌面端会在 validate_endpoint 直接被拒）。
    let (adopt_before_restart, should_restart_before_reboot) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch::default(),
        }),
    )
    .await;
    assert_eq!(adopt_before_restart, HostServiceResponse::AdoptedRestarting);
    assert!(should_restart_before_reboot);

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host before adopt restart");

    // 模拟 Session0Supervisor 用已落盘种子冷重启 Worker 后，幂等重复 AdoptAndSync 不再触发重启。
    let expected_ep =
        nndesk_infrastructure::endpoint_id_from_ed25519_seed(&adopted_seed).expect("expected ep");
    let mut restarted_cfg = HeadlessHostConfig::production(layout.clone(), true);
    restarted_cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    restarted_cfg.displays_override = Some(Vec::new());
    let restarted = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), restarted_cfg)
        .await
        .expect("start restarted headless host");
    assert_eq!(restarted.local_endpoint_id(), expected_ep);

    let (adopt_again, should_restart_again) = execute_control_request(
        &restarted,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&adopted_seed),
            config: HostServiceConfigPatch::default(),
        }),
    )
    .await;
    assert!(!should_restart_again);
    match adopt_again {
        HostServiceResponse::Snapshot(snap) => {
            assert_eq!(snap.endpoint_id, expected_ep);
            assert!(snap.identity_adopted);
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    restarted
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown restarted host");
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
    assert!(
        matches!(
            startup_hw.mode,
            HostHardwareCodecModeDto::Active | HostHardwareCodecModeDto::SoftwareOnlyNoHardware
        ),
        "unexpected startup hardware codec state: {startup_hw:?}"
    );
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

/// A-02 回归：高并发下 `GetSnapshot`/`build_snapshot` 与硬编偏好/结果发布交错执行，
/// 必须在有限时间内无 ABBA 死锁完成。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn build_snapshot_and_hardware_codec_publishing_never_deadlocks_under_concurrency() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_host::control_ipc::{apply_hardware_codec_reprobe_report, build_snapshot};
    use nndesk_media::{
        HardwareCodecGuardState, IsolatedCodecProbeOutcome, software_only_codec_probe_report,
    };

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    cfg.codec_probe_override = Some(Arc::new(|_| IsolatedCodecProbeOutcome {
        report: software_only_codec_probe_report(),
        guard_state: HardwareCodecGuardState::SoftwareOnlyNoHardware,
        freshly_tripped_fault: false,
    }));

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");

    let run = async {
        let mut tasks = Vec::new();
        for worker in 0..4 {
            let h = Arc::clone(&host);
            tasks.push(tokio::spawn(async move {
                for step in 0..60 {
                    let snap = build_snapshot(&h);
                    assert!(snap.config_revision.is_some());
                    if worker % 2 == 0 {
                        let enabled = step % 2 == 0;
                        let (resp, _) = execute_control_request(
                            &h,
                            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                                hardware_codec_enabled: Some(enabled),
                                ..HostServiceConfigPatch::default()
                            }),
                        )
                        .await;
                        assert_eq!(resp, HostServiceResponse::Ok);
                    } else if step % 4 == 0 {
                        let (resp, _) =
                            execute_control_request(&h, HostServiceRequest::ReprobeHardwareCodecs)
                                .await;
                        assert_eq!(resp, HostServiceResponse::Ok);
                    } else {
                        apply_hardware_codec_reprobe_report(
                            &h,
                            &software_only_codec_probe_report(),
                        );
                    }
                }
            }));
        }
        for task in tasks {
            task.await.expect("concurrent snapshot/codec task");
        }
    };

    // 完整保留 240 次交错操作；负载较高的 CI/WSL 可能超过旧的 10s 壁钟预算，
    // 因此使用有界的 30s 超时检测死锁，不减少并发量、不断言，也不忽略用例。
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("并发 build_snapshot 与硬编发布不得发生 ABBA 死锁");

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// A-04 回归：配置事务锁串行化并发 `UpdateConfig`、拒绝低修订，并在敏感字段预解码失败时不发生部分提交。
#[tokio::test]
async fn update_config_serializes_concurrent_versioned_writes_and_prevents_partial_commit() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_application::ports::storage::SettingsStore;
    use nndesk_domain::AccessPolicy;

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

    let build_full = |name: &str, rev: u64, secret_b64: String| HostServiceConfigPatch {
        device_name: Some(name.to_owned()),
        relay_policy: Some(nndesk_application::ports::transport::RelayPolicy::Disabled),
        access_policy: Some(AccessPolicy::default()),
        enable_lan_discovery: Some(false),
        assist_auth_mode: Some(HostAssistAuthModeDto::Both),
        allow_file_transfer: Some(true),
        allow_same_account: Some(true),
        unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(secret_b64),
        account_session_json: nndesk_infrastructure::PatchValue::Clear,
        preferred_virtual_display: nndesk_infrastructure::PatchValue::Clear,
        preferred_virtual_audio: nndesk_infrastructure::PatchValue::Clear,
        hardware_codec_enabled: Some(false),
        keep_virtual_displays_on_disconnect: Some(false),
        config_revision: Some(rev),
    };

    // 先提交有效 rev 5，确保后续低修订与非法输入都能对比校验。
    let (ok_resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(build_full(
            "Baseline-Host",
            5,
            encode_host_secret_b64(b"valid-secret"),
        )),
    )
    .await;
    assert_eq!(ok_resp, HostServiceResponse::Ok);

    // 非法 Base64 必须在预解码阶段被整份拒绝，绝不能把 "Poisoned-Name" 落盘到 settings.toml。
    let (bad_resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(build_full(
            "Poisoned-Name",
            6,
            "!!!not-valid-base64!!!".to_owned(),
        )),
    )
    .await;
    assert!(matches!(bad_resp, HostServiceResponse::Error { .. }));
    let snap = receive_snapshot(&host).await;
    assert_eq!(snap.host_name, "Baseline-Host");
    assert_eq!(snap.config_revision, Some(5));
    let persisted = host.settings_store().load().await.expect("load settings");
    assert_eq!(persisted.device_name, "Baseline-Host");

    // 低于当前 rev 5 的过期请求必须被拒绝。
    let (stale_resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(build_full(
            "Stale-Rev-Host",
            4,
            encode_host_secret_b64(b"valid-secret"),
        )),
    )
    .await;
    assert!(matches!(stale_resp, HostServiceResponse::Error { .. }));
    assert_eq!(receive_snapshot(&host).await.config_revision, Some(5));

    // 并发发送 rev 6 与 rev 7，事务锁串行执行后快照最终单调收敛至 rev 7。
    let f6 = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(build_full(
            "Concurrent-6",
            6,
            encode_host_secret_b64(b"secret-6"),
        )),
    );
    let f7 = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(build_full(
            "Concurrent-7",
            7,
            encode_host_secret_b64(b"secret-7"),
        )),
    );
    let _ = tokio::join!(f6, f7);
    let final_snap = receive_snapshot(&host).await;
    assert_eq!(final_snap.config_revision, Some(7));

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// A-09 回归：已登录云端且远端 HTTP 挂起不回包时，修改配置绝不阻塞 2s 控制面 IPC 或卡住修订确认。
#[tokio::test]
async fn signed_in_cloud_sync_does_not_block_ipc_when_cloud_http_hangs() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hanging cloud listener");
    let server_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let accepted_count = Arc::new(AtomicUsize::new(0));
    let accepted_clone = Arc::clone(&accepted_count);
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        let mut held_sockets = Vec::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    if let Ok((stream, _)) = res {
                        accepted_clone.fetch_add(1, Ordering::SeqCst);
                        // 故意保持连接打开且不发送任何 HTTP 响应，模拟远端服务器挂起。
                        held_sockets.push(stream);
                    }
                }
            }
        }
    });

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

    let session_json = serde_json::json!({
        "server_url": server_url,
        "username": "cloud-user",
        "token": "cloud-token",
        "relay_url": null
    })
    .to_string();

    let patch1 = HostServiceConfigPatch {
        device_name: Some("Cloud-Host-1".to_owned()),
        relay_policy: Some(nndesk_application::ports::transport::RelayPolicy::Disabled),
        access_policy: Some(nndesk_domain::AccessPolicy::default()),
        enable_lan_discovery: Some(false),
        assist_auth_mode: Some(HostAssistAuthModeDto::Both),
        allow_file_transfer: Some(true),
        allow_same_account: Some(true),
        unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
        account_session_json: nndesk_infrastructure::PatchValue::Set(session_json.clone()),
        preferred_virtual_display: nndesk_infrastructure::PatchValue::Clear,
        preferred_virtual_audio: nndesk_infrastructure::PatchValue::Clear,
        hardware_codec_enabled: Some(false),
        keep_virtual_displays_on_disconnect: Some(false),
        config_revision: Some(1),
    };

    let (resp1, _) = tokio::time::timeout(
        Duration::from_millis(1500),
        execute_control_request(&host, HostServiceRequest::UpdateConfig(patch1.clone())),
    )
    .await
    .expect("设置云端会话不得被挂起的云端 HTTP 阻塞超过 1.5s");
    assert_eq!(resp1, HostServiceResponse::Ok);

    // 紧接着修改非云端字段（allow_file_transfer），必须立即在 <1.5s 返回并确认 rev 2。
    let mut patch2 = patch1;
    patch2.allow_file_transfer = Some(false);
    patch2.config_revision = Some(2);
    let (resp2, _) = tokio::time::timeout(
        Duration::from_millis(1500),
        execute_control_request(&host, HostServiceRequest::UpdateConfig(patch2)),
    )
    .await
    .expect("修改普通配置不得被挂起的云端 HTTP 阻塞");
    assert_eq!(resp2, HostServiceResponse::Ok);

    let snap = receive_snapshot(&host).await;
    assert_eq!(snap.config_revision, Some(2));
    assert!(!snap.allow_file_transfer);

    let _ = stop_tx.send(());
    let _ = server_task.await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// 回归测试：验证 `GetSnapshot` 返回的 `HostServiceSnapshot` 正确回读
/// `assist_auth_mode`、`allow_same_account` 与 `unattended_password_configured`
/// （设置密码后为 `Some(true)`，清除密码后为 `Some(false)`）。
#[tokio::test]
async fn get_snapshot_reports_assist_auth_mode_allow_same_account_and_unattended_configured() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_infrastructure::PatchValue;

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

    // 初始状态：未设置无人值守密码，默认仅临时 PIN 与允许同账号控制
    let initial = receive_snapshot(&host).await;
    assert_eq!(
        initial.assist_auth_mode,
        Some(HostAssistAuthModeDto::PinOnly)
    );
    assert_eq!(initial.allow_same_account, Some(true));
    assert_eq!(initial.unattended_password_configured, Some(false));

    // 设置无人值守密码并关闭同账号控制、切换为 Both
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            allow_same_account: Some(false),
            unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"unattended-pass-1")),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);

    let after_set = receive_snapshot(&host).await;
    assert_eq!(
        after_set.assist_auth_mode,
        Some(HostAssistAuthModeDto::Both)
    );
    assert_eq!(after_set.allow_same_account, Some(false));
    assert_eq!(after_set.unattended_password_configured, Some(true));

    // 仅切换至 UnattendedOnly 与重新开启同账号控制，密码保持已配置状态
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
            allow_same_account: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);

    let after_mode = receive_snapshot(&host).await;
    assert_eq!(
        after_mode.assist_auth_mode,
        Some(HostAssistAuthModeDto::UnattendedOnly)
    );
    assert_eq!(after_mode.allow_same_account, Some(true));
    assert_eq!(after_mode.unattended_password_configured, Some(true));

    // 通过 PatchValue::Clear 清除无人值守密码并切回 PinOnly，必须回读为 Some(false)
    let (resp, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::PinOnly),
            unattended_secret_b64: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);

    let after_clear = receive_snapshot(&host).await;
    assert_eq!(
        after_clear.assist_auth_mode,
        Some(HostAssistAuthModeDto::PinOnly)
    );
    assert_eq!(after_clear.allow_same_account, Some(true));
    assert_eq!(after_clear.unattended_password_configured, Some(false));

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// 回归测试（DEFECT-08）：在异步 `HostCloudSyncManager::restore_saved_session`
/// 跨 `.await` 请求远端 `/api/v1/health` 期间并发触发 `clear_session()`，
/// 验证旧会话既不会在内存中复活，也不会被刷新后的元信息重新写回加密 Vault。
#[tokio::test]
async fn host_cloud_sync_restore_saved_session_does_not_resurrect_session_after_concurrent_clear() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_application::ports::storage::SecretVault;
    use nndesk_domain::AccessPolicy;
    use nndesk_host::cloud_sync::{
        HOST_ACCOUNT_SESSION_VAULT_KEY, HostCloudSyncManager, StoredHostAccountSession,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cloud health listener");
    let server_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let (health_arrived_tx, health_arrived_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_health_tx, release_health_rx) = tokio::sync::oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept health request");
        let mut req_buf = [0u8; 4096];
        let n = stream
            .read(&mut req_buf)
            .await
            .expect("read health request");
        let req_text = String::from_utf8_lossy(&req_buf[..n]);
        assert!(
            req_text.contains("/api/v1/health"),
            "预期首个请求为 /api/v1/health，实际：{req_text}"
        );

        // 通知测试主流程：restore_saved_session 已加载会话并正挂起于 health().await
        let _ = health_arrived_tx.send(());
        let _ = release_health_rx.await;

        let body = serde_json::json!({
            "status": "ok",
            "version": "1.0.0",
            "relay_url": "https://refreshed-relay.example.com",
            "embedded_relay_enabled": true,
            "registration_mode": "open",
            "relay_quic_port": 7842
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;
    });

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

    // 直接将冷启动待恢复的旧会话写入加密 Vault（不推进 session_generation）
    let saved_session = StoredHostAccountSession {
        server_url,
        username: "stale-user".to_owned(),
        token: "stale-token".to_owned(),
        relay_url: Some("https://old-relay.example.com".to_owned()),
        relay_quic_port: None,
        relay_stun_ports: None,
        relay_quic_cert_pem: None,
        nat_discovery: None,
    };
    let encoded_session = serde_json::to_vec(&saved_session).expect("encode saved session");
    host.vault()
        .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded_session)
        .await
        .expect("seed vault with saved session");

    let mgr = HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        AccessPolicy::default(),
        true,
        "Cloud-Race-Host".to_owned(),
    )
    .expect("create HostCloudSyncManager");
    assert!(!mgr.has_session());

    let restore_task = tokio::spawn({
        let mgr_clone = Arc::clone(&mgr);
        async move {
            mgr_clone.restore_saved_session().await;
        }
    });

    // 确认 restore_saved_session 已写入临时内存态并阻塞在 health().await 上
    tokio::time::timeout(Duration::from_secs(3), health_arrived_rx)
        .await
        .expect("等待 restore_saved_session 到达 health 请求超时")
        .expect("health_arrived_tx dropped");
    assert!(mgr.has_session());

    // 在 health().await 尚未返回时并发执行 clear_session()
    mgr.clear_session().await.expect("clear_session");
    assert!(!mgr.has_session());
    assert!(
        host.vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load vault after clear")
            .is_none(),
        "clear_session 后 Vault 中的会话必须已被删除"
    );

    // 放行 health 响应（返回变更的 relay_url），若缺少代次守卫则会触发写回与复活
    let _ = release_health_tx.send(());
    tokio::time::timeout(Duration::from_secs(4), restore_task)
        .await
        .expect("等待 restore_saved_session 退出超时")
        .expect("restore_task join");

    assert!(
        !mgr.has_session(),
        "并发 clear_session() 后，异步 restore_saved_session 不得复活内存中的旧会话"
    );
    assert!(
        host.vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load vault after restore")
            .is_none(),
        "并发 clear_session() 后，异步 restore_saved_session 不得将旧会话重新写回 Vault"
    );

    let _ = server_task.await;
    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// P1-01 回归测试：服务卸载清理必须同时重置 `host_runtime_prefs.json` 中的 `config_revision`，
/// 防止后续重装启动时从 rev 1 发起的 `AdoptAndSync` 被残留的高修订号拒绝。
#[tokio::test]
async fn uninstall_cleanup_resets_persisted_config_revision_so_reinstall_rev1_adopt_succeeds() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_application::ports::storage::SecretVault;
    use nndesk_domain::AccessPolicy;
    use nndesk_host::{
        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY,
        host_prefs::HostRuntimePrefs, service_runner::cleanup_service_state_for_layout,
    };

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

    let build_full = |rev: u64| HostServiceConfigPatch {
        device_name: Some("Reinstall-Test".to_owned()),
        relay_policy: Some(nndesk_application::ports::transport::RelayPolicy::Disabled),
        access_policy: Some(AccessPolicy::default()),
        enable_lan_discovery: Some(false),
        assist_auth_mode: Some(HostAssistAuthModeDto::Both),
        allow_file_transfer: Some(true),
        allow_same_account: Some(true),
        unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(encode_host_secret_b64(
            b"secret-before-uninstall",
        )),
        account_session_json: nndesk_infrastructure::PatchValue::Clear,
        preferred_virtual_display: nndesk_infrastructure::PatchValue::Clear,
        preferred_virtual_audio: nndesk_infrastructure::PatchValue::Clear,
        hardware_codec_enabled: Some(true),
        keep_virtual_displays_on_disconnect: Some(false),
        config_revision: Some(rev),
    };

    let (adopt_resp, _) = execute_control_request(
        &host,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x31u8; 32]),
            config: build_full(5),
        }),
    )
    .await;
    assert_eq!(adopt_resp, HostServiceResponse::AdoptedRestarting);
    assert!(dir.path().join(IDENTITY_ADOPTED_MARKER_FILENAME).is_file());
    assert_eq!(
        HostRuntimePrefs::load_from_root(dir.path()).config_revision,
        5
    );

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host #1");

    cleanup_service_state_for_layout(&layout).await;

    assert!(
        !dir.path().join(IDENTITY_ADOPTED_MARKER_FILENAME).exists(),
        "卸载清理必须移除 .identity_adopted 标记"
    );
    assert_eq!(
        HostRuntimePrefs::load_from_root(dir.path()).config_revision,
        0,
        "卸载清理必须重置持久化 config_revision 为 0"
    );

    // 模拟重装启动并由新桌面端以 rev = 1 发起 AdoptAndSync，绝不能被旧 rev 5 拒绝。
    let mut cfg2 = HeadlessHostConfig::production(layout.clone(), true);
    cfg2.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg2.displays_override = Some(Vec::new());
    let host2 = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg2)
        .await
        .expect("start reinstalled host #2");

    assert!(
        host2
            .vault()
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .expect("load secret")
            .is_none()
    );
    assert!(
        host2
            .vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load session")
            .is_none()
    );

    let (reinstall_adopt, should_restart) = execute_control_request(
        &host2,
        HostServiceRequest::AdoptAndSync(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x32u8; 32]),
            config: build_full(1),
        }),
    )
    .await;
    assert_eq!(reinstall_adopt, HostServiceResponse::AdoptedRestarting);
    assert!(should_restart);
    assert_eq!(receive_snapshot(&host2).await.config_revision, Some(1));

    host2
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host #2");
}

/// P1-04 回归测试：`UpdateConfig` 携带非法 `RelayPolicy`（如 `ftp://` 或空 `Custom` 列表）时，
/// 必须在落盘或提交修订前被预校验拦截并返回错误，绝不污染 `settings.toml` 或推进 `config_revision`。
#[tokio::test]
async fn update_config_rejects_invalid_relay_policy_before_persisting_or_bumping_revision() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_application::ports::{storage::SettingsStore, transport::RelayPolicy};
    use nndesk_domain::AccessPolicy;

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

    for invalid_policy in [
        RelayPolicy::Custom(vec!["ftp://bad-relay.example.com".to_owned()]),
        RelayPolicy::Custom(Vec::new()),
    ] {
        let (resp, _) = execute_control_request(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                device_name: Some("Should-Not-Persist".to_owned()),
                relay_policy: Some(invalid_policy),
                access_policy: Some(AccessPolicy::default()),
                enable_lan_discovery: Some(false),
                assist_auth_mode: Some(HostAssistAuthModeDto::PinOnly),
                allow_file_transfer: Some(true),
                allow_same_account: Some(true),
                unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
                account_session_json: nndesk_infrastructure::PatchValue::Clear,
                preferred_virtual_display: nndesk_infrastructure::PatchValue::Clear,
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::Clear,
                hardware_codec_enabled: Some(true),
                keep_virtual_displays_on_disconnect: Some(false),
                config_revision: Some(1),
            }),
        )
        .await;
        assert!(
            matches!(resp, HostServiceResponse::Error { .. }),
            "非法 RelayPolicy 必须返回 Error，实际为 {resp:?}"
        );
    }

    let snap = receive_snapshot(&host).await;
    assert_eq!(snap.config_revision, Some(0));
    assert_ne!(snap.host_name, "Should-Not-Persist");
    let persisted = host.settings_store().load().await.expect("load settings");
    assert_eq!(persisted.relay_policy, RelayPolicy::DefaultN0);
    assert_ne!(persisted.device_name, "Should-Not-Persist");

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

/// P1-04 回归测试：切换 `RelayPolicy` 时将端点重绑与旧端点 `close()` 从同步控制面 IPC 返回路径剥离，
/// 确保 `UpdateConfig` 在 2s IPC 超时预算内快速确认并持久化新策略。
#[tokio::test]
async fn relay_policy_switch_acks_within_ipc_budget_without_blocking_on_old_endpoint_close() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    use nndesk_application::ports::{storage::SettingsStore, transport::RelayPolicy};
    use nndesk_domain::AccessPolicy;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), false);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    cfg.enable_audio_capture = false;

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start non-loopback host");

    let target_policy = RelayPolicy::Custom(vec!["https://relay.example.com".to_owned()]);
    let (resp, _) = tokio::time::timeout(
        Duration::from_millis(1500),
        execute_control_request(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                device_name: Some("Relay-Switch-Host".to_owned()),
                relay_policy: Some(target_policy.clone()),
                access_policy: Some(AccessPolicy::default()),
                enable_lan_discovery: Some(false),
                assist_auth_mode: Some(HostAssistAuthModeDto::PinOnly),
                allow_file_transfer: Some(true),
                allow_same_account: Some(true),
                unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
                account_session_json: nndesk_infrastructure::PatchValue::Clear,
                preferred_virtual_display: nndesk_infrastructure::PatchValue::Clear,
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::Clear,
                hardware_codec_enabled: Some(false),
                keep_virtual_displays_on_disconnect: Some(false),
                config_revision: Some(1),
            }),
        ),
    )
    .await
    .expect("切换 RelayPolicy 不得被旧端点 close() 阻塞超过 1.5s");
    assert_eq!(resp, HostServiceResponse::Ok);

    let persisted = host.settings_store().load().await.expect("load settings");
    assert_eq!(persisted.relay_policy, target_policy);
    assert_eq!(receive_snapshot(&host).await.config_revision, Some(1));

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}
