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
    /// 将桥接意图重新对账为当前连接的线缆消息；过期身份和普通未就绪输入返回 None。
    pub(super) fn input_message(
        &self,
        shell: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        event: nndesk_ui::AppWindowInputEvent,
    ) -> Option<ControlMessage> {
        let release_all = matches!(event, nndesk_ui::AppWindowInputEvent::ReleaseAllModifiers);
        let is_release = release_all
            || matches!(
                event,
                nndesk_ui::AppWindowInputEvent::Button {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                } | nndesk_ui::AppWindowInputEvent::Key {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                }
            );
        // 任何事件都必须属于当前连接、窗口实例和连续 epoch；旧桥迟到事件直接退休。
        let continuity = continuity.filter(|incoming| {
            self.windows.get(&shell).is_some_and(|state| {
                state.continuity == Some(*incoming)
                    && state.snapshot.input_epoch == incoming.input_epoch
            })
        })?;
        let exact_match = ticket.is_some_and(|ticket| {
            ticket.input_epoch == continuity.input_epoch
                && self.windows.get(&shell).is_some_and(|state| {
                    state.ticket == Some(ticket)
                        && state::input_allowed(
                            &state.snapshot,
                            ticket.stream_slot.is_some(),
                            release_all,
                        )
                })
        });
        // 旧协议没有 epoch，只允许精确绑定；新协议才允许同连续链的释放路由。
        if !exact_match && (!is_release || !self.supports_input_epoch) {
            return None;
        }
        let effective_ticket = self.windows.get(&shell).and_then(|state| {
            state
                .ticket
                .filter(|ticket| {
                    ticket.input_epoch == continuity.input_epoch
                        && ticket.connection_generation == continuity.connection_generation
                        && ticket.window_id == continuity.window_id
                })
                .or(Some(Ticket {
                    connection_generation: continuity.connection_generation,
                    window_id: continuity.window_id,
                    generation: state.snapshot.generation,
                    stream_slot: state.snapshot.stream_slot,
                    input_epoch: continuity.input_epoch,
                }))
        })?;
        let slot = effective_ticket.stream_slot?;
        let event = wire_input(event);
        // 新桥就绪后才会触发自动激活；释放可跨 Catalog→Bound 空档路由到当前连续所有者。
        Some(if self.supports_input_epoch {
            ControlMessage::AppWindowInputEpoch {
                window_id: effective_ticket.window_id,
                stream_slot: slot,
                generation: effective_ticket.generation,
                input_epoch: continuity.input_epoch,
                event,
            }
        } else {
            ControlMessage::AppWindowInput {
                window_id: effective_ticket.window_id,
                stream_slot: slot,
                generation: effective_ticket.generation,
                event,
            }
        })
    }

    /// 写入窗口命令并在激活命令写入前原子登记待确认目标；写入失败回滚控制态与旧目标。
    pub(super) async fn write_activation_command(
        &mut self,
        shell: SessionId,
        ticket: Ticket,
        command: nndesk_protocol::RemoteAppWindowCommand,
        write: impl std::future::Future<Output = Result<(), nndesk_application::AppError>>,
    ) -> bool {
        let activates = matches!(
            command,
            nndesk_protocol::RemoteAppWindowCommand::Focus
                | nndesk_protocol::RemoteAppWindowCommand::Restore
        );
        if activates && self.pending_activation_matches(shell, ticket.window_id, ticket.generation)
        {
            return true;
        }
        let restore = policy::restore_bounds_after_command(&command);
        let activation = activates
            .then(|| self.begin_pending_activation(shell, ticket.window_id, ticket.generation));
        if write.await.is_err() {
            if let Some(transition) = activation {
                self.rollback_pending_activation(transition);
            }
            return false;
        }
        if let Some(value) = restore
            && let Some(state) = self.windows.get_mut(&shell)
        {
            state.snapshot.can_restore_original_bounds = value;
            self.publish(shell);
        }
        true
    }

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
                continuity,
                event,
                pre_paste,
            } => {
                let Some(message) = self.input_message(shell, ticket, continuity, event) else {
                    return true;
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
            Intent::Command(shell, ticket, command) => {
                if let Some(ticket) = ticket
                    && self
                        .windows
                        .get(&shell)
                        .is_some_and(|state| state.command_ticket_matches(ticket))
                {
                    let message = ControlMessage::AppWindowCommand {
                        window_id: ticket.window_id,
                        generation: ticket.generation,
                        command: command.clone(),
                    };
                    let write = send_control(transport, &message);
                    if !self
                        .write_activation_command(shell, ticket, command, write)
                        .await
                    {
                        return false;
                    }
                }
            }
            Intent::RequestIdr(shell, ticket) => {
                if let Some(ticket) = ticket
                    && self
                        .windows
                        .get(&shell)
                        .is_some_and(|state| state.command_ticket_matches(ticket))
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
                self.retire_pending_for_shell(shell);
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
                            tracing::warn!(%error, "Failed to cancel the single app request");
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
                            tracing::warn!(%error, "Failed to unbind the single app window");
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
                        self.retire_pending_for_shell(shell);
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
