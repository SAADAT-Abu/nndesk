//! 被控端已建链会话可靠控制消息路由：执行 `FullControl` 权限门禁、跨会话槽位归属校验的多槽位虚拟屏挂载/拔除与单连接多屏订阅。
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, SessionId, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, KeyState, PeerCapabilitiesExtInfo,
};

use nndesk_protocol::ReliableInputEvent;

use crate::{
    error::AppError,
    host::{
        auth::{apply_software_codec_clamp, negotiate_stream_for_display},
        display_slots::AUTO_VIRTUAL_DISPLAY_SLOT,
        host_orchestrator::{ActiveHostSession, HostSessionOrchestrator},
        slot_ownership::{
            purge_detached_virtual_displays, resolve_detached_display_ids_in_topology,
        },
    },
    ports::media::{InputInjector, VirtualDisplaySpec},
};

impl HostSessionOrchestrator {
    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 修改指令，支持受归属表保护的多槽位虚拟屏挂载/单独拔除与多屏订阅。
    /// 批量还原按句柄来源分别回滚，仅本会话已卸载的屏幕可清理尚未出现在拓扑里的临时订阅。
    /// 单应用按用途白名单分流，免视频工具不占交互槽位，不能借完全控制权限注入输入或改变桌面拓扑。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some((removed, restore)) = self.remove_session_and_restore(session_id, false)
            else {
                return Ok(());
            };
            if removed.record.is_desktop_video_session()
                && removed.record.granted_mode == AccessMode::FullControl
            {
                let release = input_injector.release_all_modifiers();
                return restore.and(release);
            }
            return restore;
        }

        // 涉及虚拟显示器硬件槽位的消息统一先获取 `virtual_display_op_lock`，严格遵守 `virtual_display_op_lock -> state` 单向锁序。
        let changes_virtual_displays = matches!(
            message,
            ControlMessage::AttachVirtualDisplay { .. }
                | ControlMessage::DetachVirtualDisplay { .. }
                | ControlMessage::RequestVirtualDisplay { .. }
                | ControlMessage::RestoreDisplays
        );
        let _vdd_guard = changes_virtual_displays.then(|| {
            self.virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned")
        });

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let (detach_target, detach_owned_by_other_session) = match message {
            ControlMessage::DetachVirtualDisplay { display_id } => {
                let target = state
                    .config
                    .displays
                    .iter()
                    .find(|display| display.id == *display_id);
                let owned_by_other = state.sessions.iter().any(|(&sid, other)| {
                    sid != session_id
                        && other.display_slots.contains_display_id(*display_id, target)
                });
                (target, owned_by_other)
            }
            _ => (None, false),
        };
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        let purpose = entry.record.connection_purpose;
        if !purpose.allows_host_control(message) {
            return Err(AppError::PermissionDenied(
                "该连接用途不允许此控制消息".into(),
            ));
        }
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp {
            if let ControlMessage::UpdateProfile(profile) = message {
                profile.validate()?;
                entry.record.current_profile = profile.clone();
            }
            return Ok(());
        }
        if !entry.record.is_desktop_video_session()
            && (changes_virtual_displays
                || matches!(
                    message,
                    ControlMessage::InputReliable(_)
                        | ControlMessage::LockRemoteInput { .. }
                        | ControlMessage::TrackedLockRemoteInput { .. }
                        | ControlMessage::RequestInputElevation
                        | ControlMessage::PrivacyScreen { .. }
                        | ControlMessage::SetPrivacyMode { .. }
                        | ControlMessage::TrackedSetPrivacyMode { .. }
                        | ControlMessage::SwitchDisplay { .. }
                        | ControlMessage::SubscribeDisplay { .. }
                        | ControlMessage::UnsubscribeDisplay { .. }
                        | ControlMessage::UpdateProfile(_)
                        | ControlMessage::SetDisplayMode { .. }
                        | ControlMessage::SetDisplayScale { .. }
                        | ControlMessage::SetDisplayDpiScale { .. }
                        | ControlMessage::MobileViewportFitRequest { .. }
                ))
        {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        let physical_display_count = state
            .config
            .displays
            .iter()
            .filter(|d| !d.is_virtual)
            .count();
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)?;
                // 只有真实前台交互注入成功后才转移剪贴板归属：释放类事件与被拒输入绝不能抢归属。
                if claims_clipboard_ownership(event) {
                    let peer = entry.record.peer_endpoint.clone();
                    state.clipboard_owners.insert(peer, session_id);
                }
                Ok(())
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                profile.validate()?;
                let prev = entry.record.current_profile.clone();
                if prev.preferred_codec != profile.preferred_codec
                    || prev.chroma != profile.chroma
                    || prev.color_depth != profile.color_depth
                {
                    entry.effective_fallback = None;
                }
                entry.record.current_profile = profile.clone();
                recompute_session_negotiation(
                    entry,
                    Some(&prev),
                    &host_caps,
                    &displays_snapshot,
                    None,
                );
                let active_id = entry.record.active_display_id;
                entry
                    .display_slots
                    .subscribe_display(active_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
                if entry.prefer_hardware_codec != *enabled {
                    entry.effective_fallback = None;
                }
                entry.prefer_hardware_codec = *enabled;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            } => {
                entry
                    .display_slots
                    .subscribe_display(*display_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::UnsubscribeDisplay { display_id } => {
                entry.display_slots.unsubscribe_display(*display_id);
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            } => {
                require_full_control(entry.record.granted_mode, "挂载远端虚拟显示器")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let resolved_slot = state.slot_registry.resolve_slot_for_session(
                    &entry.display_slots,
                    session_id,
                    *slot,
                    *mode,
                )?;
                let other_virtual_count = state
                    .slot_registry
                    .occupied_slots_excluding(session_id)
                    .len();
                let hz = u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60);
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count.saturating_add(other_virtual_count),
                    VirtualDisplaySpec {
                        slot: resolved_slot,
                        width: *width,
                        height: *height,
                        refresh_hz: hz,
                        make_primary: *mode == VirtualDisplayMode::SuperScreenExclusive,
                        mode: *mode,
                    },
                )?;
                let handle = entry
                    .display_slots
                    .ensure_unique_display_id(&handle, &displays_snapshot);
                state.slot_registry.record_attached(session_id, &handle);
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::DetachVirtualDisplay { display_id } => {
                require_full_control(entry.record.granted_mode, "卸载远端虚拟显示器")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                if detach_owned_by_other_session {
                    return Err(AppError::Conflict(format!(
                        "虚拟显示器 #{display_id} 正被另一活跃远控会话占用，无法单独关闭"
                    )));
                }
                match entry
                    .display_slots
                    .detach_in_topology(port, *display_id, detach_target)
                {
                    Ok(removed) => {
                        state
                            .slot_registry
                            .release_detached_handle(session_id, &removed);
                    }
                    Err(AppError::NotFound(not_found_msg)) => {
                        let Some(target) = detach_target.filter(|display| display.is_virtual)
                        else {
                            return Err(AppError::NotFound(not_found_msg));
                        };
                        let retained = &mut state.retained_virtual_displays;
                        if let Some(index) = retained.iter().position(|handle| {
                            handle
                                .device_name()
                                .is_some_and(|name| name.eq_ignore_ascii_case(&target.name))
                        }) {
                            match port.detach_virtual_display(&retained[index]) {
                                Ok(()) | Err(AppError::NotFound(_)) => {
                                    retained.remove(index);
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            port.detach_untracked_virtual_display(*display_id, &target.name)?;
                        }
                        entry.display_slots.unsubscribe_display(*display_id);
                    }
                    Err(err) => return Err(err),
                }
                purge_detached_virtual_displays(
                    &mut state.config.displays,
                    &state.last_physical_displays,
                    &[*display_id],
                );
                state.topology_generation = state.topology_generation.saturating_add(1);
                let updated_displays = &state.config.displays;
                if entry.record.active_display_id == *display_id {
                    select_fallback_display(entry, updated_displays)?;
                    recompute_session_negotiation(entry, None, &host_caps, updated_displays, None);
                }
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                require_full_control(entry.record.granted_mode, "变更远端显示器拓扑")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let (requested_slot, mode) = if *make_primary {
                    (0, VirtualDisplayMode::SuperScreenExclusive)
                } else {
                    (AUTO_VIRTUAL_DISPLAY_SLOT, VirtualDisplayMode::Extend)
                };
                let resolved_slot = state.slot_registry.resolve_slot_for_session(
                    &entry.display_slots,
                    session_id,
                    requested_slot,
                    mode,
                )?;
                let other_virtual_count = state
                    .slot_registry
                    .occupied_slots_excluding(session_id)
                    .len();
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count.saturating_add(other_virtual_count),
                    VirtualDisplaySpec {
                        slot: resolved_slot,
                        width: *width,
                        height: *height,
                        refresh_hz: *refresh_hz,
                        make_primary: *make_primary,
                        mode,
                    },
                )?;
                let handle = entry
                    .display_slots
                    .ensure_unique_display_id(&handle, &displays_snapshot);
                state.slot_registry.record_attached(session_id, &handle);
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::RestoreDisplays => {
                require_full_control(entry.record.granted_mode, "还原远端显示器拓扑")?;
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let owned_handles = state
                        .slot_registry
                        .claim_owned_handles_for_teardown(session_id, &mut entry.display_slots);
                    let retained_handles = if state
                        .slot_registry
                        .has_other_session_virtual_displays(session_id)
                    {
                        Vec::new()
                    } else {
                        std::mem::take(&mut state.retained_virtual_displays)
                    };
                    let mut detached_handles = Vec::new();
                    let mut first_error: Option<AppError> = None;
                    let owned = owned_handles.into_iter().map(|handle| (handle, false));
                    let retained = retained_handles.into_iter().map(|handle| (handle, true));
                    for (mut handle, is_retained) in owned.chain(retained) {
                        if is_retained {
                            if handle.token.trim().is_empty() {
                                first_error.get_or_insert_with(|| {
                                    AppError::InvalidState("无法确认暂存虚拟显示器身份".to_owned())
                                });
                                state.retained_virtual_displays.push(handle);
                                continue;
                            }
                            if let Some(dev) = handle.device_name()
                                && let Some(live) = displays_snapshot
                                    .iter()
                                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                            {
                                handle.display_id = live.id;
                            }
                        }
                        match port.restore_physical_topology(&handle) {
                            // 仅在真正卸载成功或底层已确认设备离线（NotFound）时移除订阅与缓存拓扑；
                            // 身份无法确认（InvalidState）或其他错误必须保留原状态并明确反馈。
                            Ok(()) | Err(AppError::NotFound(_)) => {
                                if !is_retained {
                                    entry.unsubscribe_if_absent(
                                        handle.display_id,
                                        &displays_snapshot,
                                    );
                                }
                                if handle.device_name().is_some() {
                                    detached_handles.push(handle);
                                }
                            }
                            Err(err) => {
                                first_error.get_or_insert(err);
                                if is_retained {
                                    state.retained_virtual_displays.push(handle);
                                } else {
                                    state.slot_registry.record_attached(session_id, &handle);
                                    entry
                                        .display_slots
                                        .restore_handle_after_failed_teardown(handle);
                                }
                            }
                        }
                    }
                    let detached_ids = resolve_detached_display_ids_in_topology(
                        &displays_snapshot,
                        &detached_handles,
                    );
                    purge_detached_virtual_displays(
                        &mut state.config.displays,
                        &state.last_physical_displays,
                        &detached_ids,
                    );
                    if !detached_ids.is_empty() {
                        state.topology_generation = state.topology_generation.saturating_add(1);
                    }
                    reconcile_restored_displays(
                        entry,
                        &detached_ids,
                        &host_caps,
                        &state.config.displays,
                    )?;
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                }
                Ok(())
            }
            ControlMessage::SetForceRelay { enabled } => {
                entry.record.force_relay = *enabled;
                Ok(())
            }
            ControlMessage::SelectAudioOutputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端音频输出采集设备")?;
                entry.record.selected_audio_output_device = device_id.clone();
                Ok(())
            }
            ControlMessage::SelectAudioInputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端麦克风注入设备")?;
                entry.record.selected_audio_input_device = device_id.clone();
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. }
            | ControlMessage::SetPrivacyMode { .. }
            | ControlMessage::TrackedSetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. }
            | ControlMessage::TrackedLockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::SystemControlAckTracked { .. } => Ok(()),
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
            }
            ControlMessage::SetVoiceIntercom { .. } => {
                require_full_control(entry.record.granted_mode, "切换语音对讲")
            }
            ControlMessage::SetDisplayMode { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器分辨率")
            }
            ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器缩放比例")
            }
            ControlMessage::LaunchRemoteApp { .. } => {
                require_full_control(entry.record.granted_mode, "启动被控端快速启动应用")
            }
            ControlMessage::PowerAction(_) => {
                require_full_control(entry.record.granted_mode, "执行远端电源或安全组合键动作")
            }
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "写入被控端剪贴板")
            }
            ControlMessage::RequestInputElevation => {
                require_full_control(entry.record.granted_mode, "请求启用被控端高权限系统服务")
            }
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                entry.peer_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits: *feature_bits,
                    hw_encode: *hw_encode,
                    capture_backend: capture_backend.clone(),
                });
                Ok(())
            }
            ControlMessage::RemoteFilesOffered { .. } => {
                require_full_control(entry.record.granted_mode, "向被控端投递远端文件供给")
            }
            ControlMessage::MobileViewportFitRequest { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端活动窗口视口自适应")
            }
            ControlMessage::DiagProbeRequest { .. }
            | ControlMessage::DiagProbeResponse { .. }
            | ControlMessage::MobileViewportFitAck { .. }
            | ControlMessage::ListAppsCatalogV2
            | ControlMessage::AppsCatalogV2 { .. }
            | ControlMessage::WebRtcSignal { .. } => Ok(()),
            _ => Ok(()),
        }
    }
}

