//! 桌面端组合根（`nndesk-desktop`）Phase B.4 回归测试：
//! 1. 无物理屏入站鉴权通过后自动申请无头虚拟主屏（有物理屏时零副作用不触发）；
//! 2. 多认证会话并发共享引用计数，末个会话断开后按宽限期延迟回收并二次原子核验 `active_sessions == 0`；
//! 3. 宽限期内新会话重连自动作废旧回收代际，绝不误拆正在使用的虚拟屏；
//! 4. `--state-watchdog <pid> <state_dir>` 命令行参数契约与目录配置路径校验。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};
use nndesk_desktop::host_service::headless_display::HeadlessDisplayCoordinator;
use nndesk_domain::{SessionId, VirtualDisplayMode};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayTopologySnapshot, InfraError, PluggedIddSlot,
    STATE_WATCHDOG_CLI_FLAG, SystemVirtualDisplayPort, VirtualDisplayDriverBackend,
    VirtualDisplayMountMode, VirtualDisplayOwnerKind, parse_state_watchdog_args,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeHeadlessBackend {
    create_calls: AtomicUsize,
    destroy_calls: AtomicUsize,
    active_handles: Mutex<Vec<VirtualDisplayHandle>>,
}

impl VirtualDisplayDriverBackend for FakeHeadlessBackend {
    /// 模拟无头宿主机：无任何物理显示器在线。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    /// 模拟无头宿主机拓扑快照：活跃物理屏数量恒为 0。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        Ok(DisplayTopologySnapshot::default())
    }

    /// 模拟单槽虚拟屏创建。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let n = self.create_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = VirtualDisplayHandle::with_slot_mode(
            n as u16,
            spec.slot,
            VirtualDisplayMode::Extend,
            format!("slot={};device=\\\\.\\DISPLAY9", spec.slot),
        );
        self.active_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(handle.clone());
        Ok(handle)
    }

    /// 模拟显式槽位挂载虚拟屏。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        _mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let mut s = spec;
        s.slot = slot;
        Ok((self.create_virtual_display(s)?, None))
    }

    /// 模拟卸载虚拟屏。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
        self.active_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|h| h != handle);
        Ok(())
    }
}

/// 回归锁死无头桌面宿主自动挂载失败面向主控端的文案清晰且不携带会误导为鉴权失败的内部时序词。
#[test]
fn headless_desktop_mount_failure_message_is_clear_and_not_auth_misleading() {
    let inner = AppError::Media(
        "虚拟显示器操作失败：当前非 Windows 平台不支持 MttVDD PnP 设备控制".to_owned(),
    );
    let mapped = nndesk_desktop::host_service::headless_display::map_headless_mount_failure(&inner);
    let message = mapped.to_string();
    assert!(
        message.contains(
            "The headless desktop host failed to mount the virtual primary display automatically: "
        ),
        "应明确说明无头桌面宿主自动挂载虚拟主屏失败：{message}"
    );
    assert!(
        message.contains("当前非 Windows 平台不支持 MttVDD PnP 设备控制"),
        "应保留底层可读诊断：{message}"
    );
    let friendly = nndesk_desktop::shared_peer::format_media_start_failure(&mapped);
    assert_eq!(
        friendly,
        "The host media pipeline failed to start: The headless desktop host failed to mount the virtual primary display automatically: 虚拟显示器操作失败：当前非 Windows 平台不支持 MttVDD PnP 设备控制",
        "面向主控端的最终文案应自然易读且无嵌套冗余“媒体管线错误”前缀"
    );
    assert!(
        !message.contains("Authentication")
            && !message.contains("AuthFailed")
            && !friendly.contains("Authentication")
            && !friendly.contains("AuthFailed"),
        "自动挂载失败文案不得包含会误导为鉴权失败的术语：{message} / {friendly}"
    );
}

