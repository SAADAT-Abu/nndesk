//! Wave 2A 端口映射持久化、鉴权热同步与多会话光标隐藏计数测试子集。
//! @author kongweiguang

use super::*;

use std::sync::atomic::{AtomicU64, AtomicUsize};

use nndesk_desktop::session_bridge::{
    NativeCursorRestoreRuntime, SharedNativeCursorRestoreCoordinator,
};

/// 回归测试 4：按设备 ID 持久化端口映射规则重启恢复、`assist_auth_mode` 热同步及跨平台自启/防休眠错误透传。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn port_forward_persistence_auth_mode_hot_sync_and_pref_error_propagation() {
    let temp = TempDir::new().expect("temp dir");

    // 1. 验证 DesktopPrefsManager 不吞掉 AutoStartPort / SleepInhibitPort 的底层错误。
    let prefs_err_mgr = DesktopPrefsManager::load_with_ports(
        temp.path(),
        false,
        Arc::new(FailingAutoStartAndSleep),
        Arc::new(FailingAutoStartAndSleep),
    );
    // 仅当未设置外部 NNDESK_CONFIG_ROOT 时断言真实错误透传。
    if std::env::var_os(nndesk_infrastructure::CONFIG_ROOT_ENV_VAR).is_none() {
        let auto_err = prefs_err_mgr
            .apply_auto_start(true)
            .expect_err("自启写入失败必须向 UI 返回真实错误，禁止静默吞错");
        assert!(auto_err.contains("LaunchAgent"));
        let sleep_err = prefs_err_mgr
            .apply_prevent_sleep(true)
            .expect_err("防休眠失败必须向 UI 返回真实错误，禁止非 Windows 静默 Ok(())");
        assert!(sleep_err.contains("D-Bus"));
    }

    // 2. 启动 DesktopRuntime #1，新增端口映射规则并热切换 assist_auth_mode。
    let layout1 = DataDirLayout::from_root(temp.path().join("desktop-rt")).expect("layout");
    let rt1 = DesktopRuntime::start(tokio::runtime::Handle::current(), layout1.clone(), true)
        .await
        .expect("rt1");
    let bridge1 = rt1.ui_bridge();

    let dev = Device::new(
        "linux-box",
        rt1.endpoint.local_endpoint_id(),
        DeviceOs::Linux,
        Utc::now(),
    )
    .expect("dev");
    rt1.device_repo.save_device(&dev).await.expect("save dev");

    let b1 = Arc::clone(&bridge1);
    let dev_id = dev.id;
    let added = tokio::task::spawn_blocking(move || {
        b1.add_port_forward_rule(dev_id, 18080, "127.0.0.1".to_owned(), 8080)
    })
    .await
    .expect("join add")
    .expect("add port forward rule");
    assert_eq!(added.rule.bind_port, 18080);
    assert_eq!(added.rule.target_port, 8080);

    // 验证 assist_auth_mode 热同步到 HostSessionOrchestrator。
    let b1 = Arc::clone(&bridge1);
    tokio::task::spawn_blocking(move || {
        let mut ui_prefs = b1.ui_preferences();
        ui_prefs.assist_auth_mode = UiAssistAuthMode::UnattendedOnly;
        b1.save_ui_preferences(ui_prefs)
    })
    .await
    .expect("join save prefs")
    .expect("save ui prefs");
    assert_eq!(
        rt1.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::UnattendedOnly
    );

    // 校验权限探针桥接返回合法快照（不 panic）。
    let _perm = bridge1.platform_permission_state();

    rt1.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown rt1");
    drop(bridge1);
    drop(rt1);

    // 3. 重启 DesktopRuntime #2，验证端口映射规则与 assist_auth_mode 均完整恢复。
    let rt2 = DesktopRuntime::start(tokio::runtime::Handle::current(), layout1, true)
        .await
        .expect("rt2");
    assert_eq!(
        rt2.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::UnattendedOnly
    );
    let bridge2 = rt2.ui_bridge();
    let b2 = Arc::clone(&bridge2);
    let restored_rules = tokio::task::spawn_blocking(move || b2.port_forward_rules())
        .await
        .expect("join list rules");
    assert_eq!(restored_rules.len(), 1);
    assert_eq!(restored_rules[0].rule.id, added.rule.id);
    assert_eq!(restored_rules[0].rule.bind_port, 18080);
    assert_eq!(restored_rules[0].rule.target_port, 8080);
    assert!(
        !restored_rules[0].rule.enabled && restored_rules[0].active_local_addr.is_none(),
        "冷启动恢复的规则在未建立会话前不应伪造活跃监听态"
    );

    // 删除规则后确认持久层同步移除。
    let b2 = Arc::clone(&bridge2);
    let rule_id = added.rule.id;
    tokio::task::spawn_blocking(move || b2.remove_port_forward_rule(rule_id))
        .await
        .expect("join remove rule")
        .expect("remove rule");
    assert!(rt2.prefs.persisted_port_forward_rules().is_empty());

    rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown rt2");
}

