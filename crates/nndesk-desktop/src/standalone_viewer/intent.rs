//! 单窗口意图串行校验与终态恢复。
//! @author kongweiguang

use super::*;

/// 粘贴触发键的保序发送：抢同步必须严格先于本次输入写入同一条控制流。
///
/// 设计原因：宿主只会在“已收到 `ClipboardUpdate`”时等待写盘落盘；若 `AppWindowInput` 先到，
/// 宿主无任何待写内容可等，必然粘贴旧内容。
pub(crate) async fn send_input_with_paste_sync(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pre_paste: bool,
    sync: impl std::future::Future<Output = ()>,
    message: &ControlMessage,
) -> Result<(), nndesk_application::AppError> {
    if pre_paste {
        sync.await;
    }
    send_control(transport, message).await
}

impl Actor {
    /// 用户操作携带当时窗口所见票据，重新对账后才可发往远端。
    pub(super) async fn intent(
        &mut self,
        intent: Intent,
        transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
        clipboard: &mut clipboard::StandaloneClipboard,
        video: &mut video::Video,
    ) -> bool {
        match intent {
            Intent::Launch(app) => {
                let existing = self
                    .router
                    .find_app(app.app_id.as_deref().unwrap_or_default());
                let shell = self.add(app);
                if existing.is_none()
                    && (self.request(shell, None, false, transport).await.is_err()
                        || self.request_icons(transport).await.is_err())
                {
                    return false;
                }
            }
            Intent::Input {
                shell,
                ticket,
                event,
                pre_paste,
            } => {
                let release_all =
                    matches!(event, nndesk_ui::AppWindowInputEvent::ReleaseAllModifiers);
                if let Some(ticket) = ticket
                    && self.windows.get(&shell).is_some_and(|state| {
                        state.ticket == Some(ticket)
                            && state::input_allowed(
                                &state.snapshot,
                                ticket.stream_slot.is_some(),
                                release_all,
                            )
                    })
                    && let Some(slot) = ticket.stream_slot
                {
                    // 粘贴触发键：必须先在同一串行写者内完成剪贴板抢同步，再发送 `V Pressed`。
                    let message = ControlMessage::AppWindowInput {
                        window_id: ticket.window_id,
                        stream_slot: slot,
                        generation: ticket.generation,
                        event: wire_input(event),
                    };
                    if send_input_with_paste_sync(
                        transport,
                        pre_paste,
                        clipboard.paste_sync(&self.cancel),
                        &message,
                    )
                    .await
                    .is_err()
                    {
                        return false;
                    }
                    if self.cancel.is_cancelled() {
                        return false;
                    }
                }
            }
            Intent::Command(shell, ticket, command) => {
                if let Some(ticket) = ticket
                    && self
                        .windows
                        .get(&shell)
                        .is_some_and(|state| state.ticket == Some(ticket))
                {
                    let activates = matches!(
                        command,
                        nndesk_protocol::RemoteAppWindowCommand::Focus
                            | nndesk_protocol::RemoteAppWindowCommand::Restore
                    );
                    if activates
                        && self.pending_activation_matches(
                            shell,
                            ticket.window_id,
                            ticket.generation,
                        )
                    {
                        return true;
                    }
                    let restore = policy::restore_bounds_after_command(&command);
                    if send_control(
                        transport,
                        &ControlMessage::AppWindowCommand {
                            window_id: ticket.window_id,
                            generation: ticket.generation,
                            command,
                        },
                    )
                    .await
                    .is_err()
                    {
                        return false;
                    }
                    if activates {
                        self.pending_activation = Some(state::PendingActivation {
                            shell,
                            window_id: ticket.window_id,
                            generation: ticket.generation,
                            deadline: std::time::Instant::now()
                                + state::ACTIVATION_FALLBACK_TIMEOUT,
                        });
                        if let Some(state) = self.windows.get_mut(&shell)
                            && state.snapshot.status == Status::Streaming
                        {
                            state.snapshot.control_state =
                                nndesk_ui::AppWindowControlState::Activating;
                        }
                        self.publish(shell);
                    }
                    if let Some(value) = restore
                        && let Some(state) = self.windows.get_mut(&shell)
                    {
                        state.snapshot.can_restore_original_bounds = value;
                        self.publish(shell);
                    }
                }
            }
            Intent::RequestIdr(shell, ticket) => {
                if let Some(ticket) = ticket
                    && self
                        .windows
                        .get(&shell)
                        .is_some_and(|state| state.ticket == Some(ticket))
                    && send_control(
                        transport,
                        &ControlMessage::AppWindowCommand {
                            window_id: ticket.window_id,
                            generation: ticket.generation,
                            command: nndesk_protocol::RemoteAppWindowCommand::RequestIdr,
                        },
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            Intent::Select(shell, candidate_request, target) => {
                if self.windows.get(&shell).is_some_and(|state| {
                    policy::candidate_request_allowed(state.candidate_request, candidate_request)
                        && policy::candidate_allowed(&state.candidates, target)
                }) && self
                    .request(shell, Some(target), false, transport)
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            Intent::Cancel(shell) | Intent::Detach(shell) => {
                let mut write_failed = false;
                if let Some(state) = self.windows.remove(&shell) {
                    if state.request.is_some() || state.candidate_request.is_some() {
                        self.close_unattached_siblings(shell);
                    }
                    if let Some(id) = state.request.or(state.candidate_request) {
                        self.requests.remove(&id);
                        self.cancelled_requests.insert(id);
                        if let Err(error) = send_control(
                            transport,
                            &ControlMessage::AppCancelLaunch { request_id: id },
                        )
                        .await
                        {
                            tracing::warn!(%error, "取消单应用请求失败");
                            write_failed = true;
                        }
                    }
                    if let Some(remote_id) =
                        self.router.shell(shell).and_then(|entry| entry.remote_id)
                    {
                        self.detached_windows.insert(remote_id);
                        video.unbind(remote_id);
                        let generation = state
                            .ticket
                            .map_or(state.snapshot.generation, |ticket| ticket.generation);
                        if let Err(error) = send_control(
                            transport,
                            &ControlMessage::AppWindowCommand {
                                window_id: remote_id,
                                generation,
                                command: nndesk_protocol::RemoteAppWindowCommand::Detach,
                            },
                        )
                        .await
                        {
                            tracing::warn!(%error, "解绑单应用窗口失败");
                            write_failed = true;
                        }
                    }
                    self.router.remove(shell);
                    let _ = self
                        .runtime
                        .window_command_sender()
                        .send(WindowCommand::Standalone(Box::new(
                            StandaloneCommand::Close { shell_id: shell },
                        )));
                }
                if policy::close_requires_disconnect(write_failed, self.has_active_shells()) {
                    return false;
                }
            }
            Intent::Clipboard(enabled) => {
                self.profile.clipboard_sync = enabled;
                clipboard.set_enabled(enabled);
                for state in self.windows.values_mut() {
                    state.snapshot.clipboard_enabled = enabled;
                }
                for shell in self.windows.keys().copied().collect::<Vec<_>>() {
                    self.publish(shell);
                }
                if send_control(
                    transport,
                    &ControlMessage::UpdateProfile(self.profile.clone()),
                )
                .await
                .is_err()
                {
                    return false;
                }
            }
            Intent::Relaunch(shell) => {
                let Some(retry_reattach) = self.prepare_retry(shell) else {
                    return true;
                };
                if let Some(remote_id) = self.router.detach(shell) {
                    video.unbind(remote_id);
                }
                if self
                    .request(shell, None, retry_reattach, transport)
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            Intent::Reconnect(shell) => {
                if self.windows.contains_key(&shell) {
                    return false;
                }
            }
            Intent::Quality(shell, quality) => {
                if self.windows.contains_key(&shell) {
                    use nndesk_ui::AppWindowQualityPreset as Quality;
                    let preset = match quality {
                        Quality::Auto | Quality::Balanced => {
                            nndesk_domain::StreamProfile::balanced()
                        }
                        Quality::Smooth => nndesk_domain::StreamProfile::high_refresh_game(),
                        Quality::High => nndesk_domain::StreamProfile::office_true_color(),
                    };
                    self.profile.quality_preset = preset.quality_preset;
                    self.profile.target_fps = preset.target_fps;
                    self.profile.min_bitrate_kbps = preset.min_bitrate_kbps;
                    self.profile.max_bitrate_kbps = preset.max_bitrate_kbps;
                    for state in self.windows.values_mut() {
                        state.snapshot.quality_preset = quality;
                    }
                    for shell in self.windows.keys().copied().collect::<Vec<_>>() {
                        self.publish(shell);
                    }
                    if send_control(
                        transport,
                        &ControlMessage::UpdateProfile(self.profile.clone()),
                    )
                    .await
                    .is_err()
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// 终态仍保留窗口的操作通道，只有用户明确重试才重新拨号。
    pub(super) async fn wait_retry(&mut self) -> bool {
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => return false,
                intent = self.receiver.recv() => match intent {
                    Some(Intent::Reconnect(shell)) if self.windows.contains_key(&shell) && self.has_active_shells() => return true,
                    Some(Intent::Relaunch(shell)) => if self.prepare_retry(shell).is_some() { return true; },
                    Some(Intent::Launch(app)) => { self.add(app); if self.has_active_shells() { return true; } },
                    Some(Intent::Detach(shell) | Intent::Cancel(shell)) => {
                        self.router.remove(shell);
                        self.windows.remove(&shell);
                        let _ = self.runtime.window_command_sender().send(WindowCommand::Standalone(Box::new(StandaloneCommand::Close { shell_id: shell })));
                        if self.router.is_empty() { return false; }
                    }
                    None => return false,
                    _ => {}
                }
            }
        }
    }
}
