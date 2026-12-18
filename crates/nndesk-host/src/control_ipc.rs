//! 系统服务被控端控制面命名管道服务端（`control_ipc`）：
//! 监听 `\\.\pipe\nndesk-host-ctrl-v1`，处理桌面端查询快照、首次平滑身份移交（`AdoptAndSync`）、
//! 运行时配置/策略热同步、刷新临时 PIN、踢出当前入站会话、外设驱动能力热广播与云端会话注销。
//!
//! 设计约束：
//! - 每次入站连接强制经过 `verify_host_control_pipe_client` 令牌与物理控制台会话校验；
//! - 首次身份移交（`AdoptAndSync`）将老节点 32 字节 Ed25519 种子与全套配置原子落盘至 `%ProgramData%\nnDesk\host` 后，
//!   先刷出 `AdoptedRestarting` 响应再触发 Worker 优雅退出，由 `Session0Supervisor` 在 ~500ms 内用新种子冷重启，
//!   彻底规避运行期 Iroh 节点热重启的句柄残留风险。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::{
        storage::{SecretVault, SettingsStore},
        transport::{LanDiscovery, PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_NAME, HostIncomingControllerDto, HostServiceAdoptPayload,
    HostServiceConfigPatch, HostServiceRequest, HostServiceResponse, HostServiceSnapshot,
    NODE_IDENTITY_SEED_KEY, VirtualAudioDriverHealth, VirtualDisplayDriverHealth,
    decode_host_secret_b64, probe_driver_health, seed_fingerprint,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    cloud_sync::{HOST_ACCOUNT_SESSION_VAULT_KEY, StoredHostAccountSession},
    headless_host::{HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
    host_prefs::map_dto_auth_mode,
    shared_peer::{current_device_os, generate_pin_entropy, resolve_effective_device_name},
};

/// 标记服务目录已完成桌面端老节点身份移交的状态文件名。
pub const IDENTITY_ADOPTED_MARKER_FILENAME: &str = ".identity_adopted";

/// 默认控制面管道名称再导出，便于服务运行器与测试统一引用。
pub fn default_control_pipe_name() -> &'static str {
    HOST_CONTROL_PIPE_NAME
}

/// 在系统服务 Worker 进程内运行控制面命名管道服务端，直到 `cancel` 或 `restart_trigger` 触发。
pub async fn run_host_control_pipe_server(
    pipe_name: &str,
    host: Arc<HeadlessHostRuntime>,
    restart_trigger: CancellationToken,
    enforce_console_session: bool,
    cancel: CancellationToken,
) -> Result<(), AppError> {
    #[cfg(windows)]
    {
        use nndesk_infrastructure::{
            create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
            write_host_ipc_frame,
        };
        use tracing::{debug, info};

        let mut next_server = create_host_control_pipe_server(pipe_name, true)?;
        info!(%pipe_name, "系统服务控制面命名管道已就绪");
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = restart_trigger.cancelled() => break,
                res = next_server.connect() => {
                    if let Err(err) = res {
                        warn!("控制面命名管道等待客户端连接异常：{err}");
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        next_server = create_host_control_pipe_server(pipe_name, false)?;
                        continue;
                    }
                    let mut connected = next_server;
                    next_server = create_host_control_pipe_server(pipe_name, false)?;
                    let host_conn = Arc::clone(&host);
                    let restart_conn = restart_trigger.clone();
                    tokio::spawn(async move {
                        if let Err(err) =
                            verify_host_control_pipe_client(&connected, enforce_console_session)
                        {
                            warn!("已拒绝未授权的控制面命名管道连接：{err}");
                            let _ = write_host_ipc_frame(
                                &mut connected,
                                &HostServiceResponse::Error {
                                    message: err.to_string(),
                                },
                            )
                            .await;
                            return;
                        }
                        let req: HostServiceRequest = match read_host_ipc_frame(&mut connected).await
                        {
                            Ok(Some(r)) => r,
                            Ok(None) => return,
                            Err(err) => {
                                debug!("读取控制面请求帧失败：{err}");
                                return;
                            }
                        };
                        let (resp, should_restart) =
                            execute_control_request(&host_conn, req).await;
                        let _ = write_host_ipc_frame(&mut connected, &resp).await;
                        drop(connected);
                        if should_restart {
                            info!("控制面身份移交完成，触发 Worker 优雅退出以由 Session 0 监管器无缝冷重启");
                            restart_conn.cancel();
                        }
                    });
                }
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (
            pipe_name,
            host,
            restart_trigger,
            enforce_console_session,
            cancel,
        );
        Ok(())
    }
}

