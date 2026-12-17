//! 帧缓冲池零每帧堆分配复用、深度=1 最新帧槽覆写防积压与跨平台表面抽象测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{sync::Arc, thread, time::Duration};

use nndesk_media::{
    AtomicLatestFrameSlot, FrameBufferPool, FrameSurface, GpuSurfaceBackend, PixelFormat,
};

/// 验证缓冲池在稳态循环获取与释放时复用同一块底层堆内存指针，不触发新增分配。
#[test]
fn frame_pool_reuses_buffer_without_steady_state_allocations() {
    let pool = FrameBufferPool::with_prewarm(4, 2, 1920 * 1080 * 4);
    let initial_stats = pool.stats();
    assert_eq!(initial_stats.allocations, 2);
    assert_eq!(initial_stats.available, 2);

    let first_ptr = {
        let mut buf = pool.acquire_sized(640 * 480 * 4);
        buf[0] = 0xAA;
        buf.as_ptr() as usize
    };
    let second_ptr = {
        let buf = pool.acquire_sized(640 * 480 * 4);
        buf.as_ptr() as usize
    };

    // 两次连续获取后至少命中复用且总分配次数保持预热基数 2。
    let stats = pool.stats();
    assert_eq!(stats.allocations, 2);
    assert_eq!(stats.reuses, 2);
    assert_eq!(stats.recycles, 2);
    assert!(first_ptr != 0 && second_ptr != 0);

    // 归还超过最大保留上限的大缓冲应被安全丢弃，避免内存峰值常驻不退。
    let tiny_limit_pool = FrameBufferPool::new(2, 8192);
    let oversized = Vec::with_capacity(65536);
    tiny_limit_pool.recycle(oversized);
    assert_eq!(tiny_limit_pool.stats().available, 0);
}

/// 验证 `into_vec` 与显式 `recycle` 路径能与端口层 DTO 协同复用底层容量。
#[test]
fn frame_pool_explicit_recycle_restores_capacity() {
    let pool = FrameBufferPool::new(2, 1024 * 1024);
    let mut owned = pool.acquire_with_capacity(4096).into_vec();
    owned.extend_from_slice(&[1, 2, 3, 4]);
    let cap_before = owned.capacity();
    pool.recycle(owned);

    let reused = pool.acquire_with_capacity(1024);
    assert!(reused.capacity() >= cap_before);
    assert_eq!(pool.stats().reuses, 1);
}

/// 验证深度=1 最新帧槽在高速写入下永远保留最新帧并准确统计覆盖淘汰数，绝不积压延迟。
#[test]
fn latest_frame_slot_overwrites_stale_frames_and_wakes_waiter() {
    let slot = Arc::new(AtomicLatestFrameSlot::<u64>::new());
    assert!(slot.push(1).is_none());
    assert_eq!(slot.push(2), Some(1));
    assert_eq!(slot.push(3), Some(2));

    let stats = slot.stats();
    assert_eq!(stats.pushed, 3);
    assert_eq!(stats.dropped, 2);
    assert!(stats.has_pending);

    assert_eq!(slot.take_latest(), Some(3));
    assert_eq!(slot.take_latest(), None);

    // 验证阻塞等待方能够被生产者及时唤醒，且关闭后立即退出不挂死。
    let producer_slot = Arc::clone(&slot);
    let producer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        let _ = producer_slot.push(42);
    });
    let received = slot.wait_latest(Duration::from_secs(1));
    assert_eq!(received, Some(42));
    assert!(producer.join().is_ok());

    slot.close();
    assert!(slot.is_closed());
    assert_eq!(slot.wait_latest(Duration::from_millis(100)), None);
    // 已关闭的槽拒绝接受新帧，直接退回给调用方回收内存。
    assert_eq!(slot.push(99), Some(99));
    assert_eq!(slot.take_latest(), None);
}

/// 并发回归测试：多轮竞争执行 `wait_latest(5s)` 与 `close()`，验证绝不发生 Condvar 丢失唤醒导致长阻塞。
#[test]
fn latest_frame_slot_close_wakes_waiter_immediately_without_lost_wakeup() {
    use std::time::Instant;

    for _ in 0..32 {
        let slot = Arc::new(AtomicLatestFrameSlot::<u64>::new());
        let closer_slot = Arc::clone(&slot);
        let started = Instant::now();
        let closer = thread::spawn(move || {
            thread::yield_now();
            closer_slot.close();
        });
        let result = slot.wait_latest(Duration::from_secs(5));
        let elapsed = started.elapsed();
        assert_eq!(result, None);
        assert!(
            elapsed < Duration::from_millis(500),
            "close() 唤醒发生丢失或滞后：{elapsed:?}"
        );
        assert!(closer.join().is_ok());
    }
}

/// 验证跨平台帧表面抽象同时支持 CPU 池化缓冲与未来 M3 GPU 零拷贝句柄分支。
#[test]
fn frame_surface_exposes_cpu_and_gpu_metadata() {
    let pool = FrameBufferPool::new(2, 1024 * 1024);
    let cpu_surface = FrameSurface::Cpu {
        width: 1280,
        height: 720,
        stride: 1280 * 4,
        pixel_format: PixelFormat::Bgra8,
        buffer: pool.acquire_sized(1280 * 720 * 4),
    };
    assert_eq!(cpu_surface.width(), 1280);
    assert_eq!(cpu_surface.height(), 720);
    assert_eq!(cpu_surface.pixel_format(), PixelFormat::Bgra8);
    assert!(!cpu_surface.is_gpu_surface());

    let gpu_surface = FrameSurface::GpuHandle {
        backend: GpuSurfaceBackend::D3D11Texture2D,
        width: 3840,
        height: 2160,
        pixel_format: PixelFormat::Nv12,
        shared_handle: 0xDEAD_BEEF,
    };
    assert!(gpu_surface.is_gpu_surface());
    assert_eq!(gpu_surface.width(), 3840);
    assert_eq!(gpu_surface.height(), 2160);
    assert_eq!(gpu_surface.pixel_format(), PixelFormat::Nv12);
}

/// 回归测试：`AtomicLatestFrameSlot` 注册事件驱动唤醒回调后，每次 `push()` 与 `close()` 必须立即触发回调，
/// 保障 GPUI 渲染层在解码落槽瞬间零轮询响应。
#[test]
fn latest_frame_slot_triggers_wakeup_callback_on_push_and_close() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let slot = Arc::new(AtomicLatestFrameSlot::<u64>::new());
    let wakeups = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakeups);
    slot.set_wakeup_callback(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));

    assert!(slot.push(1).is_none());
    assert_eq!(wakeups.load(Ordering::SeqCst), 1);
    assert_eq!(slot.push(2), Some(1));
    assert_eq!(wakeups.load(Ordering::SeqCst), 2);
    assert_eq!(slot.take_latest(), Some(2));

    slot.close();
    assert_eq!(wakeups.load(Ordering::SeqCst), 3);
}