/// 验证无头桌面协调器仅在无活跃显示器时鉴权后自动挂载虚拟主屏，末个会话断开宽限期满且 `active == 0` 后自动回收。
#[tokio::test]
async fn headless_coordinator_mounts_only_when_no_displays_and_reclaims_after_grace() {
    let backend = Arc::new(FakeHeadlessBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::from_millis(60));
    coordinator.set_port(Arc::clone(&port));

    let s1 = SessionId::new();
    let s2 = SessionId::new();

    // 有物理显示器时绝不触发自动挂载。
    let mounted_with_physical = coordinator
        .ensure_display_after_auth(s1, 1920, 1080, 60, true)
        .await
        .expect("has_active_displays skip");
    assert!(!mounted_with_physical);
    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 0);

    // 无物理显示器且鉴权通过：首次自动创建，第二会话复用同一槽位不重复创建。
    assert!(
        coordinator
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    assert!(
        coordinator
            .ensure_display_after_auth(s2, 1920, 1080, 60, false)
            .await
            .expect("reuse s2")
    );
    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(port.headless_session_ref_count().expect("refs"), 2);
    assert_eq!(
        port.slot_owner(0).expect("owner"),
        Some(VirtualDisplayOwnerKind::HeadlessPrimary)
    );

    let cancel = CancellationToken::new();
    let active_counter = Arc::new(AtomicUsize::new(1));
    // s1 断开时仍有 s2 活跃，不调度回收。
    let counter_for_s1 = Arc::clone(&active_counter);
    coordinator.release_session_and_schedule_reclaim(s1, cancel.clone(), move || {
        counter_for_s1.load(Ordering::SeqCst)
    });
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);

    // s2 断开且活跃会话归零，宽限期满后自动回收。
    active_counter.store(0, Ordering::SeqCst);
    let counter_for_s2 = Arc::clone(&active_counter);
    coordinator.release_session_and_schedule_reclaim(s2, cancel, move || {
        counter_for_s2.load(Ordering::SeqCst)
    });
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 验证宽限期内重连入站会话时自动作废旧回收代际，绝不误拆正在使用的无头虚拟屏。
#[tokio::test]
async fn headless_coordinator_cancels_reclaim_when_peer_reconnects_within_grace() {
    let backend = Arc::new(FakeHeadlessBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::from_millis(90));
    coordinator.set_port(Arc::clone(&port));

    let s1 = SessionId::new();
    let s2 = SessionId::new();
    assert!(
        coordinator
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );

    let cancel = CancellationToken::new();
    coordinator.release_session_and_schedule_reclaim(s1, cancel, || 0);
    tokio::time::sleep(Duration::from_millis(25)).await;

    // 宽限期内新认证会话重连，推进 headless_generation 并恢复引用计数。
    assert!(
        coordinator
            .ensure_display_after_auth(s2, 1920, 1080, 60, false)
            .await
            .expect("reconnect s2")
    );
    tokio::time::sleep(Duration::from_millis(140)).await;

    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.headless_session_ref_count().expect("refs"), 1);
}

