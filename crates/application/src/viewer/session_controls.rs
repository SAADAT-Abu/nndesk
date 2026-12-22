//! Viewer runtime control command extensions: input injection, quality hot switching,
//! adding/removing multi-slot virtual displays, single-connection multi-display window
//! subscriptions, DPI and secure relay switching.
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use chrono::Utc;
use nndesk_domain::{CursorMode, DeviceOs, SessionGeneration, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{
    ControlMessage, DatagramPacket, HostPlatformCapabilities, IdrReason, MobileViewportFitParams,
    PeerCapabilitiesExtInfo, ReliableInputEvent, WebRtcSignalKind,
};

use crate::{
    error::AppError, ports::storage::is_placeholder_device_name,
    viewer::session_orchestrator::ViewerSessionOrchestrator,
};

impl ViewerSessionOrchestrator {
    /// Writes the host-confirmed cursor mode back to the live session profile without sending any
    /// wire `UpdateProfile`.
    ///
    /// Returns `true` only when the mode actually changed and the domain state machine accepted the
    /// update, so a refused mode cannot reappear in the snapshot after a rollback.
    pub fn reconcile_confirmed_cursor_mode(&self, cursor_mode: CursorMode) -> bool {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.profile().cursor_mode == cursor_mode {
            return false;
        }
        let mut profile = guard.session.profile().clone();
        profile.cursor_mode = cursor_mode;
        guard.session.update_profile(profile, Utc::now()).is_ok()
    }

    /// Hot-switches quality/frame rate/encoder/chroma tier while streaming, sending `UpdateProfile`
    /// directly without disconnecting.
    pub async fn update_profile_hot(&self, profile: StreamProfile) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            guard.session.update_profile(profile.clone(), Utc::now())?;
            guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session has no transport connection yet".to_owned())
            })?
        };
        transport
            .send_control(&ControlMessage::UpdateProfile(profile))
            .await
    }

    /// Sends a reliable input event over Plane 0; strictly blocked in view mode or outside the
    /// streaming stage.
    pub async fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::InputReliable(event))
            .await
    }

    /// Sends normalized absolute mouse movement over Plane 1 datagrams; returns a permission error
    /// directly in view mode.
    pub async fn send_mouse_move(
        &self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        let seq = self.mouse_seq.fetch_add(1, Ordering::Relaxed);
        transport
            .send_datagram(&DatagramPacket::MouseMove {
                seq,
                display_id,
                x_norm,
                y_norm,
            })
            .await
    }

    /// Sends raw relative mouse deltas in game mouse lock mode over Plane 1 datagrams.
    pub async fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        let seq = self.mouse_seq.fetch_add(1, Ordering::Relaxed);
        transport
            .send_datagram(&DatagramPacket::MouseRelative { seq, dx, dy })
            .await
    }

    /// Sends `ReleaseAllModifiers` immediately when the window loses focus, a locally reserved
    /// shortcut is used or before disconnecting, eliminating stuck keys on the remote.
    pub async fn release_all_modifiers(&self) -> Result<(), AppError> {
        let transport = {
            let guard = self.state.lock().expect("viewer state mutex poisoned");
            if !guard.session.can_send_input() {
                return Ok(());
            }
            guard.transport.clone()
        };
        if let Some(transport) = transport {
            transport
                .send_control(&ControlMessage::InputReliable(
                    ReliableInputEvent::ReleaseAllModifiers,
                ))
                .await?;
        }
        Ok(())
    }

    /// Requests an IDR keyframe from the host over Plane 0 immediately on frame loss detection or a
    /// manual refresh by the user.
    pub async fn request_idr(&self, reason: IdrReason) -> Result<(), AppError> {
        let (transport, display_id) = {
            let guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session is not connected yet".to_owned())
            })?;
            (transport, guard.active_display_id.unwrap_or(0))
        };
        transport
            .send_control(&ControlMessage::RequestIdr { display_id, reason })
            .await
    }

    /// Requests an IDR keyframe for a specific secondary display window (for recovering independent
    /// decoders in single-connection multi-display).
    pub async fn request_idr_for_display(
        &self,
        display_id: u16,
        reason: IdrReason,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("The session is not connected yet".to_owned()))?;
        transport
            .send_control(&ControlMessage::RequestIdr { display_id, reason })
            .await
    }

    /// Switches the target remote primary viewed display and updates the local active display ID
    /// accordingly.
    pub async fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            if !guard.displays.is_empty()
                && !guard.displays.iter().any(|item| item.id == display_id)
            {
                return Err(AppError::NotFound(format!(
                    "Display #{display_id} not found"
                )));
            }
            let transport = guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session is not connected yet".to_owned())
            })?;
            guard.active_display_id = Some(display_id);
            guard.subscribed_displays.insert(display_id);
            transport
        };
        transport
            .send_control(&ControlMessage::SwitchDisplay { display_id })
            .await
    }

    /// Requests attaching an extended virtual display by slot or switching to the exclusive super
    /// display (blocked in view mode).
    pub async fn attach_virtual_display(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
        mode: VirtualDisplayMode,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            })
            .await
    }

    /// Detaches and destroys the given remote virtual display (blocked in view mode).
    pub async fn detach_virtual_display(&self, display_id: u16) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            guard.subscribed_displays.remove(&display_id);
        }
        transport
            .send_control(&ControlMessage::DetachVirtualDisplay { display_id })
            .await
    }

    /// Single-connection multi-display windows: subscribes to a secondary display's video stream
    /// within the same `LiveViewerSession`.
    pub async fn subscribe_display(
        &self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session is not connected yet".to_owned())
            })?;
            guard.subscribed_displays.insert(display_id);
            transport
        };
        transport
            .send_control(&ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            })
            .await
    }

    /// Single-connection multi-display windows: closing a split-off secondary window only
    /// unsubscribes that display's video stream and never disconnects the main connection.
    pub async fn unsubscribe_display(&self, display_id: u16) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session is not connected yet".to_owned())
            })?;
            guard.subscribed_displays.remove(&display_id);
            transport
        };
        transport
            .send_control(&ControlMessage::UnsubscribeDisplay { display_id })
            .await
    }

    /// Adjusts the system DPI scale of a given remote display (100%..=200%).
    pub async fn set_display_dpi_scale(
        &self,
        display_id: u16,
        scale_percent: u16,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::SetDisplayDpiScale {
                display_id,
                scale_percent,
            })
            .await
    }

    /// Toggles the forced secure relay path for the current remote session only.
    pub async fn set_force_relay(&self, enabled: bool) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard.transport.clone().ok_or_else(|| {
                AppError::InvalidState("The session is not connected yet".to_owned())
            })?;
            guard.force_relay = enabled;
            transport
        };
        transport.set_p2p_force_relay(enabled);
        transport
            .send_control(&ControlMessage::SetForceRelay { enabled })
            .await
    }

    /// Switches the output device the host captures system playback audio from.
    pub async fn select_audio_output_device(
        &self,
        device_id: Option<String>,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::SelectAudioOutputDevice { device_id })
            .await
    }

    /// Switches the input/virtual sound card device the host injects the viewer's microphone into.
    pub async fn select_audio_input_device(
        &self,
        device_id: Option<String>,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::SelectAudioInputDevice { device_id })
            .await
    }

    /// Updates the remote host's OS, optional real computer name and platform capability matrix per
    /// session generation.
    pub fn update_remote_host_info(
        &self,
        generation: SessionGeneration,
        host_os: DeviceOs,
        host_name: Option<String>,
        capabilities: HostPlatformCapabilities,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        guard.remote_os = Some(host_os);
        if let Some(raw_name) = host_name {
            let trimmed = raw_name.trim();
            if !is_placeholder_device_name(trimmed) {
                guard.remote_host_name = Some(trimmed.chars().take(64).collect());
            }
        }
        guard.remote_capabilities = Some(capabilities);
        Ok(())
    }

    /// Records the `PeerCapabilitiesExt` reported by the host per session generation (real hardware
    /// encode state, capture backend and extension feature bits).
    pub fn update_remote_capabilities_ext(
        &self,
        generation: SessionGeneration,
        ext: PeerCapabilitiesExtInfo,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        guard.remote_capabilities_ext = Some(ext);
        Ok(())
    }

    /// Reads the host extended capability snapshot cached for the current session (`None` when an
    /// older host did not report it).
    pub fn remote_capabilities_ext(&self) -> Option<PeerCapabilitiesExtInfo> {
        self.state
            .lock()
            .expect("viewer state mutex poisoned")
            .remote_capabilities_ext
            .clone()
    }

    /// Sends this side's `PeerCapabilitiesExt` extended capability handshake frame to the peer
    /// (also allowed in view mode).
    pub async fn send_peer_capabilities_ext(
        &self,
        ext: PeerCapabilitiesExtInfo,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("The session is not connected yet".to_owned()))?;
        transport.send_control(&ext.to_message()).await
    }

    /// Sends a transparent link diagnostics probe request (read-only probe, also allowed in view
    /// mode).
    pub async fn send_diag_probe_request(
        &self,
        probe_id: u64,
        client_send_us: u64,
        echo_bytes: u32,
        uplink_payload: Vec<u8>,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("The session is not connected yet".to_owned()))?;
        transport
            .send_control(&ControlMessage::DiagProbeRequest {
                probe_id,
                client_send_us,
                echo_bytes,
                uplink_payload,
            })
            .await
    }

    /// Requests the host's enhanced app catalog V2 (with English names, running state and window
    /// titles).
    pub async fn request_apps_catalog_v2(&self) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("The session is not connected yet".to_owned()))?;
        transport
            .send_control(&ControlMessage::ListAppsCatalogV2)
            .await
    }

    /// Asks the host to apply or restore in-place mobile canvas adaptation of the active window
    /// (changes remote window geometry, strictly blocked in view mode).
    pub async fn send_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport.send_control(&params.to_message()).await
    }

    /// Sends WebRTC P2P upgrade or fallback signalling (transport upgrade of an authenticated
    /// session, also allowed in view mode).
    pub async fn send_webrtc_signal(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        mid: Option<String>,
        mline_index: Option<u16>,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("The session is not connected yet".to_owned()))?;
        transport
            .send_control(&ControlMessage::WebRtcSignal {
                kind,
                payload,
                mid,
                mline_index,
            })
            .await
    }
}
