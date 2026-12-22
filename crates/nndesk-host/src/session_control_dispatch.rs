//! 无头被控端已授权 Plane 0 控制消息副作用分派器（`session_control` 子模块）。
//!
//! 拆离自 `session_control.rs` 以与桌面被控端 `host_control_dispatch.rs` 架构对称，并保持单文件 `<500` 行。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    ControlMessage, HostMediaProfileTransaction, ports::transport::PeerTransport,
};
use nndesk_domain::AccessMode;
use nndesk_protocol::SystemControlKind;

use super::{ControlContext, enqueue_system_control_ack, guard_ops::HostLatestClipboardWriter};
use crate::{
    host_ext_handlers::{
        WebRtcOfferDeps, spawn_list_apps_catalog_v2_op, spawn_mobile_viewport_fit_op,
    },
    session_control_os::{
        spawn_bounded_system_ack_op, spawn_list_display_modes_op, spawn_list_installed_apps_op,
        spawn_lock_remote_input_op, spawn_privacy_mode_op, spawn_privacy_screen_op,
        spawn_set_display_mode_op, spawn_set_display_scale_op, spawn_tracked_lock_remote_input_op,
        spawn_tracked_privacy_mode_op,
    },
    session_media_reconfig::{
        spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
        spawn_rebind_virtual_mic_op, spawn_subscribe_display_op, spawn_unsubscribe_display_op,
        spawn_voice_intercom_op,
    },
    shared_peer::SharedPeerTransport,
};

/// 执行经 `HostSessionOrchestrator` 鉴权通过后的宿主机媒体、剪贴板、系统控制与拓扑副作用。
/// 应用质量和窗口命令不得复用桌面媒体管线，仅共享剪贴板处理。
pub(super) fn dispatch_authorized_control_side_effects(
    ctx: &Arc<ControlContext>,
    clip_writer: Option<&HostLatestClipboardWriter>,
    msg: ControlMessage,
    media_profile_transaction: Option<HostMediaProfileTransaction>,
) {
    if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = &msg {
        ctx.subordinate_runners
            .handle_peer_capabilities(*feature_bits);
    }
    if let ControlMessage::GetAppIcons { paths } = msg {
        crate::session_pumps::app::icons(
            ctx.peer.clone(),
            ctx.system_control.clone(),
            paths,
            ctx.cancel.clone(),
            ctx.webrtc_slot.clone(),
        );
        return;
    }
    if ctx.peer.connection_purpose()
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp
        && !matches!(
            msg,
            ControlMessage::ClipboardUpdate(_) | ControlMessage::ClipboardVirtualFilesOffer { .. }
        )
    {
        if let ControlMessage::UpdateProfile(profile) = &msg
            && profile.validate().is_ok()
        {
            ctx.clipboard_sync_enabled
                .store(profile.clipboard_sync, Ordering::SeqCst);
            ctx.clip_gate.set_enabled(profile.clipboard_sync);
            if !profile.clipboard_sync {
                ctx.virtual_clip_shelf.clear_and_withdraw();
                ctx.file_guard.clear_clipboard_offered_files();
                ctx.vclip_mount.withdraw();
                ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
            }
        }
        if let Some(app) = &ctx.app {
            app.submit(msg);
        }
        return;
    }
    if ctx.peer.route_p2p_control(&msg) {
        return;
    }
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .media_runner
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
            ctx.control_state
                .restore_host_audio_on_disconnect
                .store(restore_on_disconnect, Ordering::SeqCst);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_notify.notify_waiters();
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
                && ctx.clipboard_sync_enabled.load(Ordering::SeqCst)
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
            offer_id,
            withdrawn,
            entries,
            ..
        } if ctx.granted_mode == AccessMode::FullControl
            && ctx.clipboard_sync_enabled.load(Ordering::SeqCst)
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
                let transport: Arc<dyn PeerTransport> =
                    Arc::new(SharedPeerTransport::new(Arc::clone(&ctx.peer)));
                ctx.vclip_mount.mount_tree_offer(
                    &tokio::runtime::Handle::current(),
                    transport,
                    offer_id,
                    entries,
                );
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "Run a remote power or security control action",
                |_| {},
                move || control.execute_power_action(action),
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
            let control = Arc::clone(&ctx.system_control);
            let state = Arc::clone(&ctx.control_state);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "Toggle the host physical speaker mute",
                move |state| {
                    state.host_audio_muted.store(muted, Ordering::SeqCst);
                },
                move || state.run_host_mute_operation(control.as_ref(), muted),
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
                Arc::clone(&ctx.peer),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel.clone(),
            );
        }
        ControlMessage::ListStandaloneApps { request_id } => {
            crate::host_ext_handlers::spawn_list_standalone_apps_op(
                Arc::clone(&ctx.peer),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel.clone(),
                request_id,
                ctx.granted_mode == AccessMode::FullControl,
            );
        }
        ControlMessage::PeerCapabilitiesExt { .. }
            if ctx.video_free && !ctx.ext_replied.swap(true, Ordering::AcqRel) =>
        {
            let peer = Arc::clone(&ctx.peer);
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
                    Arc::clone(&ctx.peer),
                    ctx.webrtc_slot.clone(),
                    Arc::clone(&ctx.system_control),
                    Arc::clone(&ctx.control_state.viewport_fit_touched),
                    params,
                    ctx.cancel.clone(),
                );
            }
        }
        ControlMessage::WebRtcSignal { kind, payload, .. } => {
            ctx.webrtc_slot.handle_signal(
                kind,
                payload,
                WebRtcOfferDeps {
                    peer: Arc::clone(&ctx.peer),
                    host_deps: ctx.deps.clone(),
                    file_guard: Arc::clone(&ctx.file_guard),
                    virtual_clip_shelf: Arc::clone(&ctx.virtual_clip_shelf),
                    primary_runner: Arc::clone(&ctx.media_runner),
                    subordinate_runners: ctx.subordinate_runners.clone(),
                    granted_mode: ctx.granted_mode,
                    cancel: ctx.cancel.clone(),
                },
            );
        }
        ControlMessage::LaunchRemoteApp {
            name,
            executable_path,
            args,
        } if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LaunchApp,
                "Launch a desktop app remotely",
                |_| {},
                move || control.launch_remote_app(&name, &executable_path, &args),
            );
        }
        ControlMessage::RequestInputElevation => {
            if ctx.granted_mode == AccessMode::FullControl {
                ctx.input_uipi_blocked.store(false, Ordering::Release);
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::EnableHostService,
                    true,
                    Some("The host is already running in elevated system service mode".to_owned()),
                );
            } else {
                enqueue_system_control_ack(
                    &ctx.peer,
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