#[path = "control_ipc_codec.rs"]
pub(crate) mod codec;
#[path = "control_ipc_revision.rs"]
mod revision;
pub use codec::apply_hardware_codec_reprobe_report;

/// 执行单条控制面请求，返回响应消息以及是否需要在刷出响应后触发 Worker 优雅重启。
pub async fn execute_control_request(
    host: &Arc<HeadlessHostRuntime>,
    request: HostServiceRequest,
) -> (HostServiceResponse, bool) {
    match request {
        HostServiceRequest::GetSnapshot => (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        ),
        HostServiceRequest::AdoptAndSync(payload) => handle_adopt_and_sync(host, payload).await,
        HostServiceRequest::UpdateConfig(patch) => match apply_config_patch(host, patch).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RotatePin => match rotate_pin(host) {
            Ok(pin) => (HostServiceResponse::PinRotated { pin }, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::KickSession { session_id } => {
            match kick_incoming_session(host, session_id).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::KickAllSessions => match kick_all_incoming_sessions(host).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RefreshDriversAndBroadcast => {
            refresh_drivers_and_broadcast(host).await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::ReprobeHardwareCodecs => {
            let _codec_guard = host.codec_mutation_lock.lock().await;
            match codec::reprobe_hardware_codecs_and_refresh(host, true).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::ClearCloudSession => {
            if let Some(ref mgr) = host.cloud_sync {
                if let Err(message) = mgr.clear_session().await {
                    return (HostServiceResponse::Error { message }, false);
                }
            } else if let Err(err) = host
                .vault
                .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
            {
                return (
                    HostServiceResponse::Error {
                        message: format!("清除服务 Vault 云端会话失败：{err}"),
                    },
                    false,
                );
            }
            (HostServiceResponse::Ok, false)
        }
    }
}

/// 构造当前系统服务被控端的只读运行快照（含实时 PIN、直连/中继状态与活跃桌面入站主控会话）。
pub fn build_snapshot(host: &HeadlessHostRuntime) -> HostServiceSnapshot {
    let endpoint_id = host.endpoint.local_endpoint_id();
    let local_addr = host.endpoint.local_peer_address().ok();
    let relay_snap = host.endpoint.relay_connection_snapshot();
    let current_pin = generate_pin_entropy()
        .ok()
        .and_then(|entropy| {
            host.orchestrator
                .ensure_fresh_temporary_pin(entropy, Utc::now())
                .ok()
        })
        .map(|pin| pin.code().to_owned())
        .unwrap_or_else(|| host.initial_pin.clone());

    let now = Utc::now();
    let mut records: Vec<_> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| !rec.peer_capabilities.supported_codecs.is_empty())
        .collect();
    records.sort_by_key(|rec| rec.accepted_at);
    let incoming_controllers = records
        .into_iter()
        .map(|rec| {
            let connected_secs = now
                .signed_duration_since(rec.accepted_at)
                .num_seconds()
                .max(0) as u64;
            HostIncomingControllerDto {
                session_id: rec.session_id,
                peer_endpoint: rec.peer_endpoint,
                client_name: clean_peer_display_name_for_os(&rec.client_name, rec.client_os),
                client_os: rec.client_os,
                access_mode: rec.granted_mode,
                same_account: rec.auth_method == AuthMethod::TrustedPeerKey,
                connected_secs,
            }
        })
        .collect();

    HostServiceSnapshot {
        endpoint_id,
        direct_addrs: local_addr
            .as_ref()
            .map(|addr| addr.direct_addrs.clone())
            .unwrap_or_default(),
        relay_url: relay_snap
            .home_relay_url
            .or_else(|| local_addr.and_then(|addr| addr.relay_url)),
        relay_connected: relay_snap.connected,
        observed_public_addrs: relay_snap.observed_public_addrs,
        relay_last_error: relay_snap.last_error,
        host_name: host.orchestrator.host_name(),
        current_pin,
        allow_incoming: host.orchestrator.access_policy().allow_incoming,
        allow_file_transfer: host.allow_file_transfer.load(Ordering::Relaxed),
        identity_adopted: identity_adopted_marker_path(host).is_file(),
        incoming_controllers,
        hardware_codec: Some(
            host.hardware_codec_status
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        ),
        // 新服务即使尚未执行过版本化同步也返回 Some(0)，以区别于旧服务的 None。
        config_revision: Some(revision::current(host)),
    }
}

async fn handle_adopt_and_sync(
    host: &Arc<HeadlessHostRuntime>,
    payload: HostServiceAdoptPayload,
) -> (HostServiceResponse, bool) {
    let raw_seed = match decode_host_secret_b64(&payload.node_seed_b64) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                HostServiceResponse::Error {
                    message: format!("解码节点身份种子失败：{err}"),
                },
                false,
            );
        }
    };
    let Ok(target_seed): Result<[u8; 32], _> = raw_seed.try_into() else {
        return (
            HostServiceResponse::Error {
                message: "节点身份种子长度必须严格为 32 字节".to_owned(),
            },
            false,
        );
    };

    if let Err(message) = apply_config_patch(host, payload.config).await {
        return (HostServiceResponse::Error { message }, false);
    }

    let existing_seed = host.identity_store.load_seed().await.ok().flatten();
    let marker_path = identity_adopted_marker_path(host);
    let fp = seed_fingerprint(&target_seed);

    if existing_seed.as_deref() == Some(&target_seed) {
        let _ = std::fs::write(&marker_path, fp.as_bytes());
        return (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        );
    }

    if let Err(err) = host
        .vault
        .store_secret(NODE_IDENTITY_SEED_KEY, &target_seed)
        .await
    {
        return (
            HostServiceResponse::Error {
                message: format!("写入服务 Vault 节点身份种子失败：{err}"),
            },
            false,
        );
    }
    if let Err(err) = std::fs::write(&marker_path, fp.as_bytes()) {
        warn!("写入身份移交状态标记失败（仍继续重启加载新种子）：{err}");
    }
    (HostServiceResponse::AdoptedRestarting, true)
}

async fn apply_config_patch(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // P1-10 解耦：普通配置补丁绝不持有 codec_mutation_lock。
    // 旧版对所有补丁统一加锁，导致 15s 硬编隔离探测阻塞 2s 超时的普通 UpdateConfig。
    // 硬编探测已改为在 apply_config_patch_inner 内以独立后台任务执行（该任务自行获取 codec_mutation_lock），
    // 此处无需也不应持锁，否则后台探测任务会与当前持锁形成锁顺序反转风险。
    // runtime_prefs 的 std::Mutex 已保证偏好快照读-改-写与原子落盘的线程安全。
    apply_config_patch_inner(host, patch).await
}

async fn apply_config_patch_inner(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // 版本化全量同步必须完整且单调；相等修订允许失败后的幂等重试。
    let config_revision = revision::validate_request(host, &patch)?;
    let mut settings = host
        .settings_store
        .load()
        .await
        .map_err(|err| format!("加载服务配置失败：{err}"))?;
    let expected_rev = settings.revision;
    let mut settings_dirty = false;
    let relay_patch_present = patch.relay_policy.is_some();
    let session_patch_present = !patch.account_session_json.is_unchanged();
    let lan_patch_present = patch.enable_lan_discovery.is_some() || patch.device_name.is_some();

    if let Some(name) = patch.device_name {
        let effective = resolve_effective_device_name(&name);
        if settings.device_name != effective {
            settings.device_name = effective;
            settings_dirty = true;
        }
    }
    if let Some(policy) = patch.relay_policy
        && settings.relay_policy != policy
    {
        settings.relay_policy = policy;
        settings_dirty = true;
    }
    if let Some(access_policy) = patch.access_policy {
        access_policy
            .validate()
            .map_err(|err| format!("服务访问策略无效：{err}"))?;
        if settings.access_policy != access_policy {
            settings.access_policy = access_policy;
            settings_dirty = true;
        }
    }
    if let Some(enable_lan) = patch.enable_lan_discovery
        && settings.enable_lan_discovery != enable_lan
    {
        settings.enable_lan_discovery = enable_lan;
        settings_dirty = true;
    }

    if settings_dirty {
        settings = host
            .settings_store
            .save_if_revision_matches(&settings, expected_rev)
            .await
            .map_err(|err| format!("持久化服务设置失败：{err}"))?;
    }

    // 持久化不在 `settings.toml` 中的安全开关与驱动偏好，确保重启或未登录开机态策略不回退。
    // 先在候选快照上暂存全部修改，落盘成功后才提交内存态与外部运行态，避免保存失败后重试误判已持久化。
    let mut prefs_dirty = false;
    let mut hw_pref_changed = false;
    let mut committed_codec_pref: Option<(u64, bool)> = None;
    let mut pending_allow_file_transfer: Option<bool> = None;
    let mut pending_assist_auth_mode = None;
    let mut pending_preferred_virtual_display: Option<Option<String>> = None;
    let mut pending_preferred_virtual_audio: Option<Option<String>> = None;
    let mut pending_keep_virtual_displays: Option<bool> = None;
    {
        let mut prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        let mut candidate = prefs.clone();
        if let Some(allow_ft) = patch.allow_file_transfer {
            pending_allow_file_transfer = Some(allow_ft);
            if candidate.allow_file_transfer != allow_ft {
                candidate.allow_file_transfer = allow_ft;
                prefs_dirty = true;
            }
        }
        if let Some(mode) = patch.assist_auth_mode {
            pending_assist_auth_mode = Some(mode);
            if candidate.assist_auth_mode != Some(mode) {
                candidate.assist_auth_mode = Some(mode);
                prefs_dirty = true;
            }
        }
        if let Some(allow_same) = patch.allow_same_account
            && candidate.allow_same_account != allow_same
        {
            candidate.allow_same_account = allow_same;
            prefs_dirty = true;
        }
        // 三态驱动偏好：Unchanged 不动；Clear 显式恢复自动（None）；Set(val) 指定驱动。
        match patch.preferred_virtual_display.clone() {
            nndesk_infrastructure::PatchValue::Unchanged => {}
            nndesk_infrastructure::PatchValue::Clear => {
                pending_preferred_virtual_display = Some(None);
                if candidate.preferred_virtual_display.is_some() {
                    candidate.preferred_virtual_display = None;
                    prefs_dirty = true;
                }
            }
            nndesk_infrastructure::PatchValue::Set(val) => {
                let normalized = Some(val);
                pending_preferred_virtual_display = Some(normalized.clone());
                if candidate.preferred_virtual_display != normalized {
                    candidate.preferred_virtual_display = normalized;
                    prefs_dirty = true;
                }
            }
        }
        match patch.preferred_virtual_audio.clone() {
            nndesk_infrastructure::PatchValue::Unchanged => {}
            nndesk_infrastructure::PatchValue::Clear => {
                pending_preferred_virtual_audio = Some(None);
                if candidate.preferred_virtual_audio.is_some() {
                    candidate.preferred_virtual_audio = None;
                    prefs_dirty = true;
                }
            }
            nndesk_infrastructure::PatchValue::Set(val) => {
                let normalized = Some(val)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
                pending_preferred_virtual_audio = Some(normalized.clone());
                if candidate.preferred_virtual_audio != normalized {
                    candidate.preferred_virtual_audio = normalized;
                    prefs_dirty = true;
                }
            }
        }
        if let Some(hw_enabled) = patch.hardware_codec_enabled
            && candidate.hardware_codec_enabled != hw_enabled
        {
            candidate.hardware_codec_enabled = hw_enabled;
            prefs_dirty = true;
            hw_pref_changed = true;
        }
        if let Some(keep_vdd) = patch.keep_virtual_displays_on_disconnect {
            pending_keep_virtual_displays = Some(keep_vdd);
            if candidate.keep_virtual_displays_on_disconnect != keep_vdd {
                candidate.keep_virtual_displays_on_disconnect = keep_vdd;
                prefs_dirty = true;
            }
        }
        if prefs_dirty {
            candidate.save_atomic(host.layout.root())?;
            *prefs = candidate;
        }
        if hw_pref_changed {
            host.codec_pref_generation.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(hw_enabled) = patch.hardware_codec_enabled {
            // 偏好值、代次和全局用户门控必须在同一把锁内提交，探测捕获才能形成一致快照。
            if !host.loopback_only {
                nndesk_media::set_hardware_codec_user_enabled(hw_enabled);
            }
            committed_codec_pref = Some((
                host.codec_pref_generation.load(Ordering::Acquire),
                prefs.hardware_codec_enabled,
            ));
        }
    }
    // 仅在偏好落盘成功后同步外部运行态，确保保存失败时当前运行行为保持不变。
    if let Some(allow_ft) = pending_allow_file_transfer {
        host.allow_file_transfer.store(allow_ft, Ordering::Relaxed);
    }
    if let Some(mode) = pending_assist_auth_mode {
        host.orchestrator
            .set_assist_auth_mode(map_dto_auth_mode(mode));
    }
    if let Some(pref_disp) = pending_preferred_virtual_display
        && let Some(ref sys_vdisp) = host.system_virtual_display
    {
        sys_vdisp.set_preferred_driver(pref_disp);
    }
    if let Some(normalized) = pending_preferred_virtual_audio {
        *host
            .preferred_virtual_mic
            .write()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }
    if let Some(keep_vdd) = pending_keep_virtual_displays {
        host.orchestrator
            .set_keep_virtual_displays_on_disconnect(keep_vdd);
        if !keep_vdd {
            let _ = host.reclaim_deferred_headless_display_if_idle();
        }
    }
    if let (Some(hw_enabled), Some((generation, _))) =
        (patch.hardware_codec_enabled, committed_codec_pref)
    {
        codec::apply_hardware_codec_preference(host, hw_enabled, hw_pref_changed, generation);
    }

    host.orchestrator.update_host_name(&settings.device_name);

    // P0-04：无人值守密码三态处理。Clear 必须真正删除 Vault 密钥并立即失效运行时鉴权；
    // 删除失败必须向上返回明确错误，绝不静默吞错或误报成功（旧版 `let _ = delete_secret` 会静默残留旧密码）。
    match patch.unattended_secret_b64 {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            host.vault
                .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                .await
                .map_err(|err| format!("清除服务 Vault 无人值守密钥失败：{err}"))?;
            host.orchestrator.set_unattended_secret(None);
        }
        nndesk_infrastructure::PatchValue::Set(b64) => {
            if b64.trim().is_empty() {
                host.vault
                    .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                    .await
                    .map_err(|err| format!("清除服务 Vault 无人值守密钥失败：{err}"))?;
                host.orchestrator.set_unattended_secret(None);
            } else {
                let raw = decode_host_secret_b64(&b64).map_err(|e| e.to_string())?;
                host.vault
                    .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, &raw)
                    .await
                    .map_err(|err| format!("持久化服务无人值守密钥失败：{err}"))?;
                host.orchestrator.set_unattended_secret(Some(raw));
            }
        }
    }

    if let Some(ref mgr) = host.cloud_sync {
        mgr.update_policy_and_name(
            settings.access_policy.clone(),
            patch.allow_same_account,
            settings.device_name.clone(),
        )?;
    } else {
        host.orchestrator
            .update_access_policy(settings.access_policy.clone())
            .map_err(|err| format!("更新服务访问策略失败：{err}"))?;
    }

    let mut session_stored_for_sync = false;
    match patch.account_session_json {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            if let Some(ref mgr) = host.cloud_sync {
                mgr.clear_session().await?;
            } else {
                host.vault
                    .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                    .await
                    .map_err(|err| format!("清除服务 Vault 云端会话失败：{err}"))?;
            }
        }
        nndesk_infrastructure::PatchValue::Set(json) => {
            if json.trim().is_empty() {
                if let Some(ref mgr) = host.cloud_sync {
                    mgr.clear_session().await?;
                } else {
                    host.vault
                        .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                        .await
                        .map_err(|err| format!("清除服务 Vault 云端会话失败：{err}"))?;
                }
            } else {
                let parsed: StoredHostAccountSession = serde_json::from_str(&json)
                    .map_err(|err| format!("解析同步云端会话 JSON 失败：{err}"))?;
                if let Some(ref mgr) = host.cloud_sync {
                    // 先落盘并写入内存态，延后至中继策略/端点热切换完成后再上报，避免把换绑前的旧 UDP 端口发给服务端。
                    mgr.store_session_without_sync(parsed).await?;
                    session_stored_for_sync = true;
                } else {
                    host.vault
                        .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, json.as_bytes())
                        .await
                        .map_err(|err| format!("持久化服务云端会话失败：{err}"))?;
                }
            }
        }
    }

    if !host.loopback_only {
        // 仅当中继策略或云端会话发生变更时同步中继，并始终按云端会话匹配挂载自建中继 QAD 端口与固定证书提示。
        if relay_patch_present || session_patch_present {
            if let Some(ref mgr) = host.cloud_sync {
                mgr.apply_relay_policy_with_matching_hint(&settings.relay_policy)
                    .await;
            } else if let Err(err) = host
                .endpoint
                .apply_relay_policy(settings.relay_policy.clone())
                .await
            {
                warn!("同步更新服务中继策略失败：{err}");
            }
        }
        if lan_patch_present && let Some(ref mdns) = host.lan_discovery {
            let _ = if settings.enable_lan_discovery {
                mdns.start_advertising(&settings.device_name, current_device_os())
                    .await
            } else {
                mdns.stop_advertising().await
            };
        }
    }

    // 必须在 `apply_relay_policy_with_matching_hint` 完成端点重绑定后再执行注册与心跳同步，
    // 确保服务端收到的始终是最新绑定后的公网/局域网 UDP 端口。
    if let Some(ref mgr) = host.cloud_sync
        && (session_stored_for_sync || (relay_patch_present && mgr.has_session()))
    {
        mgr.sync_and_restart_heartbeat().await;
    }

    // 只有整份补丁全部成功后才确认修订；落盘失败仍返回 Error 供客户端重试。
    revision::confirm_applied(host, config_revision)?;

    Ok(())
}

