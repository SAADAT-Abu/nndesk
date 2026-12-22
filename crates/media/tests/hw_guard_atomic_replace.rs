//! Regression for a failed atomic replacement of the hardware encode circuit breaker file: the
//! original valid record must be kept byte for byte.
//!
//! @author kongweiguang

#![cfg(feature = "desktop")]

use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU64, Ordering},
};

use nndesk_media::{HardwareCodecFaultRecord, driver_fault_guard_path, save_driver_fault_record};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nndesk-hw-guard-atomic-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test dir");
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn record(reason: &str) -> HardwareCodecFaultRecord {
    HardwareCodecFaultRecord {
        exit_code: Some(0xC0000094u32 as i32),
        exit_code_hex: Some("0xC0000094".to_owned()),
        stage: "mf_hevc_encoder_format".to_owned(),
        reason: reason.to_owned(),
        gpu_fingerprint: "test-gpu".to_owned(),
        recorded_at_unix: 1_760_000_000,
    }
}

#[cfg(windows)]
#[test]
fn replace_failure_preserves_original_guard_file_byte_for_byte() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TestDir::new();
    let original_record = record("original-valid-record");
    save_driver_fault_record(&dir.0, &original_record).expect("write original record");
    let path = driver_fault_guard_path(&dir.0);
    let original = std::fs::read(&path).expect("read original record");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .expect("exclusively lock guard record");

    let error = save_driver_fault_record(&dir.0, &record("replacement"))
        .expect_err("共享锁必须让原子替换失败");
    assert!(error.contains("原记录已保留"), "{error}");
    drop(lock);
    assert_eq!(
        std::fs::read(&path).expect("read preserved record"),
        original,
        "替换失败不得删除或改写原有效熔断文件"
    );
    assert_no_temp_files(&dir.0);
}

fn assert_no_temp_files(dir: &std::path::Path) {
    let leftover = std::fs::read_dir(dir)
        .expect("list guard dir")
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftover, "成功或失败后不得残留熔断临时文件");
}

#[test]
fn concurrent_saves_use_unique_temp_files_and_leave_valid_json() {
    let dir = TestDir::new();
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::new();
    for index in 0..workers {
        let barrier = Arc::clone(&barrier);
        let root = dir.0.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            save_driver_fault_record(&root, &record(&format!("record-{index}")))
                .expect("concurrent atomic save");
        }));
    }
    for handle in handles {
        handle.join().expect("join concurrent save");
    }

    assert_no_temp_files(&dir.0);
    let raw = std::fs::read(driver_fault_guard_path(&dir.0)).expect("read final guard");
    let parsed: HardwareCodecFaultRecord =
        serde_json::from_slice(&raw).expect("final guard must be complete JSON");
    assert!(parsed.reason.starts_with("record-"));
}
