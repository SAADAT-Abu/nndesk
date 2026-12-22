//! 控制面真实帧编解码回归：鉴权清除、驱动 Clear、Vault 失败、原子替换与探测并发。
//!
//! @author kongweiguang

mod cloud_sync_and_policy;
mod codec_generation;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{AssistAuthMode, ShutdownDeadline, ports::storage::SecretVault};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    control_ipc::execute_control_request, host_prefs::HostRuntimePrefs,
};
use nndesk_infrastructure::{
    DataDirLayout, HostAssistAuthModeDto, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse, LocalSealedKeyFileProvider, PatchValue, SystemVirtualDisplayPort,
    decode_host_ipc_frame, encode_host_ipc_frame, encode_host_secret_b64,
};
use nndesk_protocol::{AuthMethod, AuthProof, compute_auth_proof_digest};
use tempfile::tempdir;

use super::CONTROL_IPC_TEST_LOCK;

/// 将请求真实编码成线缆帧再解码执行，避免测试旁路三态序列化或请求分发。
async fn execute_wire(
    host: &Arc<HeadlessHostRuntime>,
    request: HostServiceRequest,
) -> (HostServiceResponse, bool) {
    let framed = encode_host_ipc_frame(&request).expect("encode host IPC frame");
    let decoded: HostServiceRequest =
        decode_host_ipc_frame(&framed).expect("decode host IPC frame");
    assert_eq!(decoded, request, "线缆往返不得改变请求语义");
    execute_control_request(host, decoded).await
}

fn test_config(layout: &DataDirLayout) -> HeadlessHostConfig {
    let mut config = HeadlessHostConfig::production(layout.clone(), true);
    config.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    config.displays_override = Some(Vec::new());
    config
}

async fn shutdown(host: &Arc<HeadlessHostRuntime>) {
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
}

fn old_proof(secret: &[u8]) -> (EndpointIdentity, [u8; 32], AuthProof) {
    let peer = EndpointIdentity::parse("a".repeat(64)).expect("peer endpoint");
    let nonce = [0x11; 32];
    let client_nonce = [0x22; 16];
    let proof = AuthProof {
        method: AuthMethod::UnattendedPassword,
        proof_bytes: compute_auth_proof_digest(&nonce, &client_nonce, secret),
        client_nonce,
    };
    (peer, nonce, proof)
}

#[tokio::test]
async fn wire_clear_unattended_password_invalidates_old_proof_before_and_after_restart() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    config.assist_auth_mode = Some(AssistAuthMode::UnattendedOnly);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");
    let secret = b"old-unattended-pass";
    let access_policy = AccessPolicy {
        allow_unattended: true,
        ..AccessPolicy::default()
    };
    let (response, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            access_policy: Some(access_policy),
            assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
            unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(secret)),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(response, HostServiceResponse::Ok);
    let (peer, nonce, proof) = old_proof(secret);
    assert!(
        host.orchestrator()
            .verify_unattended_proof(&peer, &nonce, &proof, Utc::now()),
        "写入后旧 proof 应先通过，证明测试凭据有效"
    );

    let (cleared, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            unattended_secret_b64: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(cleared, HostServiceResponse::Ok);
    assert!(
        !host
            .orchestrator()
            .verify_unattended_proof(&peer, &nonce, &proof, Utc::now()),
        "Clear 后当前运行时必须立即拒绝旧 proof"
    );
    assert!(
        host.vault()
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .expect("load cleared secret")
            .is_none()
    );
    shutdown(&host).await;

    let mut restarted_config = test_config(&layout);
    restarted_config.assist_auth_mode = Some(AssistAuthMode::UnattendedOnly);
    let restarted =
        HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), restarted_config)
            .await
            .expect("restart host");
    assert!(!restarted.unattended_secret_loaded());
    assert!(
        !restarted
            .orchestrator()
            .verify_unattended_proof(&peer, &nonce, &proof, Utc::now()),
        "重建 Host 鉴权/运行时后旧凭据仍不得通过"
    );
    shutdown(&restarted).await;
}