/// 回归测试 5：品牌 2B 陶瓷白·苹果蓝 256×256 PNG 编译期内嵌、Lanczos3 缩放到 32×32 RGBA 及异常输入保护。
#[test]
fn brand_2b_tray_icon_png_decodes_and_scales_to_32x32_rgba() {
    assert!(
        BRAND_TRAY_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"),
        "内嵌托盘图标字节必须为合法 PNG 文件头"
    );

    let rgba = decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE)
        .expect("品牌 2B PNG 必须能通过 Lanczos3 缩放解码为 32×32 RGBA");
    assert_eq!(
        rgba.len(),
        (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize,
        "缩放后 RGBA 缓冲长度必须精确为 32×32×4"
    );

    let opaque_pixels = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 200)
        .count();
    let blue_accent_pixels = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 200 && px[2] > px[0].saturating_add(40))
        .count();
    assert!(
        opaque_pixels > 200,
        "缩放后的托盘图标必须保留足够有效不透明像素：{opaque_pixels}"
    );
    assert!(
        blue_accent_pixels > 20,
        "品牌 2B 图标缩放后必须保留苹果蓝核心色域特征：{blue_accent_pixels}"
    );

    assert!(
        build_brand_tray_icon().is_ok(),
        "从内嵌品牌 2B PNG 构造 tray_icon::Icon 必须成功"
    );
    assert!(
        decode_tray_icon_rgba(b"not-a-valid-png", TRAY_ICON_SIZE).is_err(),
        "损坏 PNG 字节必须返回明确错误以触发回退逻辑"
    );
    assert!(
        decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, 0).is_err(),
        "目标边长为 0 必须显式拒绝"
    );
}

/// 无头 CI 专用的成功光标运行时：只模拟 OS 确认和命令投递，不读写真实显示会话。
struct SuccessfulCursorRuntime {
    owners: AtomicUsize,
    sequence: AtomicU64,
    last_result: Mutex<Option<(bool, bool, u64)>>,
    gui_thread_id: Mutex<Option<std::thread::ThreadId>>,
    command_tx: crossbeam_channel::Sender<WindowCommand>,
}

impl SuccessfulCursorRuntime {
    /// 创建独立计数与结果槽，避免与其他测试的生产全局光标状态互相污染。
    fn new(command_tx: crossbeam_channel::Sender<WindowCommand>) -> Self {
        Self {
            owners: AtomicUsize::new(0),
            sequence: AtomicU64::new(0),
            last_result: Mutex::new(None),
            gui_thread_id: Mutex::new(None),
            command_tx,
        }
    }

    /// 返回当前测试 runtime 的持有者计数，供跨线程断言使用。
    fn owners(&self) -> usize {
        self.owners.load(Ordering::Acquire)
    }

    /// 只登记当前测试的 GUI 线程，避免进程级线程身份让并行用例改变派发分支。
    fn record_test_gui_thread(&self) {
        *self
            .gui_thread_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::thread::current().id());
    }

    /// 按测试私有线程身份判断直执路径，不读取生产全局 GUI 登记。
    fn is_test_gui_thread(&self) -> bool {
        *self
            .gui_thread_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            == Some(std::thread::current().id())
    }
}