impl ActiveHostSession {
    /// 驱动可能先于拓扑刷新就卸载本会话的临时屏。仅当编号未被在线屏占用时，才能直接退订旧编号。
    pub(super) fn unsubscribe_if_absent(
        &mut self,
        display_id: u16,
        displays: &[DisplayDescriptor],
    ) {
        if !displays.iter().any(|display| display.id == display_id) {
            self.display_slots.unsubscribe_display(display_id);
        }
    }
}

/// 批量还原与重连回滚共用同一收尾逻辑，部分卸载成功时旧连接也必须切回在线屏并同步主流参数。
pub(super) fn reconcile_restored_displays(
    entry: &mut ActiveHostSession,
    detached_ids: &[u16],
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    for &display_id in detached_ids {
        entry.display_slots.unsubscribe_display(display_id);
    }
    let active = entry.record.active_display_id;
    if detached_ids.contains(&active) || !displays.iter().any(|display| display.id == active) {
        select_fallback_display(entry, displays)?;
    }
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    recompute_session_negotiation(entry, None, host_caps, displays, None);
    Ok(())
}

/// 重连时独占超级屏可能是唯一订阅，回退只为在线目标补齐缺失的主流订阅，保留已有分窗的画质设置。
fn select_fallback_display(
    entry: &mut ActiveHostSession,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    let target = entry
        .display_slots
        .active_handles()
        .iter()
        .rev()
        .find_map(|handle| {
            let name = handle.device_name()?;
            displays
                .iter()
                .find(|display| display.is_virtual && display.name.eq_ignore_ascii_case(name))
        })
        .or_else(|| displays.iter().find(|d| d.is_primary && !d.is_virtual))
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first());
    if let Some(display) = target
        && !entry
            .display_slots
            .subscribed_displays()
            .contains_key(&display.id)
    {
        entry
            .display_slots
            .subscribe_display(display.id, entry.record.current_profile.clone())?;
    }
    entry.record.active_display_id = target.map_or(0, |display| display.id);
    Ok(())
}

