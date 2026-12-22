//! 桌面内嵌被控端已授权控制消息副作用分发与 `SystemControlAck` 回执投递助手（`host_control` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    ControlMessage, HostMediaProfileTransaction, SystemControlKind,
    ports::system::HostPowerControlPort, ports::transport::PeerTransport,
};
use nndesk_domain::AccessMode;
use nndesk_transport::IrohPeerTransport;

use super::{
    ControlRxContext,
    media_ops::{
        spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
        spawn_rebind_virtual_mic_op, spawn_subscribe_display_op, spawn_unsubscribe_display_op,
        spawn_voice_intercom_op,
    },
};
use crate::{
    host_control_os::{
        spawn_bounded_system_ack_op, spawn_list_display_modes_op, spawn_list_installed_apps_op,
        spawn_lock_remote_input_op, spawn_privacy_mode_op, spawn_privacy_screen_op,
        spawn_request_input_elevation_op, spawn_set_display_mode_op, spawn_set_display_scale_op,
        spawn_tracked_lock_remote_input_op, spawn_tracked_privacy_mode_op,
    },
    host_ext_handlers::{
        WebRtcOfferDeps, WebRtcSessionSlot, spawn_list_apps_catalog_v2_op,
        spawn_mobile_viewport_fit_op,
    },
    viewer_pumps::LatestClipboardWriter,
};

/// 将被编排器拒绝或需要统一回执的 `ControlMessage` 映射到对应的 `SystemControlKind`。
pub(super) fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. }
        | ControlMessage::SetPrivacyMode { .. }
        | ControlMessage::TrackedSetPrivacyMode { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::LockRemoteInput { .. } | ControlMessage::TrackedLockRemoteInput { .. } => {
            Some(SystemControlKind::LockRemoteInput)
        }
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::DetachVirtualDisplay { .. } => {
            Some(SystemControlKind::DetachVirtualDisplay)
        }
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetVoiceIntercom { .. } => Some(SystemControlKind::VoiceIntercom),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        ControlMessage::RequestInputElevation => Some(SystemControlKind::EnableHostService),
        _ => None,
    }
}

/// 非阻塞有序入队 `ControlMessage::SystemControlAck`（WebRTC P2P 就绪时优先走 `nndesk-ctrl`，否则走 QUIC Plane 0），
/// 杜绝 Plane 0 接收主循环背压死锁、状态边沿乱序与并发无界任务堆积。
pub(crate) fn enqueue_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot.try_enqueue_or_p2p(
        peer,
        ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        },
    );
}

/// 带请求序号的权威系统控制回执请求参数（合并 action/owner/序号/结果，避免跨层散落长参数表）。
pub(crate) struct TrackedSystemAckRequest<'a> {
    pub(crate) action: SystemControlKind,
    pub(crate) owner: Option<&'a str>,
    pub(crate) request_seq: u64,
    pub(crate) accepted: bool,
    pub(crate) detail: Option<String>,
}

/// 发送带请求序号的权威系统控制回执，附带被控端账本中的真实生效模式、输入锁状态与恢复责任。
pub(crate) async fn send_system_control_ack_tracked(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    system_control: &Arc<dyn HostPowerControlPort>,
    mailbox: &super::proactive_push::ProactiveSecurityMailbox,
    ack_tx_lock: &Arc<tokio::sync::Mutex<()>>,
    reply: TrackedSystemAckRequest<'_>,
) {
    // 与主动推送重试任务共享每会话发射锁：采样快照、发送正常 ACK、清理陈旧脏标记原子串行，
    // 防止序号 0 主动推送插队重发早于正常 ACK 的旧快照。
    let _tx_guard = ack_tx_lock.lock().await;
    let action = reply.action;
    let observed_generation = mailbox.sample_generation_for(action);
    let live_snapshot = super::proactive_push::snapshot_from_port(system_control.as_ref());
    let recovery_pending = match action {
        SystemControlKind::PrivacyScreen => live_snapshot.privacy_recovery_pending,
        SystemControlKind::LockRemoteInput => match reply.owner {
            Some(owner) => system_control.input_lock_recovery_pending_for_owner(owner),
            None => live_snapshot.input_lock_recovery_pending,
        },
        _ => false,
    };
    let message = ControlMessage::SystemControlAckTracked {
        action,
        request_seq: reply.request_seq,
        accepted: reply.accepted,
        effective_privacy_mode: live_snapshot.effective_privacy_mode,
        input_locked: live_snapshot.input_locked,
        recovery_pending,
        detail: reply.detail,
    };
    let sent = webrtc_slot
        .send_control_prefer_p2p(peer, &message)
        .await
        .is_ok();
    if sent {
        mailbox.acknowledge_tracked_ack(action, live_snapshot, observed_generation);
    }
}

/// 向主控端异步发送权威 `ControlMessage::SystemControlAck`（优先走活跃 WebRTC P2P `nndesk-ctrl`）。
pub(crate) async fn send_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot
        .send_control_prefer_p2p(
            peer,
            &ControlMessage::SystemControlAck {
                action,
                accepted,
                detail,
            },
        )
        .await;
}