impl NativeCursorRestoreRuntime for SuccessfulCursorRuntime {
    /// 使用测试私有 GUI 线程身份，保留真实跨线程派发分支且不共享全局状态。
    fn is_direct_thread(&self) -> bool {
        self.is_test_gui_thread()
    }

    /// 原子增加测试持有者计数并返回递增前值。
    fn increment_owners(&self) -> usize {
        self.owners.fetch_add(1, Ordering::AcqRel)
    }

    /// 原子归还测试持有者计数，饱和到零以匹配生产约束。
    fn decrement_owners(&self) -> usize {
        self.owners
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(current.saturating_sub(1))
            })
            .unwrap_or(0)
    }

    /// 读取当前测试持有者计数。
    fn owner_count(&self) -> usize {
        self.owners()
    }

    /// 成功 runtime 不产生原生隐藏失败。
    fn hide_failed(&self) -> bool {
        false
    }

    /// 直接确认当前目标可见性并记录单调结果，替代真实 Hide/Show OS 调用。
    fn execute_sync_direct(&self) -> bool {
        let should_hide = self.owner_count() > 0;
        let sequence = self.next_sequence();
        *self
            .last_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((should_hide, true, sequence));
        true
    }

    /// 向测试通道投递与生产相同的 GUI 同步命令。
    fn dispatch_gui_sync(&self) -> bool {
        self.command_tx
            .send(WindowCommand::SyncSystemCursorVisibility)
            .is_ok()
    }

    /// 返回最近一次模拟原生执行结果。
    fn last_result(&self) -> Option<(bool, bool, u64)> {
        *self
            .last_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 分配测试结果序号，保持与生产序号门禁相同的严格递增语义。
    fn next_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 成功路径不需要后台重试，因此不创建可能跨测试泄漏的任务。
    fn spawn_restore_retry(
        &self,
        _coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        _generation: u64,
        _cancel: tokio_util::sync::CancellationToken,
        _min_result_seq: u64,
    ) {
    }
}

