//! 无头被控端剪贴板防回环发送泵与断线系统控制清理 E2E 测试子集。
//! @author kongweiguang

use super::*;

/// 验证端到端 250ms 剪贴板防回环发送泵、`UpdateProfile.clipboard_sync` 动态开关，
/// 以及电源/安全指令真实接入 `SystemControlAdapter` 且断开自动解锁与恢复隐私屏。
#[tokio::test]
async fn headless_host_e2e_clipboard_pump_and_system_control_cleanup() -> TestResult {
    let tmp = TempDirGuard::new("wave6a")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x55u8; 32]));
    let vdisp = Arc::new(RecordingVirtualDisplay::default());
    let clip_backend = Arc::new(MemoryClipboardBackend::new());
    let sys_backend = Arc::new(RecordingSystemControlBackend::default());
    let sys_adapter = SystemControlAdapter::with_backend(sys_backend.clone());

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        isolated_host_config_with_io(
            layout,
            master_key,
            Arc::clone(&vdisp),
            Arc::clone(&clip_backend),
            sys_adapter.clone(),
        ),
    )
    .await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    profile.clipboard_sync = true;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Wave6A-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    // 1. 被控端本地复制内容后，250ms 剪贴板发送泵应主动通过 Plane 0 推送 `ClipboardUpdate` 给主控端。
    clip_backend.write_raw(&ClipboardPayload::Text("host-local-copy-1".to_owned()))?;
    let mut received_clip = None;
    let clip_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < clip_deadline {
        let remain = clip_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(ControlMessage::ClipboardUpdate(payload)))) => {
                received_clip = Some(payload);
                break;
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }
    assert_eq!(
        received_clip,
        Some(ClipboardPayload::Text("host-local-copy-1".to_owned()))
    );

    // 2. 主控端反向写入被控端剪贴板：被控端写入内存剪贴板且 `blake3` 抑制回环，不得把同一文本回传给主控端。
    transport
        .send_control(&ControlMessage::ClipboardUpdate(ClipboardPayload::Text(
            "viewer-sync-text".to_owned(),
        )))
        .await?;
    let write_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < write_deadline {
        if clip_backend.read_raw()? == Some(ClipboardPayload::Text("viewer-sync-text".to_owned())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        clip_backend.read_raw()?,
        Some(ClipboardPayload::Text("viewer-sync-text".to_owned()))
    );
    // 在 `clipboard_sync == true` 下等待超过一个 250ms 轮询周期，确认 `blake3` 防回环拦截了刚刚写入的远端文本。
    let echo_deadline = Instant::now() + Duration::from_millis(380);
    while Instant::now() < echo_deadline {
        let remain = echo_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(ControlMessage::ClipboardUpdate(payload)))) => {
                return Err(format!("远端写入剪贴板后发生回环广播：{payload:?}").into());
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }

    // 3. 关闭 `clipboard_sync` 并触发电源/安全指令，验证动态门控与真实系统控制调用。
    let mut muted_profile = profile;
    muted_profile.clipboard_sync = false;
    transport
        .send_control(&ControlMessage::UpdateProfile(muted_profile))
        .await?;
    transport
        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen))
        .await?;
    transport
        .send_control(&ControlMessage::PowerAction(
            RemotePowerAction::SendCtrlAltDel,
        ))
        .await?;
    transport
        .send_control(&ControlMessage::LockRemoteInput { locked: true })
        .await?;
    transport
        .send_control(&ControlMessage::PrivacyScreen { enabled: true })
        .await?;

    let ctrl_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ctrl_deadline {
        let events = sys_backend.snapshot();
        if events.iter().any(|e| e == "privacy_screen:true")
            && events.iter().any(|e| e == "input_locked:true")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let active_events = sys_backend.snapshot();
    assert!(active_events.iter().any(|e| e == "lock_screen"));
    assert!(active_events.iter().any(|e| e == "send_ctrl_alt_del"));
    assert!(sys_adapter.is_remote_input_locked());
    assert!(sys_adapter.is_privacy_screen_enabled());

    // 在 `clipboard_sync = false` 状态下修改被控端本地剪贴板，超过两个 250ms 周期也不应收到推送。
    clip_backend.write_raw(&ClipboardPayload::Text(
        "suppressed-when-disabled".to_owned(),
    ))?;
    let quiet_deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < quiet_deadline {
        let remain = quiet_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(ControlMessage::ClipboardUpdate(payload)))) => {
                return Err(
                    format!("clipboard_sync=false 时不应发送剪贴板更新：{payload:?}").into(),
                );
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }

    // 4. 主控端正常断开会话：被控端必须自动解除物理键鼠锁定并关闭隐私黑屏。
    transport
        .send_control(&ControlMessage::SessionClosing {
            reason: "viewer closed".to_owned(),
        })
        .await?;
    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < cleanup_deadline
        && (sys_adapter.is_remote_input_locked() || sys_adapter.is_privacy_screen_enabled())
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!sys_adapter.is_remote_input_locked());
    assert!(!sys_adapter.is_privacy_screen_enabled());
    let final_events = sys_backend.snapshot();
    assert!(final_events.iter().any(|e| e == "input_locked:false"));
    assert!(final_events.iter().any(|e| e == "privacy_screen:false"));

    let _ = transport
        .close("test done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}

/// 慢写且记录完成顺序的被控端剪贴板后端，验证粘贴按键不会抢在异步剪贴板落盘前注入。
struct OrderedSlowClipboardBackend {
    log: Arc<Mutex<Vec<&'static str>>>,
}

impl ClipboardBackend for OrderedSlowClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(None)
    }

    /// 模拟 Windows 剪贴板写入耗时，仅在真正完成后记录日志。
    fn write_raw(&self, _payload: &ClipboardPayload) -> Result<(), InfraError> {
        std::thread::sleep(Duration::from_millis(80));
        self.log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("clipboard_write");
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        None
    }
}