/// 分发通过编排器权限校验后的控制消息异步 OS/媒体副作用；所有耗时操作均下沉至独立后台任务以保持 Plane 0 零阻塞。
/// 应用质量和窗口命令不得复用桌面媒体管线，仅共享剪贴板处理。
pub(super) fn dispatch_authorized_side_effects(
    ctx: &Arc<ControlRxContext>,
    clip_writer: Option<&LatestClipboardWriter>,
    msg: ControlMessage,
    media_profile_transaction: Option<HostMediaProfileTransaction>,
) {
    if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = &msg {
        ctx.subordinate_runners
            .handle_peer_capabilities(*feature_bits);
    }
    if let ControlMessage::GetAppIcons { paths } = msg {
        crate::host_ext_handlers::spawn_icons(
            ctx.peer_ctrl.clone(),
            ctx.system_control.clone(),
            paths,
            ctx.cancel_ctrl.clone(),
            ctx.webrtc_slot.clone(),
        );
        return;
    }
    if ctx.peer_ctrl.connection_purpose()
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp
        && !matches!(
            msg,
            ControlMessage::ClipboardUpdate(_) | ControlMessage::ClipboardVirtualFilesOffer { .. }
        )
    {
        if let ControlMessage::UpdateProfile(profile) = &msg
            && profile.validate().is_ok()
        {
            ctx.clipboard_sync
                .store(profile.clipboard_sync, Ordering::SeqCst);
            ctx.clip_gate.set_enabled(profile.clipboard_sync);
            if !profile.clipboard_sync {
                ctx.local_clip_shelf.clear_and_withdraw();
                ctx.file_guard.clear_clipboard_offered_files();
                ctx.vclip_mount.withdraw();
                // 关闭剪贴板同步的会话不得继续持有剪贴板归属，否则同对端其它会话永远无法同步。
                ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
            }
        }
        if let Some(app) = &ctx.app {
            app.submit(msg);
        }
        return;
    }
    if ctx.peer_ctrl.route_p2p_control(&msg) {
        return;
    }
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .runner_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        }
        ControlMessage::UpdateProfile(_) if !ctx.video_free => {
            let Some(tx) = media_profile_transaction else {
                tracing::error!(session_id = %ctx.session_id, "Profile update is missing an atomic transaction");
                return;
            };
            spawn_hot_profile_update_op(Arc::clone(ctx), tx);
        }
        ControlMessage::SwitchDisplay { display_id } if !ctx.video_free => {
            let c_switch = Arc::clone(ctx);
            tokio::spawn(async move {
                let _runner_guard = c_switch.runner_op_lock.lock().await;
                c_switch
                    .subordinate_runners
                    .unsubscribe_display(display_id)
                    .await;
                if let Err(err) = c_switch
                    .subordinate_runners
                    .confirm_primary_display_switch(display_id, c_switch.capture_backend)
                    .await
                {
                    tracing::warn!(%err, display_id, "Failed to confirm the primary display switch; keeping the old binding");
                }
            });
        }
        ControlMessage::SubscribeDisplay {
            display_id,
            profile,
        } if !ctx.video_free => {
            spawn_subscribe_display_op(Arc::clone(ctx), display_id, profile);
        }
        ControlMessage::UnsubscribeDisplay { display_id } => {
            spawn_unsubscribe_display_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect,
        } if ctx.granted_mode == AccessMode::FullControl => {
            ctx.power_guard
                .set_restore_host_audio_on_disconnect(restore_on_disconnect);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_rebind_notify.notify_one();
        }
        ControlMessage::SelectAudioInputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_input_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id.clone();
            if ctx.mic_passthrough_enabled.load(Ordering::SeqCst)
                && !ctx.voice_intercom_enabled.load(Ordering::SeqCst)
            {
                spawn_rebind_virtual_mic_op(Arc::clone(ctx), device_id);
            }
        }
        ControlMessage::SetHardwareCodec { enabled } if !ctx.video_free => {
            spawn_hardware_codec_toggle_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetMicPassthrough { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_mic_passthrough_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetVoiceIntercom { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_voice_intercom_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::ClipboardUpdate(payload)
            if ctx.granted_mode == AccessMode::FullControl
                && ctx.clipboard_sync.load(Ordering::Relaxed)
                && ctx.orchestrator.owns_clipboard_sync(ctx.session_id) =>
        {
            ctx.vclip_mount.withdraw();
            // 远端覆写了本机剪贴板：作废旧出站摘要，使本地重新复制回原内容能再次发送。
            ctx.clipboard_outbound.invalidate();
            if let Some(writer) = clip_writer {
                writer.submit(payload);
            }
        }
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn, entries, ..
        } if ctx.granted_mode == AccessMode::FullControl
            && ctx.clipboard_sync.load(Ordering::Relaxed)
            && ctx.orchestrator.owns_clipboard_sync(ctx.session_id)
            && (ctx.app.is_none()
                || ctx
                    .orchestrator
                    .peer_capabilities_ext(ctx.session_id)
                    .is_some_and(|caps| {
                        caps.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE)
                    })) =>
        {
            if withdrawn || entries.is_empty() {
                ctx.vclip_mount.withdraw();
            } else {
                let weak_peer = Arc::downgrade(&ctx.peer_ctrl);
                let provider: crate::viewer_virtual_files::TransportProviderFn =
                    Arc::new(move || {
                        weak_peer.upgrade().map(|peer| {
                            Arc::new(crate::shared_peer::SharedPeerTransport::new(peer))
                                as Arc<dyn nndesk_application::ports::transport::PeerTransport>
                        })
                    });
                ctx.vclip_mount.mount_tree(
                    tokio::runtime::Handle::current(),
                    provider,
                    &entries,
                    ctx.system_clipboard.clone(),
                );
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "Run a remote power command or secure key combination",
                move || sys.execute_power_action(action),
                |_| {},
            );
        }
        ControlMessage::LockRemoteInput { locked }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_lock_remote_input_op(Arc::clone(ctx), locked);
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_privacy_screen_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::TrackedSetPrivacyMode { mode, request_seq }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_tracked_privacy_mode_op(Arc::clone(ctx), mode, request_seq);
        }
        ControlMessage::TrackedLockRemoteInput {
            locked,
            request_seq,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_tracked_lock_remote_input_op(Arc::clone(ctx), locked, request_seq);
        }
        ControlMessage::SystemControlAckTracked { .. } => {}
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let guard = ctx.power_guard.clone();
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "Toggle the host physical speaker mute",
                move || guard.run_host_mute_operation(muted),
                move |guard| guard.set_host_audio_muted_state(muted),
            );
        }
        ControlMessage::ListDisplayModes { display_id } => {
            spawn_list_display_modes_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetDisplayMode {
            display_id,
            width,
            height,
            refresh_hz,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_mode_op(Arc::clone(ctx), display_id, width, height, refresh_hz);
        }
        ControlMessage::SetDisplayScale {
            display_id,
            scale_percent,
        }
        | ControlMessage::SetDisplayDpiScale {
            display_id,
            scale_percent,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_scale_op(Arc::clone(ctx), display_id, scale_percent);
        }
        ControlMessage::ListInstalledApps => {
            spawn_list_installed_apps_op(Arc::clone(ctx));
        }
        ControlMessage::ListAppsCatalogV2 => {
            spawn_list_apps_catalog_v2_op(
                Arc::clone(&ctx.peer_ctrl),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel_ctrl.clone(),
            );
        }
        ControlMessage::ListStandaloneApps { request_id } => {
            crate::host_ext_handlers::spawn_list_standalone_apps_op(
                Arc::clone(&ctx.peer_ctrl),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel_ctrl.clone(),
                request_id,
                ctx.granted_mode == AccessMode::FullControl,
            );
        }
        ControlMessage::PeerCapabilitiesExt { .. }
            if ctx.video_free && !ctx.ext_replied.swap(true, Ordering::AcqRel) =>
        {
            let peer = Arc::clone(&ctx.peer_ctrl);
            let slot = ctx.webrtc_slot.clone();
            let reply = crate::host_net_diag::build_host_peer_capabilities_ext(
                ctx.active_hw_encode.load(Ordering::Relaxed),
                ctx.capture_backend,
            );
            tokio::spawn(async move {
                let _ = slot.send_control_prefer_p2p(&peer, &reply).await;
            });
        }
        ControlMessage::MobileViewportFitRequest { .. }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            if let Some(params) = nndesk_protocol::MobileViewportFitParams::from_message(&msg) {
                spawn_mobile_viewport_fit_op(
                    Arc::clone(&ctx.peer_ctrl),
                    ctx.webrtc_slot.clone(),
                    Arc::clone(&ctx.system_control),
                    ctx.power_guard.clone(),
                    params,
                    ctx.cancel_ctrl.clone(),
                );
            }
        }
        ControlMessage::WebRtcSignal { kind, payload, .. } => {
            ctx.webrtc_slot.handle_signal(
                kind,
                payload,
                WebRtcOfferDeps {
                    peer: Arc::clone(&ctx.peer_ctrl),
                    host_deps: ctx.deps.clone(),
                    drop_target_resolver: ctx.drop_target_resolver.clone(),
                    file_guard: Arc::clone(&ctx.file_guard),
                    local_clip_shelf: Arc::clone(&ctx.local_clip_shelf),
                    primary_runner: Arc::clone(&ctx.runner_for_ctrl),
                    subordinate_runners: ctx.subordinate_runners.clone(),
                    granted_mode: ctx.granted_mode,
                    cancel: ctx.cancel_ctrl.clone(),
                },
            );
        }
        ControlMessage::LaunchRemoteApp {
            name,
            executable_path,
            args,
        } if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LaunchApp,
                "Launch a desktop app remotely",
                move || sys.launch_remote_app(&name, &executable_path, &args),
                |_| {},
            );
        }
        ControlMessage::RequestInputElevation => {
            if ctx.granted_mode == AccessMode::FullControl {
                spawn_request_input_elevation_op(Arc::clone(ctx));
            } else {
                enqueue_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::EnableHostService,
                    false,
                    Some("View-only sessions cannot request enabling the host elevated system service".to_owned()),
                );
            }
        }
        _ => {}
    }
}
