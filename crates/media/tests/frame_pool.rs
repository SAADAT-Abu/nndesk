//! Tests for frame buffer pool reuse with zero per-frame heap allocation, depth=1 latest-frame slot
//! overwriting against backlog, and the cross-platform surface abstraction.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{sync::Arc, thread, time::Duration};

use nndesk_media::{
    AtomicLatestFrameSlot, FrameBufferPool, FrameSurface, GpuSurfaceBackend, PixelFormat,
};

/// Verifies the buffer pool reuses the same underlying heap memory pointer across steady state
/// acquire/release loops, without new allocations.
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

    // After two consecutive acquires at least one reuse hits, and the total allocation count stays
    // at the prewarm base of 2.
    let stats = pool.stats();
    assert_eq!(stats.allocations, 2);
    assert_eq!(stats.reuses, 2);
    assert_eq!(stats.recycles, 2);
    assert!(first_ptr != 0 && second_ptr != 0);

    // Returning a large buffer above the maximum retention cap should be dropped safely, so peak
    // memory does not stay resident.
    let tiny_limit_pool = FrameBufferPool::new(2, 8192);
    let oversized = Vec::with_capacity(65536);
    tiny_limit_pool.recycle(oversized);
    assert_eq!(tiny_limit_pool.stats().available, 0);
}

/// Verifies the `into_vec` and explicit `recycle` paths can reuse the underlying capacity together
/// with port layer DTOs.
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

/// Verifies the depth=1 latest-frame slot always keeps the latest frame under fast writes and
/// counts overwrite evictions accurately, never building latency backlog.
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

    // Verifies a blocked waiter is woken promptly by the producer, and exits immediately after
    // close without hanging.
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
    // A closed slot refuses new frames, returning them directly to the caller to reclaim memory.
    assert_eq!(slot.push(99), Some(99));
    assert_eq!(slot.take_latest(), None);
}

/// Concurrency regression test: runs `wait_latest(5s)` and `close()` racing over many rounds,
/// verifying a lost Condvar wakeup never causes a long block.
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

/// Verifies the cross-platform frame surface abstraction supports both CPU pooled buffers and the
/// future M3 GPU zero-copy handle branch.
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

/// Regression test: after `AtomicLatestFrameSlot` registers an event-driven wakeup callback, every
/// `push()` and `close()` must fire the callback immediately,
/// guaranteeing the GPUI render layer responds with zero polling the instant a decoded frame lands
/// in the slot.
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
