//! 连接生命周期、控制消息与资源回收。
//! @author kongweiguang

use super::*;

impl Actor {
    /// 控制消息和用户事件只有一个消费者；正常断开与撤权不进入自动重连。
    pub(super) async fn run(mut self) {
        let mut attempt = 0;
        let mut reattach = false;
        'connections: loop {
            if !self.has_active_shells() {
                if self.windows.is_empty() || !self.wait_retry().await {
                    break;
                }
                attempt = 0;
            }
            self.generation = self.generation.saturating_add(1);
            self.router.begin_connection(self.generation);
            let connect_runtime = self.runtime.clone();
            let connect_device = self.device;
            let connect_logical = self.logical_id;
            let connect_generation = self.generation;
            let connect_profile = self.profile.clone();
            let connecting = connection::connect(
                &connect_runtime,
                connect_device,
                connect_logical,
                connect_generation,
                connect_profile,
            );
            tokio::pin!(connecting);
            let connected = loop {
                tokio::select! {
                    _ = self.cancel.cancelled() => break 'connections,
                    result = &mut connecting => break Some(result),
                    intent = self.receiver.recv() => match intent {
                        Some(Intent::Launch(app)) => { self.add(app); },
                        Some(Intent::Relaunch(shell)) => { self.prepare_retry(shell); },
                        Some(Intent::Detach(shell) | Intent::Cancel(shell)) => { self.retire_pending_for_shell(shell); self.router.remove(shell); self.windows.remove(&shell); let _ = self.runtime.window_command_sender().send(WindowCommand::Standalone(Box::new(StandaloneCommand::Close { shell_id: shell }))); if !self.has_active_shells() { break None; } },
                        None => break 'connections,
                        _ => {},
                    }
                }
            };
            let Some(connected) = connected else {
                continue;
            };
            let connected = match connected {
                Ok(value) => value,
                Err(error) => {
                    if let connection::ConnectError::Failure(
                        error @ (nndesk_application::AppError::AuthFailed(_)
                        | nndesk_application::AppError::PermissionDenied(_)),
                    ) = &error
                    {
                        self.end_revoked(error.to_string());
                        break 'connections;
                    }
                    let (status, retry) = match error {
                        connection::ConnectError::UpgradeRequired => (
                            Status::UpgradeRequired {
                                message: "Please make sure the remote has been upgraded and nnDesk is running on a signed-in Windows desktop."
                                    .into(),
                            },
                            false,
                        ),
                        connection::ConnectError::Failure(
                            nndesk_application::AppError::Conflict(reason),
                        ) => (policy::conflict_status(reason), false),
                        connection::ConnectError::Failure(error) => (
                            Status::Failed {
                                message: error.to_string(),
                            },
                            reattach && attempt < 3,
                        ),
                    };
                    if retry {
                        attempt += 1;
                        self.disconnected(attempt);
                        continue;
                    }
                    self.publish_connection_status(status);
                    if self.wait_retry().await {
                        attempt = 0;
                        continue;
                    }
                    break;
                }
            };

            let token = CancellationToken::new();
            let transport = connected.transport.clone();
            let mut video = video::Video::new(
                transport.clone(),
                connected.negotiated,
                nndesk_media::is_hardware_codec_allowed()
                    && self.runtime.codec_report().has_hardware_decoder(),
                token.clone(),
            );
            video.start(connected.peer);
            let enabled = self.profile.clipboard_sync;
            let mut clipboard = clipboard::StandaloneClipboard::start(
                self.runtime.clone(),
                transport.clone(),
                enabled,
                token.clone(),
            );
            self.supports_icons = connected
                .remote_capabilities
                .as_ref()
                .is_some_and(|info| info.feature_bits & nndesk_protocol::FEAT_APP_ICONS != 0);
            self.supports_input_epoch =
                connected.remote_capabilities.as_ref().is_some_and(|info| {
                    info.feature_bits & nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH != 0
                });
            if let Some(info) = connected.remote_capabilities {
                clipboard.handle_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: info.feature_bits,
                    hw_encode: info.hw_encode,
                    capture_backend: info.capture_backend,
                });
            }
            let roots = request_roots(&self.windows);
            let mut failure = false;
            for (shell, request_reattach) in roots {
                if self
                    .request(shell, None, request_reattach, &transport)
                    .await
                    .is_err()
                {
                    failure = true;
                    break;
                }
            }
            if let Err(error) = self.request_icons(&transport).await {
                tracing::warn!(%error, "Failed to request the single app icon");
                failure = true;
            }
            let mut retry = failure;
            let mut revoked = false;
            loop {
                if failure {
                    break;
                }
                let activation_deadline = self
                    .pending_activation
                    .as_ref()
                    .map(|pending| pending.deadline);
                tokio::select! {
                    _ = self.cancel.cancelled() => break,
                    _ = async move {
                        match activation_deadline {
                            Some(deadline) => {
                                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                            }
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        self.expire_activation(std::time::Instant::now());
                    },
                    _ = token.cancelled() => {
                        self.disconnected(attempt.saturating_add(1).min(3));
                        let reason = tokio::select! {
                            _ = self.cancel.cancelled() => None,
                            reason = policy::video_disconnect_reason(|| transport.recv_control(), std::time::Duration::from_millis(300)) => reason,
                        };
                        if let Some(message) = reason {
                            self.end_revoked(message);
                            revoked = true;
                        } else {
                            retry = !self.windows.is_empty() && !self.cancel.is_cancelled();
                        }
                        break;
                    },
                    event = self.receiver.recv() => match event {
                        Some(intent) => if !self.intent(intent, &transport, &mut clipboard, &mut video).await { retry = self.has_active_shells(); break; },
                        None => break,
                    },
                    incoming = transport.recv_control() => match incoming {
                        Ok(Some(message)) => {
                            clipboard.handle_control(&message);
                            match message {
                                ControlMessage::AppLaunchResult { request_id, status, windows, message } => {
                                    if self.cancelled_requests.remove(&request_id) {
                                        for item in windows.into_iter().filter(|_| matches!(status, AppLaunchStatus::Attached | AppLaunchStatus::StartedAndAttached)) {
                                            self.detached_windows.insert(item.window_id);
                                            if let Err(error) = send_control(&transport, &ControlMessage::AppWindowCommand { window_id: item.window_id, generation: item.generation, command: nndesk_protocol::RemoteAppWindowCommand::Detach }).await {
                                                tracing::warn!(%error, "Failed to revoke the late single app binding");
                                                retry = true;
                                                break;
                                            }
                                        }
                                        if retry { break; }
                                    } else {
                                        self.launch_result(request_id, status, windows, message);
                                        if !self.has_active_shells() { break; }
                                    }
                                },
                                ControlMessage::AppWindowCatalogUpdate { windows } => { self.catalog(windows, &mut video); if self.windows.is_empty() { break; } },
                                ControlMessage::AppWindowStreamBound { window_id, stream_slot, generation, width, height, dpi_scale_percent } => { let binding = Binding { connection_generation: self.generation, window_id, stream_slot, generation }; self.bound(binding, (width, height, dpi_scale_percent), &mut video).await; },
                                ControlMessage::AppWindowPauseNotice { window_id, generation, reason } => {
                                    if let Some(shell) = self.router.shell_for_window(window_id)
                                        && self.windows.get(&shell).is_some_and(|state| state.snapshot.generation == generation)
                                    {
                                        let pending = self.pending_activation.as_ref().is_some_and(|pending| {
                                            pending.shell == shell
                                                && pending.window_id == window_id
                                                && pending.generation == generation
                                        });
                                        if state::is_soft_pause(reason) {
                                            if let Some(state) = self.windows.get_mut(&shell) {
                                                // 软暂停也是输入终止边界；视频帧与 binding 保持不变。
                                                state.set_continuity(None);
                                                state::apply_soft_pause(
                                                    &mut state.snapshot,
                                                    generation,
                                                    reason,
                                                    pending,
                                                );
                                            }
                                            if pending {
                                                self.clear_pending_target(shell, window_id, generation);
                                            }
                                            self.publish(shell);
                                        } else if let Some(state) = self.windows.get_mut(&shell) {
                                            state.paused_slot = state.ticket.and_then(|ticket| ticket.stream_slot).or(state.paused_slot).or(state.snapshot.stream_slot);
                                            video.unbind(window_id);
                                            self.router.unbind(window_id);
                                            state.frames = None;
                                            state.set_continuity(None);
                                            state.snapshot.status = Status::Paused {
                                                reason: state::ui_pause_reason(reason),
                                                can_restore: true,
                                            };
                                            state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
                                            self.hard_pauses.insert(shell, (generation, reason));
                                            if pending {
                                                self.clear_pending_target(shell, window_id, generation);
                                            }
                                            self.publish(shell);
                                        }
                                    }
                                }
                                ControlMessage::PeerCapabilitiesExt { feature_bits, .. } => { self.supports_icons = feature_bits & nndesk_protocol::FEAT_APP_ICONS != 0; self.supports_input_epoch = feature_bits & nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH != 0; if self.request_icons(&transport).await.is_err() { retry = true; break; } },
                                ControlMessage::AppIconsResponse { icons } => {
                                    for icon in icons { for state in self.windows.values_mut().filter(|state| state.app.executable_path == icon.path) { state.snapshot.icon_png = Some(icon.png_bytes.clone().into()); } }
                                    for shell in self.windows.keys().copied().collect::<Vec<_>>() { self.publish(shell); }
                                }
                                ControlMessage::AuthResult { accepted: false, reason, .. } => {
                                    let message = reason.unwrap_or_else(|| "The remote refused authorization".into());
                                    self.end_revoked(message);
                                    revoked = true;
                                    break;
                                }
                                ControlMessage::SessionClosing { reason } => {
                                    self.end_revoked(reason);
                                    revoked = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Err(error @ (nndesk_application::AppError::AuthFailed(_) | nndesk_application::AppError::PermissionDenied(_))) => { self.end_revoked(error.to_string()); revoked = true; break; },
                        Ok(None) | Err(_) => { retry = self.has_active_shells(); break; }
                    }
                }
            }
            self.revoke_bindings();
            token.cancel();
            clipboard.shutdown().await;
            video.shutdown().await;
            let _ = transport
                .close(
                    "standalone session ended",
                    std::time::Instant::now() + std::time::Duration::from_secs(2),
                )
                .await;
            if revoked || self.windows.is_empty() || self.cancel.is_cancelled() {
                break;
            }
            if !retry || !self.has_active_shells() {
                if self.wait_retry().await {
                    attempt = 0;
                    reattach = true;
                    continue;
                }
                break;
            }
            if attempt >= 3 {
                self.publish_connection_status(Status::Failed {
                    message: "Reconnection attempts exhausted. Please retry".into(),
                });
                if self.wait_retry().await {
                    attempt = 0;
                    reattach = true;
                    continue;
                }
                break;
            }
            reattach = true;
            attempt += 1;
            self.disconnected(attempt);
        }
        self.stop_accepting();
        let _ = self.done.send(true);
        let mut sessions = self
            .runtime
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if sessions
            .get(&self.device)
            .is_some_and(|session| session.sender.same_channel(&self.sender))
        {
            sessions.remove(&self.device);
        }
    }
}