fn rotate_pin(host: &HeadlessHostRuntime) -> Result<String, String> {
    let entropy = generate_pin_entropy().map_err(|e| e.to_string())?;
    let pin = host
        .orchestrator
        .rotate_temporary_pin_with_policy(entropy, Utc::now())
        .map_err(|e| e.to_string())?;
    Ok(pin.code().to_owned())
}

async fn kick_incoming_session(
    host: &HeadlessHostRuntime,
    session_id: SessionId,
) -> Result<(), String> {
    let requested_session_id = session_id;
    let session_id = host
        .orchestrator
        .revoke_standalone_session(session_id)
        .await
        .unwrap_or(session_id);
    let peer_opt: Option<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard.get(&session_id).map(|s| Arc::clone(s.peer()))
    };
    if let Some(peer) = peer_opt {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            peer.send_control(&ControlMessage::SessionClosing {
                reason: "被控端用户主动断开远控连接".to_owned(),
            }),
        )
        .await;
    }
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = host
        .orchestrator
        .revoke_session(session_id, "被控端用户主动断开远控连接", deadline)
        .await;
    host.reclaim_session(session_id).await;
    if requested_session_id != session_id {
        host.reclaim_session(requested_session_id).await;
    }
    Ok(())
}

async fn kick_all_incoming_sessions(host: &HeadlessHostRuntime) -> Result<(), String> {
    let ids: Vec<SessionId> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| rec.owns_interactive_slot())
        .map(|rec| rec.session_id)
        .collect();
    for sid in ids {
        let _ = kick_incoming_session(host, sid).await;
    }
    Ok(())
}