/// 回归锁死「开启常驻 -> 无头会话退出 -> 无新连接时关闭开关」闭环：
/// 会话退出时必须始终释放会话引用（引用计数归零，不泄漏），暂缓回收空闲屏；
/// 待用户在无新连接时关闭常驻开关，空闲无头屏可被正常回收。
#[tokio::test]
async fn headless_coordinator_releases_refs_when_kept_and_reclaims_when_switch_turned_off() {
    let backend = Arc::new(FakeHeadlessBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::from_millis(50));
    coordinator.set_port(Arc::clone(&port));

    let s1 = SessionId::new();
    assert!(
        coordinator
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    assert_eq!(coordinator.held_session_count(), 1);
    assert_eq!(port.headless_session_ref_count().expect("refs"), 1);

    // 1. 开启常驻时无头会话退出：必须归零会话引用，但暂缓回收无头虚拟屏
    let cancel = CancellationToken::new();
    coordinator.release_session_with_policy(s1, true, cancel.clone(), || 0);
    assert_eq!(
        coordinator.held_session_count(),
        0,
        "开启常驻断开后 held_sessions 必须立即清空"
    );
    assert_eq!(
        port.headless_session_ref_count().expect("refs"),
        0,
        "开启常驻断开后底层 headless_session_ref_count 必须归零"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        backend.destroy_calls.load(Ordering::SeqCst),
        0,
        "常驻开启期间空闲无头屏应保持在线"
    );
    assert_eq!(port.active_handles().expect("handles").len(), 1);

    // 2. 无新连接时关闭常驻开关：触发暂缓回收的空闲无头屏回收
    assert!(coordinator.schedule_deferred_reclaim_if_idle(cancel, || 0, || false));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 回归锁死宽限期内「关闭常驻 -> 重新开启常驻」取消回收，以及末次会话释放与关闭常驻并发交错不落空。
#[tokio::test]
async fn headless_coordinator_cancels_reclaim_on_reenable_and_handles_concurrent_release_toggle() {
    // 场景 A：宽限期内关后再开 -> 取消回收且保留 deferred epoch，后续再次关闭仍可回收
    let backend = Arc::new(FakeHeadlessBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::from_millis(80));
    coordinator.set_port(Arc::clone(&port));
    let keep_flag = Arc::new(AtomicBool::new(true));

    let s1 = SessionId::new();
    assert!(
        coordinator
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    let cancel = CancellationToken::new();
    let keep_for_release = Arc::clone(&keep_flag);
    coordinator.release_session_with_keep_probe(
        s1,
        move || keep_for_release.load(Ordering::SeqCst),
        cancel.clone(),
        || 0,
    );
    assert_eq!(coordinator.held_session_count(), 0);

    // 关闭常驻触发延迟回收，但在宽限期满前重新打开常驻
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_sched = Arc::clone(&keep_flag);
    assert!(coordinator.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_sched.load(Ordering::SeqCst),
    ));
    tokio::time::sleep(Duration::from_millis(25)).await;
    keep_flag.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        backend.destroy_calls.load(Ordering::SeqCst),
        0,
        "宽限期内重新开启常驻必须取消无头屏回收"
    );
    assert_eq!(port.active_handles().expect("handles").len(), 1);

    // 再次关闭常驻，宽限期满后正常回收
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_sched2 = Arc::clone(&keep_flag);
    assert!(coordinator.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_sched2.load(Ordering::SeqCst),
    ));
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());

    // 场景 B：末次会话释放与关闭开关同时发生（先关闭开关调用 schedule_deferred 返回 false，随后释放锁内读到 false 直接调度回收）
    let s2 = SessionId::new();
    keep_flag.store(true, Ordering::SeqCst);
    assert!(
        coordinator
            .ensure_display_after_auth(s2, 1920, 1080, 60, false)
            .await
            .expect("mount s2")
    );
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_race = Arc::clone(&keep_flag);
    assert!(!coordinator.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_race.load(Ordering::SeqCst),
    ));
    let keep_for_rel2 = Arc::clone(&keep_flag);
    coordinator.release_session_with_keep_probe(
        s2,
        move || keep_for_rel2.load(Ordering::SeqCst),
        cancel,
        || 0,
    );
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(
        backend.destroy_calls.load(Ordering::SeqCst),
        2,
        "末次会话释放与关闭开关并发交错时绝不能落空，必须正常回收"
    );
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 用回收任务持有的探针析构作为完成信号，避免仅凭调度成功误判旧代际已真正卸屏。
async fn assert_off_reclaims_once(
    coordinator: &HeadlessDisplayCoordinator,
    cancel: CancellationToken,
    keep: Arc<AtomicBool>,
    backend: &FakeHeadlessBackend,
    port: &SystemVirtualDisplayPort,
) {
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);
    let finished = CancellationToken::new();
    let completion = finished.clone().drop_guard();
    let scheduled = coordinator.schedule_deferred_reclaim_if_idle(
        cancel,
        move || {
            let _until_task_exit = &completion;
            0
        },
        move || keep.load(Ordering::SeqCst),
    );
    assert!(scheduled, "关闭常驻不能错过到期探针正在回填的代际");
    tokio::time::timeout(Duration::from_secs(5), finished.cancelled())
        .await
        .expect("reclaim task");
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 双向握手把关闭事件固定在到期探针读到开启之后、返回快照之前，超时只用于检测卡死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_during_expiry_probe_schedules_reclaim_without_retry() {
    use std::sync::mpsc;

    let backend = Arc::new(FakeHeadlessBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::ZERO);
    coordinator.set_port(port.clone());
    let session = SessionId::new();
    assert!(
        coordinator
            .ensure_display_after_auth(session, 1920, 1080, 60, false)
            .await
            .expect("mount")
    );

    let cancel = CancellationToken::new();
    let keep = Arc::new(AtomicBool::new(false));
    let probe = keep.clone();
    let (read_on, expiry) = mpsc::sync_channel(0);
    coordinator.release_session_with_keep_probe(
        session,
        move || {
            let snapshot = probe.swap(true, Ordering::SeqCst);
            if snapshot {
                let (switch_off, switched_off) = mpsc::sync_channel(0);
                read_on.send(switch_off).expect("signal expiry");
                switched_off
                    .recv_timeout(Duration::from_secs(5))
                    .expect("switch off during expiry");
            }
            snapshot
        },
        cancel.clone(),
        || 0,
    );
    let switch_off = expiry.recv_timeout(Duration::from_secs(5)).expect("expiry");
    keep.store(false, Ordering::SeqCst);
    switch_off.send(()).expect("switch off");
    assert_off_reclaims_once(&coordinator, cancel, keep, &backend, &port).await;
}

