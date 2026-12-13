//! 真实网络监测与短命 COM 线程并发时，Iroh 绑定必须保持可回收。
//! @author kongweiguang

#![cfg(windows)]

use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use std::{
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

/// 将可能死锁的真实网络绑定隔离在可终止子进程，确保回归失败不会挂住整套测试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_bind_survives_short_lived_com_apartments() {
    const CHILD: &str = "NNDESK_MTA_BIND_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("concurrent_bind_survives_short_lived_com_apartments")
            .env(CHILD, "1")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
            Ok(status) => assert!(status.unwrap().success(), "并发绑定子进程失败"),
            Err(_) => {
                child.kill().await.expect("回收超时子进程");
                panic!("并发绑定子进程超时");
            }
        }
        return;
    }

    let running = Arc::new(AtomicBool::new(true));
    let barrier = Arc::new(Barrier::new(2));
    let worker_running = running.clone();
    let worker_barrier = barrier.clone();
    let worker = std::thread::spawn(move || {
        worker_barrier.wait();
        while worker_running.load(Ordering::Acquire) {
            // SAFETY: 当前线程独立初始化 COM，成功时在同一线程配对释放。
            let result = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
            assert!(result >= 0, "初始化测试 COM MTA 失败：{result:#x}");
            unsafe { CoUninitialize() };
            std::thread::yield_now();
        }
    });
    barrier.wait();
    for _ in 0..8 {
        let mut endpoints = tokio::task::JoinSet::new();
        for _ in 0..4 {
            endpoints
                .spawn(async { IrohTransportEndpoint::bind(EndpointConfig::loopback()).await });
        }
        while let Some(endpoint) = endpoints.join_next().await {
            endpoint
                .unwrap()
                .unwrap()
                .shutdown(Instant::now() + Duration::from_secs(3))
                .await
                .unwrap();
        }
    }
    running.store(false, Ordering::Release);
    worker.join().unwrap();
}
