//! 会话命令桥接扩展动作实现（截屏、诊断导出、拖拽上传、精确窗口句柄操作、音频控制与主/副屏安全退出隔离）：
//! - 严格保证拆出的独立副屏窗口关闭/退出时仅退订该 `display_id` 并销毁副屏窗口，
//!   **绝不误断主连接，也绝不误触发远端自动锁屏**！
//!
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nndesk_application::{
    BulkChannelKind, ControlMessage, RemotePowerAction, ShutdownDeadline, SystemControlKind,
    ports::media::VirtualDisplaySpec,
};
use nndesk_domain::VirtualDisplayMode;
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tracing::warn;

use super::DesktopSessionBridge;
use crate::{
    runtime::WindowCommand,
    win_window_ops::{
        set_foreground_window_always_on_top, set_foreground_window_mini_mode,
        set_foreground_window_opacity, set_session_window_always_on_top,
        set_session_window_mini_mode, set_session_window_opacity,
    },
};

impl DesktopSessionBridge {
    /// 切换被控端物理扬声器静音状态。
    pub(super) fn set_host_muted_impl(&self, muted: bool) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "The current session is not connected yet".to_owned())?;
        self.session.begin_host_mute_request(muted);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::MuteHostAudio { muted })
                .await
            {
                session.apply_host_mute_ack(false);
                session.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::MuteHostAudio,
                    accepted: false,
                    detail: Some(format!("Failed to send the command: {err}")),
                });
            }
        });
        Ok(())
    }

    /// 切换主控端本地麦克风向被控端虚拟声卡直通（远端未声明 `supports_mic_passthrough` 时诚实拦截报错，绝不误走公放）。
    pub(super) fn set_mic_passthrough_impl(&self, enabled: bool) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "The current session is not connected yet".to_owned())?;
        if enabled
            && self
                .session
                .snapshot()
                .remote_capabilities
                .as_ref()
                .is_none_or(|caps| !caps.supports_mic_passthrough)
        {
            return Err(
                "The host has no paired virtual sound card configured; configure it in “Settings → Drivers” on the host to enable the virtual microphone"
                    .to_owned(),
            );
        }
        self.session.set_mic_requested(enabled);
        if !enabled {
            self.session.mic_passthrough.store(false, Ordering::Release);
            self.session.stop_mic_capture_if_idle();
        }
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::SetMicPassthrough { enabled })
                .await
            {
                if enabled {
                    session.set_mic_requested(false);
                    session.stop_mic_capture_if_idle();
                }
                session.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::MicPassthrough,
                    accepted: false,
                    detail: Some(format!("Failed to send the command: {err}")),
                });
            }
        });
        Ok(())
    }

    /// 切换主控端向被控端物理扬声器实时外放的语音对讲通道（远端未声明 `supports_voice_intercom` 时诚实拦截）。
    ///
    /// 防呆约束：仅在虚拟麦克风与语音对讲两路都关闭时停止本机麦克风采集推流，防止互斥切换时误断流。
    pub(super) fn set_voice_intercom_impl(&self, enabled: bool) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "The current session is not connected yet".to_owned())?;
        if enabled
            && self
                .session
                .snapshot()
                .remote_capabilities
                .as_ref()
                .is_none_or(|caps| !caps.supports_voice_intercom)
        {
            return Err(
                "The remote host did not declare support for the speaker voice chat channel"
                    .to_owned(),
            );
        }
        self.session.set_voice_intercom_requested(enabled);
        if !enabled {
            self.session.voice_intercom.store(false, Ordering::Release);
            self.session.stop_mic_capture_if_idle();
        }
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::SetVoiceIntercom { enabled })
                .await
            {
                if enabled {
                    session.set_voice_intercom_requested(false);
                    session.stop_mic_capture_if_idle();
                }
                session.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::VoiceIntercom,
                    accepted: false,
                    detail: Some(format!("Failed to send the command: {err}")),
                });
            }
        });
        Ok(())
    }

    /// 针对当前精确会话窗口设置置顶状态（绝不误依赖 `GetForegroundWindow()`）。
    pub(super) fn set_always_on_top_impl(&self, enabled: bool) -> Result<(), String> {
        if let Some(target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            return set_session_window_always_on_top(&target, enabled);
        }
        set_foreground_window_always_on_top(enabled)
    }

    /// 针对当前精确会话窗口设置不透明度（100%/80%/60%/40%）。
    pub(super) fn set_window_opacity_impl(&self, opacity: f32) -> Result<(), String> {
        if let Some(target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            return set_session_window_opacity(&target, opacity);
        }
        set_foreground_window_opacity(opacity)
    }

    /// 针对当前精确会话窗口切换小窗悬浮监控模式。
    pub(super) fn set_mini_window_mode_impl(&self, enabled: bool) -> Result<(), String> {
        if let Some(target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            return set_session_window_mini_mode(&target, enabled);
        }
        set_foreground_window_mini_mode(enabled, self.session.session_id())
    }

    /// 读取或按需首次探测本机物理主显示器规格。
    pub(super) fn local_display_spec_impl(&self) -> Option<VirtualDisplaySpec> {
        if let Some(spec) = self.session.local_display_spec() {
            return Some(spec);
        }
        if self.local_display_probed.swap(true, Ordering::AcqRel) {
            return None;
        }
        let displays = nndesk_media::CaptureFactory::enumerate_displays().ok()?;
        let spec = crate::runtime::primary_local_display_spec(&displays)?;
        self.session.set_local_display_spec(Some(spec));
        Some(spec)
    }

    /// 截取当前窗口（主屏或指定独立副屏）最近一帧画面并导出为 PNG 文件。
    pub(super) fn capture_screenshot_impl(&self) -> Result<String, String> {
        let frame = self
            .session
            .last_frame_snapshot_for(self.secondary_display_id)
            .ok_or_else(|| "No remote desktop frame to capture has been received yet".to_owned())?;
        let dir = self.session.diagnostics_dir.join("screenshots");
        fs::create_dir_all(&dir)
            .map_err(|err| format!("Failed to create the screenshot directory: {err}"))?;
        let filename = format!("nndesk-{}.png", Utc::now().format("%Y%m%d-%H%M%S"));
        let path = dir.join(&filename);
        let mut rgba = Vec::with_capacity((frame.width * frame.height * 4) as usize);
        let stride = frame.stride as usize;
        let row_bytes = (frame.width * 4) as usize;
        for row in 0..frame.height as usize {
            let start = row * stride;
            let end = start + row_bytes;
            if end > frame.data.len() {
                return Err("The current frame buffer is too short to encode a PNG".to_owned());
            }
            for px in frame.data[start..end].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&rgba, frame.width, frame.height, ExtendedColorType::Rgba8)
            .map_err(|err| format!("Failed to encode the PNG screenshot: {err}"))?;
        fs::write(&path, &png_bytes)
            .map_err(|err| format!("Failed to save the screenshot file: {err}"))?;
        Ok(format!("Screenshot saved to {}", path.display()))
    }

    /// 导出当前会话网络遥测、编解码协商与多屏订阅诊断报告。
    pub(super) fn export_diagnostics_impl(&self) -> Result<String, String> {
        let dir = self.session.diagnostics_dir.join("diagnostics");
        fs::create_dir_all(&dir)
            .map_err(|err| format!("Failed to create the diagnostics directory: {err}"))?;
        let snap = self.session.snapshot();
        let report = serde_json::json!({
            "exported_at": Utc::now().to_rfc3339(),
            "device_name": self.session.device_name(),
            "session_id": snap.session_id.to_string(),
            "secondary_display_id": self.secondary_display_id,
            "detached_displays": self.session.detached_display_ids(),
            "generation": snap.generation.0,
            "phase": format!("{:?}", snap.phase),
            "access_mode": format!("{:?}", snap.access_mode),
            "force_relay": snap.force_relay,
            "telemetry": snap.telemetry,
            "displays": snap.displays,
            "last_error": snap.last_error,
        });
        let path = dir.join(format!(
            "nndesk-diag-{}.json",
            Utc::now().format("%Y%m%d-%H%M%S")
        ));
        let content = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("Failed to serialize the diagnostic report: {err}"))?;
        fs::write(&path, content)
            .map_err(|err| format!("Failed to write the diagnostic report: {err}"))?;
        Ok(format!("Diagnostic logs exported to {}", path.display()))
    }

    /// 上传拖拽到当前远控画布上的本地文件列表（按 `effective_device_id` 精确归属，支持可选落点坐标）。
    ///
    /// 当提供 `drop_target = Some((display_id, x_norm, y_norm))` 时，通过向后兼容的
    /// `/@drop/{display_id}/{x_norm}/{y_norm}` 标记交由被控端探测光标下方桌面/资源管理器真实目录。
    pub(super) fn upload_dropped_files_at_impl(
        &self,
        paths: Vec<String>,
        drop_target: Option<(u16, u16, u16)>,
    ) -> Result<(), String> {
        if paths.is_empty() {
            return Err("No local file path to upload was provided".to_owned());
        }
        let transport = self.session.active_transport().ok_or_else(|| {
            "The session is not connected, so files cannot be uploaded".to_owned()
        })?;
        let target_marker = drop_target
            .map(|(display_id, x_norm, y_norm)| format!("/@drop/{display_id}/{x_norm}/{y_norm}"));
        if let Some(mgr) = &self.transfer_manager {
            let endpoint_id = self.session.snapshot().target_endpoint.as_str().to_owned();
            mgr.spawn_uploads_at(
                &self.session.runtime,
                transport,
                Some(self.session.effective_device_id()),
                endpoint_id,
                paths,
                target_marker,
            );
            return Ok(());
        }

        self.session.runtime.spawn(async move {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            for local_path in paths {
                let file_name = Path::new(&local_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload.bin")
                    .to_owned();
                if let Ok(stream) = transport
                    .open_bulk_stream(BulkChannelKind::FileTransfer)
                    .await
                {
                    let _ = crate::transfer_manager::upload_file_streaming(
                        &*stream,
                        Path::new(&local_path),
                        file_name,
                        &cancel_flag,
                        |_| {},
                    )
                    .await;
                    let _ = stream.close().await;
                }
            }
        });
        Ok(())
    }

    /// 退出窗口或断开连接：若当前为拆出的副屏窗口，仅执行 `merge_display_window` 退订副屏，绝不断主连接！
    pub(super) fn disconnect_impl(&self, reason: &str) -> Result<(), String> {
        if let Some(sec_id) = self.secondary_display_id {
            return self.merge_display_window_internal(sec_id);
        }
        let session = Arc::clone(&self.session);
        let session_id = session.session_id();
        let window_cmd_tx = self.window_cmd_tx.clone();
        let reason = reason.to_owned();
        self.session.runtime.spawn(async move {
            if let Some(tx) = window_cmd_tx {
                let _ = tx.send(WindowCommand::CloseSessionWindow { session_id });
            }
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(4));
            if let Err(err) = session.disconnect_and_stop(&reason, deadline).await {
                warn!("Controller graceful disconnect failed: {err}");
            }
        });
        Ok(())
    }

    /// 原子执行可选锁屏与断开会话；若当前为拆出的副屏窗口，严禁发送 `LockScreen`，仅退订并关闭副屏窗口！
    pub(super) fn disconnect_with_auto_lock_impl(
        &self,
        lock_before_disconnect: bool,
    ) -> Result<(), String> {
        if let Some(sec_id) = self.secondary_display_id {
            return self.merge_display_window_internal(sec_id);
        }
        let session = Arc::clone(&self.session);
        let session_id = session.session_id();
        let window_cmd_tx = self.window_cmd_tx.clone();
        self.session.runtime.spawn(async move {
            session.set_lock_on_disconnect(false);
            if lock_before_disconnect && let Some(transport) = session.active_transport() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(1500),
                    transport
                        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen)),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let reason = if lock_before_disconnect {
                "User disconnected the session and locked the screen automatically"
            } else {
                "User exited remote control"
            };
            if let Some(tx) = window_cmd_tx {
                let _ = tx.send(WindowCommand::CloseSessionWindow { session_id });
            }
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(4));
            if let Err(err) = session.disconnect_and_stop(reason, deadline).await {
                warn!("Controller auto lock and disconnect failed: {err}");
            }
        });
        Ok(())
    }

    /// 退订指定副屏并通知窗口管理器关闭对应的独立副屏窗口。
    pub(super) fn merge_display_window_internal(&self, display_id: u16) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        let session_id = session.session_id();
        let window_cmd_tx = self.window_cmd_tx.clone();
        self.session.runtime.spawn(async move {
            let _ = session.unsubscribe_detached_display(display_id).await;
            if let Some(tx) = window_cmd_tx {
                let _ = tx.send(WindowCommand::CloseSecondaryDisplayWindow {
                    session_id,
                    display_id,
                });
            }
        });
        Ok(())
    }

    pub(super) fn request_virtual_display_impl(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<(), String> {
        if spec.mode == VirtualDisplayMode::SuperScreenExclusive || spec.make_primary {
            let orch = Arc::clone(&self.session.orchestrator);
            self.session.runtime.spawn(async move {
                if let Err(err) = orch
                    .attach_virtual_display(
                        0,
                        spec.width,
                        spec.height,
                        u32::from(spec.refresh_hz),
                        VirtualDisplayMode::SuperScreenExclusive,
                    )
                    .await
                {
                    warn!("Failed to mount the remote dedicated super display: {err}");
                }
            });
            return Ok(());
        }
        self.attach_virtual_display_impl(
            spec.slot,
            spec.width,
            spec.height,
            u32::from(spec.refresh_hz),
        )
    }

    pub(super) fn attach_virtual_display_impl(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch
                .attach_virtual_display(slot, width, height, refresh_hz, VirtualDisplayMode::Extend)
                .await
            {
                sess.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted: false,
                    detail: Some(err.to_string()),
                });
            }
        });
        Ok(())
    }

    pub(super) fn detach_virtual_display_impl(&self, display_id: u16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.detach_virtual_display(display_id).await {
                sess.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted: false,
                    detail: Some(err.to_string()),
                });
            }
        });
        Ok(())
    }

    pub(super) fn detach_display_window_impl(&self, display_id: u16) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or_else(|| "The current session has no window manager mounted, so a separate secondary display window cannot be split out".to_owned())?
            .clone();
        let snap = self.session.snapshot();
        if self.secondary_display_id.is_none()
            && snap.active_display_id == Some(display_id)
            && let Some(other) = snap.displays.iter().find(|d| d.id != display_id)
        {
            let _ = self.switch_display(other.id);
        }
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            let _ = session.subscribe_detached_display(display_id).await;
        });
        tx.send(WindowCommand::OpenSecondaryDisplayWindow {
            session: Arc::clone(&self.session),
            display_id,
        })
        .map_err(|err| {
            format!("Failed to send the command to open a separate secondary display window: {err}")
        })
    }

    /// 通过 Plane 0 向被控端发送 `ControlMessage::RequestInputElevation`，请求启用高权限系统服务接管输入注入。
    ///
    /// 设计约束：复用异步 `spawn_control` 通道与 `SystemControlKind::InputElevationRequired` 回执分类，确保 GPUI 主线程 0ms 返回且发送失败时自动生成诚实失败回执。
    pub(super) fn request_input_elevation_impl(&self) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::RequestInputElevation,
            "request_input_elevation",
        )
    }
}
