//! 桌面与无头宿主共用的临时副屏事务与阻塞捕获锁外执行回归。
//!
//! @author kongweiguang

#[path = "cursor_test_runner_support.rs"]
mod support;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nndesk_application::{CursorCaptureMode, CursorMode};
use nndesk_media::HostMediaRunner;
use tokio::runtime::Builder;
use tokio_util::sync::CancellationToken;

use super::super::PrimaryCursorConfig;
use super::{SubordinateDisplayMap, test_config};

/// 构造真实主屏槽位和共享副屏映射，供事务与锁外执行测试复用。
fn primary_map() -> (
    SubordinateDisplayMap,
    Arc<Mutex<Option<HostMediaRunner>>>,
    nndesk_media::HostMediaRunner,
    Arc<support::SharedCapturer>,
) {
    let slot = Arc::new(Mutex::new(None::<HostMediaRunner>));
    let map = SubordinateDisplayMap::new(Arc::clone(&slot), Arc::new(Mutex::new(test_config(300))));
    let (runner, capturer, _) = support::spawn_runner(CursorCaptureMode::Excluded, false);
    assert!(support::wait_for_display_selection(&capturer, 0));
    support::release_frame(&capturer);
    let planned = map.configure_primary_cursor(PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 4,
        requested_mode: CursorMode::RemoteRendered,
        backend_label: "SCK",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    assert_eq!(planned, CursorCaptureMode::Embedded);
    assert!(map.attach_primary_runner(&runner, 0).is_some());
    (map, slot, runner, capturer)
}

/// 回收真实主屏运行器，避免断言失败或正常结束时遗留采集线程。
async fn shutdown_runner(slot: &Arc<Mutex<Option<HostMediaRunner>>>) {
    let runner = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(runner) = runner {
        let _ = tokio::task::spawn_blocking(move || support::shutdown(runner)).await;
    }
}

/// 临时副屏启动失败、取消、显式退订或拓扑裁剪都不得阻塞主屏收敛。
#[tokio::test]
async fn provisional_subordinate_failure_and_unsubscribe_do_not_block_primary() {
    let (map, slot, runner, _) = primary_map();
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(runner);
    map.reconcile_cursor_capture_modes().await;
    assert!(!map.cursor_registry().has_pending_capture_reconcile());
    assert_eq!(
        map.cursor_registry().actual_capture_mode(0),
        CursorCaptureMode::Embedded
    );

    {
        let _guard = map.provisional_cursor_guard(5);
        let _ = map.prepare_subordinate_cursor(5, CursorMode::RemoteRendered, "SCK");
        // 未 commit 即模拟启动失败或取消退出，守卫必须回滚临时绑定。
    }
    assert!(!map.cursor_registry().has_pending_capture_reconcile());
    let (_, recreated) = map.prepare_subordinate_cursor(5, CursorMode::RemoteRendered, "SCK");
    assert!(recreated, "临时绑定应在事务失败后移除");
    map.unsubscribe_display(5).await;
    assert!(!map.cursor_registry().has_pending_capture_reconcile());

    let (_, created) = map.prepare_subordinate_cursor(3, CursorMode::RemoteRendered, "SCK");
    assert!(created);
    map.unsubscribe_display(3).await;
    assert!(!map.cursor_registry().has_pending_capture_reconcile());
    let (_, recreated) = map.prepare_subordinate_cursor(3, CursorMode::RemoteRendered, "SCK");
    assert!(recreated, "显式退订应移除无运行器的预登记项");

    let (_, created) = map.prepare_subordinate_cursor(4, CursorMode::RemoteRendered, "SCK");
    assert!(created);
    let active_ids = HashSet::from([0]);
    map.prune_removed_displays(&active_ids).await;
    assert!(!map.cursor_registry().has_pending_capture_reconcile());
    let (_, recreated) = map.prepare_subordinate_cursor(4, CursorMode::RemoteRendered, "SCK");
    assert!(recreated, "拓扑裁剪应移除不在活跃拓扑中的临时项");
    map.unsubscribe_display(4).await;
    assert!(!map.cursor_registry().has_pending_capture_reconcile());
    assert_eq!(
        map.cursor_registry().actual_capture_mode(0),
        CursorCaptureMode::Embedded
    );
    shutdown_runner(&slot).await;
}

/// 阻塞捕获命令执行期间，单工作线程心跳、all_idle 与主屏锁读取必须全部持续完成。
#[test]
fn blocking_cursor_command_never_holds_primary_or_map_locks() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build single-thread runtime")
        .block_on(async {
            let (map, slot, runner, capturer) = primary_map();
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(runner);
            support::set_cursor_command_delay(&capturer, Duration::from_millis(240));
            let cancel = CancellationToken::new();
            let heartbeats = Arc::new(AtomicU32::new(0));
            let idle_reads = Arc::new(AtomicU32::new(0));
            let primary_reads = Arc::new(AtomicU32::new(0));
            let worker_map = map.clone();
            let worker_cancel = cancel.clone();
            let worker = tokio::spawn(async move {
                tokio::select! {
                    _ = worker_cancel.cancelled() => {},
                    _ = worker_map.reconcile_cursor_capture_modes() => {},
                }
            });
            let probe = {
                let map = map.clone();
                let heartbeats = Arc::clone(&heartbeats);
                let idle_reads = Arc::clone(&idle_reads);
                let primary_reads = Arc::clone(&primary_reads);
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_millis(15));
                    loop {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = ticker.tick() => {
                                let _ = map.all_idle();
                                idle_reads.fetch_add(1, Ordering::SeqCst);
                                if map
                                    .primary
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .is_some()
                                {
                                    primary_reads.fetch_add(1, Ordering::SeqCst);
                                }
                                heartbeats.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                })
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                while !support::cursor_command_entered(&capturer) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("delayed cursor command starts");
            let heartbeat_before = heartbeats.load(Ordering::SeqCst);
            let idle_before = idle_reads.load(Ordering::SeqCst);
            let primary_before = primary_reads.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(60)).await;
            let heartbeat_during = heartbeats.load(Ordering::SeqCst);
            let idle_during = idle_reads.load(Ordering::SeqCst);
            let primary_during = primary_reads.load(Ordering::SeqCst);
            assert!(support::cursor_command_entered(&capturer));
            assert!(heartbeat_during >= heartbeat_before + 2);
            assert!(idle_during >= idle_before + 2);
            assert!(primary_during >= primary_before + 2);
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if !map.cursor_registry().has_pending_capture_reconcile()
                        && map.cursor_registry().actual_capture_mode(0)
                            == CursorCaptureMode::Embedded
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("delayed cursor command converges");
            cancel.cancel();
            worker.await.expect("reconcile worker exits");
            probe.await.expect("lock probe exits");
            shutdown_runner(&slot).await;
        });
}