/// 独立推进重连前后的定时器，验证旧任务在开启时不能覆盖、在关闭时不能清空新代际。
#[test]
fn reconnect_keeps_latest_reclaim_epoch_in_either_expiry_order() {
    for (order, keep_when_old_expires) in [([0, 1], true), ([1, 0], true), ([1, 0], false)] {
        let backend = Arc::new(FakeHeadlessBackend::default());
        let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
        let coordinator = HeadlessDisplayCoordinator::with_reclaim_grace(Duration::ZERO);
        coordinator.set_port(port.clone());
        let timers = [(); 2].map(|_| {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("timer runtime")
        });
        let keep = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let finished = [(); 2].map(|_| CancellationToken::new());
        for (timer, done) in timers.iter().zip(&finished) {
            let session = SessionId::new();
            assert!(
                timers[1]
                    .block_on(coordinator.ensure_display_after_auth(session, 1920, 1080, 60, false))
                    .expect("mount")
            );
            let _entered = timer.enter();
            let keep = keep.clone();
            let completion = done.clone().drop_guard();
            coordinator.release_session_with_keep_probe(
                session,
                move || {
                    let _until_task_exit = &completion;
                    keep.load(Ordering::SeqCst)
                },
                cancel.clone(),
                || 0,
            );
        }
        for index in order {
            keep.store(index == 1 || keep_when_old_expires, Ordering::SeqCst);
            timers[index].block_on(async {
                tokio::time::timeout(Duration::from_secs(5), finished[index].cancelled())
                    .await
                    .expect("expiry");
            });
        }
        keep.store(false, Ordering::SeqCst);
        timers[1].block_on(assert_off_reclaims_once(
            &coordinator,
            cancel,
            keep,
            &backend,
            &port,
        ));
    }
}

