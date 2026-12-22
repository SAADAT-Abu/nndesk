//! 无头被控端（`nndesk-host`）Phase B.4 回归测试：
//! 1. `HeadlessDisplayGuard` 仅在无活跃显示器且鉴权通过后自动申请/复用无头主虚拟屏；
//! 2. 末个活跃会话断开后经宽限期二次原子核验 `active_sessions == 0` 才自动回收；
//! 3. 宽限期内 `active_sessions > 0` 或重连会话推进代际时取消回收，防闪断误拆屏；
//! 4. `nndesk-host` `main.rs` 接入的 `--state-watchdog` 参数解析契约。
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
use nndesk_domain::{SessionId, VirtualDisplayMode};
use nndesk_host::headless_display_guard::HeadlessDisplayGuard;
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayTopologySnapshot, InfraError, PluggedIddSlot,
    STATE_WATCHDOG_CLI_FLAG, SystemVirtualDisplayPort, VirtualDisplayDriverBackend,
    VirtualDisplayMountMode, VirtualDisplayOwnerKind, parse_state_watchdog_args,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeHeadlessHostBackend {
    create_calls: AtomicUsize,
    destroy_calls: AtomicUsize,
    fail_create: AtomicBool,
    active_handles: Mutex<Vec<VirtualDisplayHandle>>,
}

impl VirtualDisplayDriverBackend for FakeHeadlessHostBackend {
    /// 模拟无头服务器无任何在线物理适配器。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    /// 模拟无头服务器拓扑快照：物理屏数为 0。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        Ok(DisplayTopologySnapshot::default())
    }

    /// 模拟槽位虚拟屏创建。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let n = self.create_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_create.load(Ordering::SeqCst) {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟无头虚拟屏挂载失败".to_owned(),
            });
        }
        let handle = VirtualDisplayHandle::with_slot_mode(
            n as u16,
            spec.slot,
            VirtualDisplayMode::Extend,
            format!("slot={};device=\\\\.\\DISPLAY8", spec.slot),
        );
        self.active_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(handle.clone());
        Ok(handle)
    }

    /// 模拟显式槽位插屏。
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

/// 回归锁死无头被控端自动挂载失败面向主控端的文案清晰且不携带会误导为鉴权失败的内部时序词。
#[test]
fn headless_host_mount_failure_message_is_clear_and_not_auth_misleading() {
    let inner = AppError::Media(
        "虚拟显示器操作失败：当前非 Windows 平台不支持 MttVDD PnP 设备控制".to_owned(),
    );
    let mapped = nndesk_host::headless_display_guard::map_headless_mount_failure(&inner);
    let message = mapped.to_string();
    assert!(
        message.contains(
            "The headless host failed to mount the virtual primary display automatically: "
        ),
        "应明确说明无头被控端自动挂载虚拟主屏失败：{message}"
    );
    assert!(
        message.contains("当前非 Windows 平台不支持 MttVDD PnP 设备控制"),
        "应保留底层可读诊断：{message}"
    );
    let friendly = nndesk_host::shared_peer::format_media_start_failure(&mapped);
    assert_eq!(
        friendly,
        "The host media pipeline failed to start: The headless host failed to mount the virtual primary display automatically: 虚拟显示器操作失败：当前非 Windows 平台不支持 MttVDD PnP 设备控制",
        "面向主控端的最终文案应自然易读且无嵌套冗余“媒体管线错误”前缀"
    );
    assert!(
        !message.contains("鉴权")
            && !message.contains("AuthFailed")
            && !message.contains("Authentication")
            && !friendly.contains("鉴权")
            && !friendly.contains("AuthFailed")
            && !friendly.contains("Authentication"),
        "自动挂载失败文案不得包含会误导为鉴权失败的术语：{message} / {friendly}"
    );
}