#[tokio::test]
async fn wire_clear_driver_preferences_restores_automatic_selection_in_runtime_and_disk() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    config.system_virtual_display = Some(Arc::new(SystemVirtualDisplayPort::new()));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");
    let (set_response, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            preferred_virtual_display: PatchValue::Set("mtt_vdd".to_owned()),
            preferred_virtual_audio: PatchValue::Set("virtual-mic".to_owned()),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(set_response, HostServiceResponse::Ok);
    assert_eq!(host.preferred_virtual_display().as_deref(), Some("mtt_vdd"));
    assert_eq!(
        host.preferred_virtual_audio().as_deref(),
        Some("virtual-mic")
    );

    let (clear_response, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            preferred_virtual_display: PatchValue::Clear,
            preferred_virtual_audio: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(clear_response, HostServiceResponse::Ok);
    assert_eq!(host.preferred_virtual_display(), None);
    assert_eq!(host.preferred_virtual_audio(), None);
    let persisted = HostRuntimePrefs::load_from_root(dir.path());
    assert_eq!(persisted.preferred_virtual_display, None);
    assert_eq!(persisted.preferred_virtual_audio, None);
    shutdown(&host).await;
}

#[cfg(windows)]
#[tokio::test]
async fn wire_vault_delete_failure_returns_error_and_preserves_old_credential() {
    use std::os::windows::fs::OpenOptionsExt;

    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    config.assist_auth_mode = Some(AssistAuthMode::UnattendedOnly);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");
    let secret = b"vault-delete-pass";
    let access_policy = AccessPolicy {
        allow_unattended: true,
        ..AccessPolicy::default()
    };
    let (set_response, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            access_policy: Some(access_policy),
            assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
            unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(secret)),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(set_response, HostServiceResponse::Ok);
    let vault_path = host.vault().vault_path().to_path_buf();
    let original = std::fs::read(&vault_path).expect("read original vault");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        // 仅共享读权限（FILE_SHARE_READ）：允许前置回滚快照读取成功，但阻止 delete_secret 替换落盘。
        .share_mode(1)
        .open(&vault_path)
        .expect("read-share lock vault");

    let (failed, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            unattended_secret_b64: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    let message = match failed {
        HostServiceResponse::Error { message } => message,
        other => panic!("Vault 删除失败不得吞错或误报成功：{other:?}"),
    };
    assert!(
        message.contains("Failed to clear the unattended key from the service Vault"),
        "{message}"
    );
    let (peer, nonce, proof) = old_proof(secret);
    assert!(
        host.orchestrator()
            .verify_unattended_proof(&peer, &nonce, &proof, Utc::now()),
        "删除失败时不得提前清空运行时旧凭据"
    );
    drop(lock);
    assert_eq!(
        std::fs::read(&vault_path).expect("read preserved vault"),
        original
    );

    let (retried, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            unattended_secret_b64: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(retried, HostServiceResponse::Ok);
    assert!(
        !host
            .orchestrator()
            .verify_unattended_proof(&peer, &nonce, &proof, Utc::now())
    );
    shutdown(&host).await;
}

#[cfg(windows)]
#[tokio::test]
async fn wire_host_prefs_replace_failure_preserves_original_file_byte_for_byte() {
    use std::os::windows::fs::OpenOptionsExt;

    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
        .await
        .expect("start host");
    let (initial, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            allow_file_transfer: Some(false),
            allow_same_account: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial, HostServiceResponse::Ok);
    let path = HostRuntimePrefs::file_path(dir.path());
    let original = std::fs::read(&path).expect("read original prefs");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .expect("exclusively lock prefs");

    let (failed, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            allow_same_account: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    let message = match failed {
        HostServiceResponse::Error { message } => message,
        other => panic!("原子替换失败必须返回 Error：{other:?}"),
    };
    assert!(message.contains("the original file was kept"), "{message}");
    drop(lock);
    assert_eq!(
        std::fs::read(&path).expect("read preserved prefs"),
        original
    );
    let snapshot = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(snapshot) = snapshot.0 else {
        panic!("expected snapshot");
    };
    assert!(!snapshot.allow_file_transfer, "失败不得改变原运行配置");
    shutdown(&host).await;
}

#[tokio::test]
async fn versioned_partial_patch_cannot_claim_or_advance_config_revision() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
        .await
        .expect("start host");
    let (before, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(before) = before else {
        panic!("expected snapshot");
    };

    let (rejected, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            device_name: Some("Revision-Squatter".to_owned()),
            config_revision: Some(99),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    let message = match rejected {
        HostServiceResponse::Error { message } => message,
        other => panic!("局部版本化补丁必须被拒绝：{other:?}"),
    };
    assert!(message.contains("full config snapshot"), "{message}");
    let (after, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(after) = after else {
        panic!("expected snapshot");
    };
    assert_eq!(after.config_revision, Some(0));
    assert_eq!(after.host_name, before.host_name);

    // 不带 revision 的旧版增量补丁仍兼容，且不会意外推进版本化确认状态。
    let (legacy, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            device_name: Some("Legacy-Incremental".to_owned()),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(legacy, HostServiceResponse::Ok);
    let (after_legacy, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(after_legacy) = after_legacy else {
        panic!("expected snapshot");
    };
    assert_eq!(after_legacy.config_revision, Some(0));
    assert_eq!(after_legacy.host_name, "Legacy-Incremental");
    shutdown(&host).await;
}

/// 回归：外部注入 `system_virtual_display`（如测试隔离或服务容器装配）时，
/// 冷启动从 `host_runtime_prefs.json` 读出的 `preferred_virtual_display` 也必须同步写入其中。
#[tokio::test]
async fn headless_host_runtime_applies_persisted_preferred_virtual_display_when_injected() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    HostRuntimePrefs {
        preferred_virtual_display: Some("parsec-vdd".to_owned()),
        ..HostRuntimePrefs::default()
    }
    .save_atomic(dir.path())
    .expect("seed host_runtime_prefs");

    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::new());
    let mut config = test_config(&layout);
    config.system_virtual_display = Some(Arc::clone(&sys_vdisp));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    assert_eq!(sys_vdisp.preferred_driver().as_deref(), Some("parsec-vdd"));
    assert_eq!(
        host.preferred_virtual_display().as_deref(),
        Some("parsec-vdd")
    );
    shutdown(&host).await;
}