/// 统一重算并写回会话权威 `StreamNegotiation`：保证切屏/挂载虚拟屏后 `negotiated.display_id`
/// 始终与 `active_display_id` 严格一致（绝不在拓扑尚未刷新时闪回 `0`），并在软编模式下强制钳制为 H.264 8-bit。
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        &entry.record.current_profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            negotiated.width = w
                .min(entry.record.peer_capabilities.max_width)
                .min(host_caps.max_width);
            negotiated.height = h
                .min(entry.record.peer_capabilities.max_height)
                .min(host_caps.max_height);
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, &entry.record.current_profile);
    }
    if let Some(constraint) = &entry.effective_fallback {
        negotiated.selected_codec = constraint.codec;
        negotiated.chroma = constraint.chroma;
        negotiated.color_depth = constraint.color_depth;
        for reason in &constraint.reasons {
            if !negotiated.adjustment_reasons.contains(reason) {
                negotiated.adjustment_reasons.push(reason.clone());
            }
        }
    }
    entry.record.negotiated = negotiated;
}

/// 判定一条可靠输入事件是否代表真实前台交互：只有按下/文本/滚轮才能转移剪贴板归属，
/// 释放类事件（含 `ReleaseAllModifiers`）必须保持现有归属不动。
fn claims_clipboard_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { .. } | ReliableInputEvent::MouseWheel { .. } => true,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

/// 强制校验当前会话具有 `FullControl` 权限，拒绝 `ViewOnly` 修改被控端任何状态。
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "观看模式会话禁止{action}"
        )));
    }
    Ok(())
}