/// 验证桌面端 `main.rs` 接入的 `--state-watchdog` 命令行契约解析行为。
#[test]
fn state_watchdog_cli_contract_parses_valid_and_rejects_normal_launch() {
    assert!(parse_state_watchdog_args(["nndesk.exe"]).is_none());
    assert!(parse_state_watchdog_args(["nndesk.exe", "--version"]).is_none());
    let parsed = parse_state_watchdog_args([
        "nndesk.exe",
        STATE_WATCHDOG_CLI_FLAG,
        "4242",
        r"C:\Temp\nndesk-state",
    ])
    .expect("valid watchdog args");
    assert_eq!(parsed.parent_pid, 4242);
    assert_eq!(
        parsed.state_dir,
        std::path::PathBuf::from(r"C:\Temp\nndesk-state")
    );
}

/// 验证 Phase B.1 背压令牌透传契约：`VideoDisplayBackpressureHub` → `HostMediaConfig::with_backpressure_token`
/// 实时反射多订阅者聚合背压状态，无订阅或快慢混合时不误触发背压。
#[test]
fn host_media_config_backpressure_token_reflects_shared_hub_state() {
    let hub =
        nndesk_transport::VideoDisplayBackpressureHub::with_threshold(Duration::from_millis(25));
    let token = hub.token_for_display(7);
    let media_cfg = nndesk_media::HostMediaConfig::default().with_backpressure_token(token.clone());
    assert!(!media_cfg.is_backpressured());

    // 模拟传输层背压置位/清除后，采集端 `HostMediaConfig::is_backpressured()` 无锁实时感知。
    token.set_backpressured(true);
    assert!(media_cfg.is_backpressured());
    token.set_backpressured(false);
    assert!(!media_cfg.is_backpressured());
}

/// 验证桌面端 `DesktopVirtualClipboardMount` 跨会话归属令牌隔离与 `withdraw()` 全量中止在途数据源。
#[test]
fn desktop_vclip_mount_isolates_owner_tokens_and_cancels_active_source_on_withdraw() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mount_a = nndesk_desktop::virtual_clip_bridge::DesktopVirtualClipboardMount::new();
    let mount_b = nndesk_desktop::virtual_clip_bridge::DesktopVirtualClipboardMount::new();
    assert_ne!(
        mount_a.owner_token(),
        mount_b.owner_token(),
        "不同会话挂载控制器必须分配互不相同的单调 owner_token"
    );

    let (_, files) = nndesk_desktop::virtual_clip_bridge::build_tree_virtual_descriptors(&[
        nndesk_protocol::VirtualClipboardTreeEntry {
            relative_path: "demo.bin".to_owned(),
            remote_path: "/remote/demo.bin".to_owned(),
            is_dir: false,
            size_bytes: 1024,
            modified_unix_secs: None,
        },
    ]);
    let src_a = Arc::new(
        nndesk_desktop::virtual_clip_bridge::WindowedVirtualFileChunkSource::new(
            rt.handle().clone(),
            Arc::new(|| None),
            files,
        ),
    );
    mount_a.attach_source_for_test(Arc::clone(&src_a));

    // 会话 B 退出撤回绝不影响会话 A 的活跃拉流源。
    mount_b.withdraw();
    assert!(
        matches!(
            nndesk_infrastructure::platform::virtual_file_source::VirtualFileChunkSource::read_chunk(
                src_a.as_ref(),
                0,
                0,
                64,
            ),
            Err(nndesk_infrastructure::platform::virtual_file_source::VirtualFileError::Disconnected { .. })
        ),
        "会话 B 撤回不得取消会话 A 的拉流源"
    );

    // 会话 A 自身撤回后，必须立即触发 `cancel_all()` 使后续读返回 `Cancelled`。
    mount_a.withdraw();
    assert!(
        matches!(
            nndesk_infrastructure::platform::virtual_file_source::VirtualFileChunkSource::read_chunk(
                src_a.as_ref(),
                0,
                0,
                64,
            ),
            Err(nndesk_infrastructure::platform::virtual_file_source::VirtualFileError::Cancelled { .. })
        ),
        "会话 A 撤回必须立即触发 cancel_all 中止全部在途文件"
    );
}
