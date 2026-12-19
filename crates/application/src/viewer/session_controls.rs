//! 主控端运行期控制指令扩展：输入注入、画质热切、多槽位虚拟屏增删、单连接多屏分窗订阅、DPI 与安全中转切换。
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
    /// 将宿主已确认的光标模式写回活会话profile，但不发送任何线缆 `UpdateProfile`。
    ///
    /// 仅在模式实际变化且领域状态机接受更新时返回 `true`，防止 rollback 后快照重新出现被拒模式。
    pub fn reconcile_confirmed_cursor_mode(&self, cursor_mode: CursorMode) -> bool {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.profile().cursor_mode == cursor_mode {
            return false;
        }
        let mut profile = guard.session.profile().clone();
        profile.cursor_mode = cursor_mode;
        guard.session.update_profile(profile, Utc::now()).is_ok()
    }

    /// 推流期间热切换画质/帧率/编码器/色度档位，不断开连接直接下发 `UpdateProfile`。
    pub async fn update_profile_hot(&self, profile: StreamProfile) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            guard.session.update_profile(profile.clone(), Utc::now())?;
            guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未建立传输连接".to_owned()))?
        };
        transport
            .send_control(&ControlMessage::UpdateProfile(profile))
            .await
    }

    /// 通过 Plane 0 发送可靠输入事件；观看模式或非推流阶段严格拦截。
    pub async fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::InputReliable(event))
            .await
    }

    /// 通过 Plane 1 Datagram 发送归一化绝对鼠标移动；观看模式下直接返回权限受限错误。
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

    /// 通过 Plane 1 Datagram 发送游戏锁鼠模式下的原始相对鼠标位移增量。
    pub async fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        let seq = self.mouse_seq.fetch_add(1, Ordering::Relaxed);
        transport
            .send_datagram(&DatagramPacket::MouseRelative { seq, dx, dy })
            .await
    }

    /// 窗口失焦、切换本地保留快捷键或断开前立即发送 `ReleaseAllModifiers`，彻底消除远端卡键。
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

    /// 检测到丢帧或用户手动刷新时通过 Plane 0 立即向被控端请求 IDR 关键帧。
    pub async fn request_idr(&self, reason: IdrReason) -> Result<(), AppError> {
        let (transport, display_id) = {
            let guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
            (transport, guard.active_display_id.unwrap_or(0))
        };
        transport
            .send_control(&ControlMessage::RequestIdr { display_id, reason })
            .await
    }

    /// 针对特定副屏窗口单独请求 IDR 关键帧（用于单连接多屏独立解码器恢复）。
    pub async fn request_idr_for_display(
        &self,
        display_id: u16,
        reason: IdrReason,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
        transport
            .send_control(&ControlMessage::RequestIdr { display_id, reason })
            .await
    }

    /// 切换目标远端主观察显示器，并同步更新本地活跃显示器标识。
    pub async fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            if !guard.displays.is_empty()
                && !guard.displays.iter().any(|item| item.id == display_id)
            {
                return Err(AppError::NotFound(format!("未找到显示器 #{display_id}")));
            }
            let transport = guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
            guard.active_display_id = Some(display_id);
            guard.subscribed_displays.insert(display_id);
            transport
        };
        transport
            .send_control(&ControlMessage::SwitchDisplay { display_id })
            .await
    }

    /// 按槽位请求挂载扩展虚拟显示器或切换独占超级屏（观看模式下拦截）。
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

    /// 单独拔除并销毁指定远端虚拟显示器（观看模式下拦截）。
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

    /// 单连接多屏独立分窗：在同一 `LiveViewerSession` 下订阅副屏视频流。
    pub async fn subscribe_display(
        &self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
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

    /// 单连接多屏独立分窗：关闭拆出的副屏窗口时仅退订该副屏视频流，绝不断开主连接。
    pub async fn unsubscribe_display(&self, display_id: u16) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
            guard.subscribed_displays.remove(&display_id);
            transport
        };
        transport
            .send_control(&ControlMessage::UnsubscribeDisplay { display_id })
            .await
    }

    /// 调整远端指定显示器的系统 DPI 缩放比例（100%..=200%）。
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

    /// 仅针对当前远控会话切换强制安全中转（Relay）路径。
    pub async fn set_force_relay(&self, enabled: bool) -> Result<(), AppError> {
        let transport = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let transport = guard
                .transport
                .clone()
                .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
            guard.force_relay = enabled;
            transport
        };
        transport.set_p2p_force_relay(enabled);
        transport
            .send_control(&ControlMessage::SetForceRelay { enabled })
            .await
    }

    /// 切换被控端采集系统播放音频的目标输出设备。
    pub async fn select_audio_output_device(
        &self,
        device_id: Option<String>,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::SelectAudioOutputDevice { device_id })
            .await
    }

    /// 切换被控端注入主控麦克风的目标输入/虚拟声卡设备。
    pub async fn select_audio_input_device(
        &self,
        device_id: Option<String>,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport
            .send_control(&ControlMessage::SelectAudioInputDevice { device_id })
            .await
    }

    /// 按会话代次更新远端宿主机操作系统、可选真实计算机名与平台能力矩阵。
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

    /// 按会话代次记录被控端上报的 `PeerCapabilitiesExt`（真实硬编状态、采集后端与扩展特性位）。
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

    /// 读取当前会话缓存的被控端扩展能力快照（旧版被控端未上报时为 `None`）。
    pub fn remote_capabilities_ext(&self) -> Option<PeerCapabilitiesExtInfo> {
        self.state
            .lock()
            .expect("viewer state mutex poisoned")
            .remote_capabilities_ext
            .clone()
    }

    /// 向对端发送本端 `PeerCapabilitiesExt` 扩展能力握手帧（观看模式同样允许）。
    pub async fn send_peer_capabilities_ext(
        &self,
        ext: PeerCapabilitiesExtInfo,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
        transport.send_control(&ext.to_message()).await
    }

    /// 发送无感链路诊断探针请求（只读探测，观看模式同样允许）。
    pub async fn send_diag_probe_request(
        &self,
        probe_id: u64,
        client_send_us: u64,
        echo_bytes: u32,
        uplink_payload: Vec<u8>,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
        transport
            .send_control(&ControlMessage::DiagProbeRequest {
                probe_id,
                client_send_us,
                echo_bytes,
                uplink_payload,
            })
            .await
    }

    /// 请求被控端返回增强应用目录 V2（含英文名、运行态与窗口标题）。
    pub async fn request_apps_catalog_v2(&self) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
        transport
            .send_control(&ControlMessage::ListAppsCatalogV2)
            .await
    }

    /// 请求被控端对活动窗口执行或还原移动端画布就地自适应（会改动远端窗口几何，观看模式严格拦截）。
    pub async fn send_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<(), AppError> {
        let transport = self.require_control_transport()?;
        transport.send_control(&params.to_message()).await
    }

    /// 发送 WebRTC P2P 升级或回退信令（已鉴权会话的传输层升级，观看模式同样允许）。
    pub async fn send_webrtc_signal(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        mid: Option<String>,
        mline_index: Option<u16>,
    ) -> Result<(), AppError> {
        let transport = self
            .active_transport()
            .ok_or_else(|| AppError::InvalidState("会话尚未连接".to_owned()))?;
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