async fn refresh_drivers_and_broadcast(host: &HeadlessHostRuntime) {
    if let Ok((vdisp_ready, mic_ready, playback_ok, capture_ok)) =
        tokio::task::spawn_blocking(|| {
            let report = probe_driver_health();
            let vdisp_ready = matches!(
                report.virtual_display,
                VirtualDisplayDriverHealth::Ready { .. }
            );
            let mic_ready = matches!(report.virtual_audio, VirtualAudioDriverHealth::Ready { .. })
                || has_paired_virtual_mic_endpoint();
            (
                vdisp_ready,
                mic_ready,
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
    {
        let mut caps = host.orchestrator.platform_capabilities();
        caps.supports_virtual_display = vdisp_ready;
        caps.supports_mic_passthrough = mic_ready;
        caps.supports_voice_intercom = playback_ok;
        caps.supports_system_audio = capture_ok;
        host.orchestrator.set_platform_capabilities(caps);
    }

    let peers: Vec<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard
            .values()
            .filter(|sess| !sess.is_cancelled())
            .map(|sess| Arc::clone(sess.peer()))
            .collect()
    };
    if peers.is_empty() {
        return;
    }
    let msg = ControlMessage::HostInfo {
        host_os: current_device_os(),
        host_name: host.orchestrator.host_name(),
        capabilities: host.orchestrator.platform_capabilities(),
    };
    for peer in peers {
        let _ = tokio::time::timeout(Duration::from_secs(2), peer.send_control(&msg)).await;
    }
}

fn identity_adopted_marker_path(host: &HeadlessHostRuntime) -> PathBuf {
    host.layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME)
}