/// 记录按键注入顺序的观测型输入注入器。
struct OrderedInjector {
    log: Arc<Mutex<Vec<&'static str>>>,
}

impl InputInjector for OrderedInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::Key { .. }) {
            self.log
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push("input_key");
        }
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

/// 无头被控端在注入粘贴按键前必须等待异步剪贴板写入落盘，避免 `Ctrl+V` 抢跑旧剪贴板。
#[tokio::test]
async fn headless_host_waits_for_pending_clipboard_write_before_paste_input() -> TestResult {
    use nndesk_protocol::{KeyState, ModifierFlags};

    let tmp = TempDirGuard::new("clipboard-order")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x33u8; 32]));
    let vdisp = Arc::new(RecordingVirtualDisplay::default());
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let clipboard_backend: Arc<dyn ClipboardBackend> = Arc::new(OrderedSlowClipboardBackend {
        log: Arc::clone(&order_log),
    });
    let log_for_injector = Arc::clone(&order_log);
    let injector_factory: InjectorFactoryFn = Arc::new(move |_displays| {
        Ok(Box::new(OrderedInjector {
            log: Arc::clone(&log_for_injector),
        }))
    });
    let config = isolated_host_config_with_clipboard_and_injector(
        layout,
        master_key,
        Arc::clone(&vdisp),
        clipboard_backend,
        SystemControlAdapter::with_backend(Arc::new(RecordingSystemControlBackend::default())),
        injector_factory,
    );
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config).await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    profile.clipboard_sync = true;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Clipboard-Order-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;
    transport
        .send_control(&ControlMessage::ClipboardUpdate(ClipboardPayload::Text(
            "paste-must-see-this".to_owned(),
        )))
        .await?;
    transport
        .send_control(&ControlMessage::InputReliable(ReliableInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::CTRL),
        }))
        .await?;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if order_log.lock().unwrap_or_else(|p| p.into_inner()).len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "无头被控端未完成剪贴板写入与粘贴按键注入"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let order = order_log.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(
        order,
        vec!["clipboard_write", "input_key"],
        "无头被控端必须先把剪贴板写入落盘再注入粘贴按键"
    );
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}