/// 验证无头宿主守卫在无活跃显示器时鉴权后自动挂载、并发复用、宽限期满且 `active_sessions == 0` 时自动回收。
#[tokio::test]
async fn headless_guard_mounts_after_auth_and_reclaims_only_when_idle() {
    let backend = Arc::new(FakeHeadlessHostBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let guard = HeadlessDisplayGuard::with_reclaim_grace(
        Some(Arc::clone(&port)),
        Duration::from_millis(60),
    );

    let s1 = SessionId::new();
    assert!(
        !guard
            .ensure_display_after_auth(s1, 1920, 1080, 60, true)
            .await
            .expect("skip when display present")
    );
    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 0);

    assert!(
        guard
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        port.slot_owner(0).expect("owner"),
        Some(VirtualDisplayOwnerKind::HeadlessPrimary)
    );

    // 若宽限期满时外部核验显示仍有活跃会话（`active_sessions > 0`），绝不卸载虚拟屏。
    let cancel = CancellationToken::new();
    guard.release_session_and_schedule_reclaim(s1, cancel.clone(), || 1);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);

    // 再次接入并在断开后确认 `active_sessions == 0`，应正常回收。
    let s2 = SessionId::new();
    assert!(
        guard
            .ensure_display_after_auth(s2, 1920, 1080, 60, false)
            .await
            .expect("reuse s2")
    );
    assert_eq!(backend.create_calls.load(Ordering::SeqCst), 1);
    guard.release_session_and_schedule_reclaim(s2, cancel, || 0);
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 回归锁死无头服务「开启常驻 -> 无头会话退出 -> 无新连接时关闭开关」闭环：
/// 始终释放会话引用并归零计数，关闭开关后空闲无头屏可正常回收。
#[tokio::test]
async fn headless_guard_releases_refs_when_kept_and_reclaims_when_switch_turned_off() {
    let backend = Arc::new(FakeHeadlessHostBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let guard = HeadlessDisplayGuard::with_reclaim_grace(
        Some(Arc::clone(&port)),
        Duration::from_millis(50),
    );

    let s1 = SessionId::new();
    assert!(
        guard
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    assert_eq!(guard.held_session_count(), 1);
    assert_eq!(port.headless_session_ref_count().expect("refs"), 1);

    let cancel = CancellationToken::new();
    guard.release_session_with_policy(s1, true, cancel.clone(), || 0);
    assert_eq!(guard.held_session_count(), 0);
    assert_eq!(port.headless_session_ref_count().expect("refs"), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles().expect("handles").len(), 1);

    assert!(guard.schedule_deferred_reclaim_if_idle(cancel, || 0, || false));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 回归锁死无头服务宽限期内「关后再开」取消回收，以及末次会话释放与关闭开关并发交错不落空。
#[tokio::test]
async fn headless_guard_cancels_reclaim_on_reenable_and_handles_concurrent_release_toggle() {
    let backend = Arc::new(FakeHeadlessHostBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let guard = HeadlessDisplayGuard::with_reclaim_grace(
        Some(Arc::clone(&port)),
        Duration::from_millis(80),
    );
    let keep_flag = Arc::new(AtomicBool::new(true));

    let s1 = SessionId::new();
    assert!(
        guard
            .ensure_display_after_auth(s1, 1920, 1080, 60, false)
            .await
            .expect("mount s1")
    );
    let cancel = CancellationToken::new();
    let keep_for_release = Arc::clone(&keep_flag);
    guard.release_session_with_keep_probe(
        s1,
        move || keep_for_release.load(Ordering::SeqCst),
        cancel.clone(),
        || 0,
    );
    assert_eq!(guard.held_session_count(), 0);

    // 关闭常驻后在宽限期内重新开启常驻 -> 取消回收
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_sched = Arc::clone(&keep_flag);
    assert!(guard.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_sched.load(Ordering::SeqCst),
    ));
    tokio::time::sleep(Duration::from_millis(25)).await;
    keep_flag.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.active_handles().expect("handles").len(), 1);

    // 再次关闭常驻 -> 正常回收
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_sched2 = Arc::clone(&keep_flag);
    assert!(guard.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_sched2.load(Ordering::SeqCst),
    ));
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 1);
    assert!(port.active_handles().expect("handles").is_empty());

    // 末次会话释放与关闭开关并发交错 -> 不落空、正常回收
    let s2 = SessionId::new();
    keep_flag.store(true, Ordering::SeqCst);
    assert!(
        guard
            .ensure_display_after_auth(s2, 1920, 1080, 60, false)
            .await
            .expect("mount s2")
    );
    keep_flag.store(false, Ordering::SeqCst);
    let keep_for_race = Arc::clone(&keep_flag);
    assert!(!guard.schedule_deferred_reclaim_if_idle(
        cancel.clone(),
        || 0,
        move || keep_for_race.load(Ordering::SeqCst),
    ));
    let keep_for_rel2 = Arc::clone(&keep_flag);
    guard.release_session_with_keep_probe(
        s2,
        move || keep_for_rel2.load(Ordering::SeqCst),
        cancel,
        || 0,
    );
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 2);
    assert!(port.active_handles().expect("handles").is_empty());
}

