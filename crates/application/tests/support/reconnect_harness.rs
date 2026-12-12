//! 切网重连顶替与跨会话虚拟屏槽位归属回归测试辅助桩（慢速黑洞连接、多槽位虚拟屏计数探针与单次拨号器）。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator,
    HostSessionRecord, ReliableInputEvent, ShutdownDeadline, ViewerConnectRequest,
    ViewerSessionOrchestrator,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{
            BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
            RelayPolicy, TransportEndpoint,
        },
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};

use crate::support::MemoryPeerTransport;

/// 零副作用输入注入测试桩。
#[derive(Default)]
pub struct NoopInjector;

impl InputInjector for NoopInjector {
    /// 接收可靠键盘或剪贴板快捷键事件。
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    /// 接收归一化绝对鼠标移动事件。
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 接收相对鼠标位移事件。
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    /// 兜底释放全部修饰键。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 记录所有活跃虚拟屏槽位与历史卸载令牌的确定性测试桩。
#[derive(Default)]
pub struct SpyVirtualDisplayPort {
    pub fail_restore: std::sync::atomic::AtomicBool,
    next_id: AtomicU16,
    active_by_id: Mutex<BTreeMap<u16, VirtualDisplaySpec>>,
}

impl SpyVirtualDisplayPort {
    /// 创建起始 `display_id = 100` 的虚拟显示器探针桩。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            fail_restore: Default::default(),
            next_id: AtomicU16::new(100),
            active_by_id: Mutex::new(BTreeMap::new()),
        })
    }

    /// 返回当前仍处于激活状态的全部虚拟屏 `(display_id -> VirtualDisplaySpec)` 映射。
    pub fn active_specs(&self) -> BTreeMap<u16, VirtualDisplaySpec> {
        self.active_by_id.lock().expect("spy lock").clone()
    }
}

impl VirtualDisplayPort for SpyVirtualDisplayPort {
    /// 创建或激活指定规格的虚拟显示器槽位。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = format!("vdd-{id}-slot{}-{:?}", spec.slot, spec.mode);
        self.active_by_id.lock().expect("spy lock").insert(id, spec);
        Ok(VirtualDisplayHandle::with_slot_mode(
            id, spec.slot, spec.mode, token,
        ))
    }

    /// 允许模拟驱动拒绝还原，以验证换主失败仍保留原持有者。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        if self.fail_restore.load(Ordering::Relaxed) {
            return Err(AppError::InvalidState("模拟驱动恢复失败".into()));
        }
        self.active_by_id
            .lock()
            .expect("spy lock")
            .remove(&handle.display_id)
            .map(|_| ())
            .ok_or_else(|| AppError::NotFound(format!("missing vdd {}", handle.display_id)))
    }

    /// 清空全部已激活虚拟显示器。
    fn restore_all(&self) -> Result<(), AppError> {
        self.active_by_id.lock().expect("spy lock").clear();
        Ok(())
    }
}

/// 模拟切网后旧 UDP 路径黑洞化的 `PeerTransport` 包装器：`close()` 会挂起指定时长以验证有界关闭与先还原后关流顺序。
pub struct SlowClosePeerTransport {
    pub inner: MemoryPeerTransport,
    pub close_delay: Duration,
}

#[async_trait::async_trait]
impl PeerTransport for SlowClosePeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.inner.send_control(message).await
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        tokio::time::sleep(self.close_delay).await;
        self.inner.close(reason, deadline).await
    }
}

/// 单次拨号适配器：让 `ViewerSessionOrchestrator` 使用预先配对的客户端传输实例。
struct SingleShotViewerEndpoint {
    local_id: EndpointIdentity,
    slot: Mutex<Option<Box<dyn PeerTransport>>>,
}

#[async_trait::async_trait]
impl TransportEndpoint for SingleShotViewerEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        _target: PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        self.slot
            .lock()
            .expect("slot lock")
            .take()
            .ok_or_else(|| AppError::Transport("viewer slot exhausted".to_owned()))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport("viewer does not accept".to_owned()))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造确定性的测试 `EndpointIdentity`。
pub fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_reconnect_{tag}_0123456789")).expect("valid endpoint")
}

/// 构造单块物理显示器描述符。
pub fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("Physical-{id}"),
        model_name: None,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: i32::from(id) * 1920,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 构造带虚拟显示器支持与单物理主屏的 `HostSessionOrchestrator`。
pub fn build_host(vdd: Arc<SpyVirtualDisplayPort>) -> Arc<HostSessionOrchestrator> {
    let mut caps = CodecCapabilities::baseline();
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2400;
    caps.max_fps = 144;
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "desk-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(vdd),
        )
        .expect("build host")
        .with_interactive_desktop(|| true),
    )
}

/// 在给定客户端/服务端传输对上并行执行主控端拨号与被控端入站握手。
pub async fn connect_pair_with_host_transport(
    host: &Arc<HostSessionOrchestrator>,
    viewer_id: EndpointIdentity,
    host_id: EndpointIdentity,
    viewer_transport: Box<dyn PeerTransport>,
    host_transport: Box<dyn PeerTransport>,
    pin: &str,
    caps: CodecCapabilities,
) -> (
    ViewerSessionOrchestrator,
    Result<HostSessionRecord, AppError>,
) {
    let now = Utc::now();
    let host_clone = Arc::clone(host);
    let host_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(
                host_transport,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
    });

    let ep: Arc<dyn TransportEndpoint> = Arc::new(SingleShotViewerEndpoint {
        local_id: viewer_id,
        slot: Mutex::new(Some(viewer_transport)),
    });
    let viewer = ViewerSessionOrchestrator::new(
        ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let _ = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.as_bytes().to_vec(),
                capabilities: caps,
                client_name: "MobileController".to_owned(),
                client_os: DeviceOs::Unknown,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await;

    let host_res = host_task.await.expect("join host handshake");
    (viewer, host_res)
}
