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

/// 执行单条控制面请求，返回响应消息以及是否需要在刷出响应后触发 Worker 优雅重启。
pub async fn execute_control_request(
    host: &Arc<HeadlessHostRuntime>,
    request: HostServiceRequest,
) -> (HostServiceResponse, bool) {
    match request {
        HostServiceRequest::GetSnapshot => {
            (HostServiceResponse::Snapshot(build_snapshot(host)), false)
        }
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
            reprobe_hardware_codecs_and_refresh(host, true).await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::ClearCloudSession => {
            if let Some(ref mgr) = host.cloud_sync {
                if let Err(message) = mgr.clear_session().await {
                    return (HostServiceResponse::Error { message }, false);
                }
            } else {
                let _ = host
                    .vault
                    .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                    .await;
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
        return (HostServiceResponse::Snapshot(build_snapshot(host)), false);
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
    let mut settings = host
        .settings_store
        .load()
        .await
        .map_err(|err| format!("加载服务配置失败：{err}"))?;
    let expected_rev = settings.revision;
    let mut settings_dirty = false;
    let relay_patch_present = patch.relay_policy.is_some();
    let session_patch_present = patch.account_session_json.is_some();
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
    let mut prefs_dirty = false;
    let mut hw_pref_changed = false;
    let prefs_snapshot = {
        let mut prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(allow_ft) = patch.allow_file_transfer {
            host.allow_file_transfer.store(allow_ft, Ordering::Relaxed);
            if prefs.allow_file_transfer != allow_ft {
                prefs.allow_file_transfer = allow_ft;
                prefs_dirty = true;
            }
        }
        if let Some(mode) = patch.assist_auth_mode {
            host.orchestrator
                .set_assist_auth_mode(map_dto_auth_mode(mode));
            if prefs.assist_auth_mode != Some(mode) {
                prefs.assist_auth_mode = Some(mode);
                prefs_dirty = true;
            }
        }
        if let Some(allow_same) = patch.allow_same_account
            && prefs.allow_same_account != allow_same
        {
            prefs.allow_same_account = allow_same;
            prefs_dirty = true;
        }
        if let Some(pref_disp) = patch.preferred_virtual_display {
            if let Some(ref sys_vdisp) = host.system_virtual_display {
                sys_vdisp.set_preferred_driver(pref_disp.clone());
            }
            if prefs.preferred_virtual_display != pref_disp {
                prefs.preferred_virtual_display = pref_disp;
                prefs_dirty = true;
            }
        }
        if let Some(pref_audio) = patch.preferred_virtual_audio {
            let normalized = pref_audio
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
            *host
                .preferred_virtual_mic
                .write()
                .unwrap_or_else(|p| p.into_inner()) = normalized.clone();
            if prefs.preferred_virtual_audio != normalized {
                prefs.preferred_virtual_audio = normalized;
                prefs_dirty = true;
            }
        }
        if let Some(hw_enabled) = patch.hardware_codec_enabled
            && prefs.hardware_codec_enabled != hw_enabled
        {
            prefs.hardware_codec_enabled = hw_enabled;
            prefs_dirty = true;
            hw_pref_changed = true;
        }
        if let Some(keep_vdd) = patch.keep_virtual_displays_on_disconnect {
            host.orchestrator
                .set_keep_virtual_displays_on_disconnect(keep_vdd);
            if !keep_vdd {
                let _ = host.reclaim_deferred_headless_display_if_idle();
            }
            if prefs.keep_virtual_displays_on_disconnect != keep_vdd {
                prefs.keep_virtual_displays_on_disconnect = keep_vdd;
                prefs_dirty = true;
            }
        }
        prefs.clone()
    };
    if prefs_dirty {
        prefs_snapshot.save_atomic(host.layout.root())?;
    }
    if hw_pref_changed && let Some(hw_enabled) = patch.hardware_codec_enabled {
        if !host.loopback_only {
            nndesk_media::set_hardware_codec_user_enabled(hw_enabled);
        }
        reprobe_hardware_codecs_and_refresh(host, false).await;
    }

    host.orchestrator.update_host_name(&settings.device_name);

    if let Some(secret_update) = patch.unattended_secret_b64 {
        match secret_update {
            Some(b64) if !b64.trim().is_empty() => {
                let raw = decode_host_secret_b64(&b64).map_err(|e| e.to_string())?;
                host.vault
                    .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, &raw)
                    .await
                    .map_err(|err| format!("持久化服务无人值守密钥失败：{err}"))?;
                host.orchestrator.set_unattended_secret(Some(raw));
            }
            _ => {
                let _ = host
                    .vault
                    .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                    .await;
                host.orchestrator.set_unattended_secret(None);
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
    if let Some(session_update) = patch.account_session_json {
        match session_update {
            Some(json) if !json.trim().is_empty() => {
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
            _ => {
                if let Some(ref mgr) = host.cloud_sync {
                    mgr.clear_session().await?;
                } else {
                    let _ = host
                        .vault
                        .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                        .await;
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

/// 将一次权威硬件编解码重测报告应用到运行中的服务宿主：
/// 必须同时叠加用户偏好与启动配置 `configured_prefer_hardware_encoder`，
/// 避免显式关闭硬编的主机在重测时被意外启用，同时允许临时回退的主机在同进程内恢复硬件编码与显存零拷贝。
pub fn apply_hardware_codec_reprobe_report(
    host: &HeadlessHostRuntime,
    report: &nndesk_media::CodecProbeReport,
) {
    let hw_pref = host
        .runtime_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hardware_codec_enabled;
    let allow_hw =
        hw_pref && host.configured_prefer_hardware_encoder && report.has_hardware_encoder();
    host.prefer_hardware_encoder
        .store(allow_hw, Ordering::Relaxed);
    host.orchestrator
        .update_host_capabilities(report.host_capabilities());
}

/// 按当前硬件加速偏好与驱动熔断状态在阻塞线程重新隔离探测硬件编解码能力，
/// 即时更新系统服务被控端的 `prefer_hardware_encoder` 与对外声明的 `CodecCapabilities`。
async fn reprobe_hardware_codecs_and_refresh(host: &HeadlessHostRuntime, force_reprobe: bool) {
    let hw_pref = host
        .runtime_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hardware_codec_enabled;
    let configured_pref = host.configured_prefer_hardware_encoder;
    let loopback_only = host.loopback_only;
    let root = host.layout.root().to_path_buf();
    if let Ok(report) = tokio::task::spawn_blocking(move || {
        if !hw_pref || !configured_pref {
            nndesk_media::software_only_codec_probe_report()
        } else if loopback_only {
            nndesk_media::probe_local_codecs()
        } else {
            nndesk_media::probe_local_codecs_isolated(Some(&root), force_reprobe).report
        }
    })
    .await
    {
        apply_hardware_codec_reprobe_report(host, &report);
    }
}

fn identity_adopted_marker_path(host: &HeadlessHostRuntime) -> PathBuf {
    host.layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME)
}
