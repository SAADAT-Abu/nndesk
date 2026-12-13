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
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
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
    use std::sync::atomic::AtomicBool;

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