/// 回归测试 6：多会话进程级光标隐藏引用计数、跨线程 Drop 投递 `SyncSystemCursorVisibility` 及 `local_display_spec` 缓存回写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_session_cursor_refcount_cross_thread_drop_and_display_spec_cache() {
    let temp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("loopback ep"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");

    let build_session = |name: &str| {
        LiveViewerSession::create(ViewerSessionInit {
            device_name: name.to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&endpoint) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: peer_addr.clone(),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TrustedPeerKey,
                credential: b"test".to_vec(),
                capabilities: h264_software_caps(),
                client_name: "cursor-test".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("create session")
    };

    let session_a = build_session("cursor-a");
    let session_b = build_session("cursor-b");
    let (cmd_tx, cmd_rx) = unbounded::<WindowCommand>();
    let transfer_mgr = TransferManager::new(Arc::new(FileTransferService::new()));

    let cursor_runtime = Arc::new(SuccessfulCursorRuntime::new(cmd_tx.clone()));
    let cursor_coordinator = SharedNativeCursorRestoreCoordinator::new(cursor_runtime.clone());
    let cursor_runtime_trait: Arc<dyn NativeCursorRestoreRuntime> = cursor_runtime.clone();
    let bridge_a = DesktopSessionBridge::with_desktop_hooks_and_cursor_runtime_for_test(
        Arc::clone(&session_a),
        cmd_tx.clone(),
        Arc::clone(&transfer_mgr),
        cursor_runtime_trait.clone(),
        cursor_coordinator.clone(),
    );
    let bridge_b = DesktopSessionBridge::with_desktop_hooks_and_cursor_runtime_for_test(
        Arc::clone(&session_b),
        cmd_tx.clone(),
        Arc::clone(&transfer_mgr),
        cursor_runtime_trait,
        cursor_coordinator.clone(),
    );
    // 保留组合根侧发送端，模拟 DesktopRuntime 持续持有窗口命令通道。
    let _runtime_cmd_tx = cmd_tx;

    // 1. 验证 `local_display_spec()` 首次枚举后写回 `LiveViewerSession` 缓存，避免热路径重复枚举硬件。
    let first_spec = bridge_a.local_display_spec();
    if let Some(spec) = first_spec {
        assert_eq!(
            session_a.local_display_spec(),
            Some(spec),
            "首次枚举本机分辨率后必须写回会话缓存"
        );
    }
    let custom_spec = VirtualDisplaySpec {
        slot: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        make_primary: true,
        mode: nndesk_domain::VirtualDisplayMode::SuperScreenExclusive,
    };
    session_b.set_local_display_spec(Some(custom_spec));
    assert_eq!(bridge_b.local_display_spec(), Some(custom_spec));

    // 2. 在独立模拟主线程中记录 GUI 线程 ID，并验证多会话光标隐藏计数与跨线程 Drop 恢复投递。
    let (gui_done_tx, gui_done_rx) = unbounded::<()>();
    let cursor_runtime_for_assert = Arc::clone(&cursor_runtime);
    let gui_coordinator = Arc::clone(&cursor_coordinator);
    let gui_thread = std::thread::spawn(move || {
        cursor_runtime.record_test_gui_thread();
        assert!(
            cursor_runtime.is_test_gui_thread(),
            "登记后的模拟主线程应被识别为测试 GUI 线程"
        );
        assert_eq!(cursor_runtime.owners(), 0);

        bridge_a.set_local_cursor_hidden(true);
        assert!(bridge_a.is_local_cursor_hidden());
        assert_eq!(cursor_runtime.owners(), 1);
        // 幂等重复隐藏不得重复累加计数
        bridge_a.set_local_cursor_hidden(true);
        assert_eq!(cursor_runtime.owners(), 1);

        bridge_b.set_local_cursor_hidden(true);
        assert!(bridge_b.is_local_cursor_hidden());
        assert_eq!(cursor_runtime.owners(), 2);

        // 在后台线程销毁 bridge_a：计数从 2 -> 1，因 bridge_b 仍持有隐藏态，不得提前派发恢复指令。
        let drop_a_runtime = Arc::clone(&cursor_runtime);
        std::thread::spawn(move || {
            assert!(
                !drop_a_runtime.is_test_gui_thread(),
                "后台 Drop 线程不应被误判为测试 GUI 主线程"
            );
            drop(bridge_a);
        })
        .join()
        .expect("join drop bridge_a");
        assert_eq!(cursor_runtime.owners(), 1);
        assert!(
            matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)),
            "仍有其他会话隐藏光标时不得提前投递 SyncSystemCursorVisibility"
        );

        // 在后台线程销毁 bridge_b：计数从 1 -> 0，必须通过 WindowCommand 投递到 GUI 主线程恢复。
        let drop_b_runtime = Arc::clone(&cursor_runtime);
        std::thread::spawn(move || {
            assert!(!drop_b_runtime.is_test_gui_thread());
            drop(bridge_b);
        })
        .join()
        .expect("join drop bridge_b");
        assert_eq!(cursor_runtime.owners(), 0);
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Ok(WindowCommand::SyncSystemCursorVisibility)
            ),
            "非 GUI 主线程 Drop 使光标隐藏计数归零时必须投递 WindowCommand::SyncSystemCursorVisibility"
        );
        assert!(
            matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)),
            "不得重复投递多余的光标同步指令"
        );

        // 模拟 GPUI 主线程消费命令并确认恢复，随后清理本测试协调器的挂起态与重试槽。
        assert!(cursor_runtime.execute_sync_direct());
        assert!(gui_coordinator.poll_restore_completion(0));
        gui_coordinator.cancel_native_restore_retry();
        let _ = gui_done_tx.send(());
    });
    gui_thread.join().expect("join gui thread");
    gui_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("gui thread completed");
    assert_eq!(cursor_runtime_for_assert.owners(), 0);

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = endpoint.shutdown(stop.as_instant()).await;
}