/// 回归锁死：无头虚拟屏挂载失败必须向调用方如实传播错误，且不得登记会话引用导致后续误回收。
#[tokio::test]
async fn headless_guard_propagates_mount_failure_without_holding_session_ref() {
    let backend = Arc::new(FakeHeadlessHostBackend::default());
    backend.fail_create.store(true, Ordering::SeqCst);
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let guard = HeadlessDisplayGuard::with_reclaim_grace(Some(port), Duration::ZERO);
    let session = SessionId::new();

    let err = guard
        .ensure_display_after_auth(session, 1920, 1080, 60, false)
        .await
        .expect_err("挂载失败必须向上传播而非静默返回 false");
    assert!(
        err.to_string().contains("模拟无头虚拟屏挂载失败"),
        "错误应保留底层可读诊断: {err}"
    );
    assert_eq!(guard.held_session_count(), 0);
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);

    guard.release_session_and_schedule_reclaim(session, CancellationToken::new(), || 0);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        backend.destroy_calls.load(Ordering::SeqCst),
        0,
        "未成功挂载的会话不得在释放时误触发卸载"
    );
}

/// 用回收任务持有的探针析构作为完成信号，避免仅凭调度成功误判旧代际已真正卸屏。
async fn assert_off_reclaims_once(
    guard: &HeadlessDisplayGuard,
    cancel: CancellationToken,
    keep: Arc<AtomicBool>,
    backend: &FakeHeadlessHostBackend,
    port: &SystemVirtualDisplayPort,
) {
    assert_eq!(backend.destroy_calls.load(Ordering::SeqCst), 0);
    let finished = CancellationToken::new();
    let completion = finished.clone().drop_guard();
    let scheduled = guard.schedule_deferred_reclaim_if_idle(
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

    let backend = Arc::new(FakeHeadlessHostBackend::default());
    let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
    let guard = HeadlessDisplayGuard::with_reclaim_grace(Some(port.clone()), Duration::ZERO);
    let session = SessionId::new();
    assert!(
        guard
            .ensure_display_after_auth(session, 1920, 1080, 60, false)
            .await
            .expect("mount")
    );

    let cancel = CancellationToken::new();
    let keep = Arc::new(AtomicBool::new(false));
    let probe = keep.clone();
    let (read_on, expiry) = mpsc::sync_channel(0);
    guard.release_session_with_keep_probe(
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
    assert_off_reclaims_once(&guard, cancel, keep, &backend, &port).await;
}

/// 独立推进重连前后的定时器，验证旧任务在开启时不能覆盖、在关闭时不能清空新代际。
#[test]
fn reconnect_keeps_latest_reclaim_epoch_in_either_expiry_order() {
    for (order, keep_when_old_expires) in [([0, 1], true), ([1, 0], true), ([1, 0], false)] {
        let backend = Arc::new(FakeHeadlessHostBackend::default());
        let port = Arc::new(SystemVirtualDisplayPort::with_backend(backend.clone()));
        let guard = HeadlessDisplayGuard::with_reclaim_grace(Some(port.clone()), Duration::ZERO);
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
                    .block_on(guard.ensure_display_after_auth(session, 1920, 1080, 60, false))
                    .expect("mount")
            );
            let _entered = timer.enter();
            let keep = keep.clone();
            let completion = done.clone().drop_guard();
            guard.release_session_with_keep_probe(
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
            &guard, cancel, keep, &backend, &port,
        ));
    }
}

/// 验证无头被控端 `main.rs` 接入的 `--state-watchdog` 参数解析契约。
#[test]
fn host_state_watchdog_cli_args_parse_correctly() {
    assert!(parse_state_watchdog_args(["nndesk-host.exe", "--service"]).is_none());
    let parsed = parse_state_watchdog_args([
        "nndesk-host.exe",
        STATE_WATCHDOG_CLI_FLAG,
        "9001",
        r"C:\ProgramData\nnDesk\host",
    ])
    .expect("watchdog args");
    assert_eq!(parsed.parent_pid, 9001);
    assert_eq!(
        parsed.state_dir,
        std::path::PathBuf::from(r"C:\ProgramData\nnDesk\host")
    );
}
