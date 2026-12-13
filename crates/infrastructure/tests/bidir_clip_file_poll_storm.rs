//! Wave 4 复审回归：本地复制文件（`CF_HDROP`，无文本/图像）后同一轮询周期交替调用
//! `poll_changed_files()` / `poll_changed()` / `read()`，文件供给只上报一次，绝不每拍无限重发。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::platform::clipboard::{
    ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort,
};

/// 构造“本地复制文件”剪贴板场景：无文本/图像载荷、存在非载荷格式、含指定文件列表；`seq == 0` 表示平台无序列号。
fn local_file_copy_port(
    files: Vec<PathBuf>,
    seq: u64,
) -> (Arc<MemoryClipboardBackend>, SystemClipboardPort) {
    let backend = Arc::new(MemoryClipboardBackend::new());
    backend.simulate_local_copy(None).expect("clear payload");
    backend.simulate_non_payload_format(true);
    backend.simulate_local_file_copy(files).expect("copy files");
    if seq != 0 {
        backend.simulate_change_sequence(seq);
    }
    let dyn_backend: Arc<dyn ClipboardBackend> = backend.clone();
    (backend, SystemClipboardPort::with_backend(dyn_backend))
}

/// 交替轮询文本/图像与文件通道若干轮，断言文件通道始终不再重复上报。
async fn assert_no_repeat_file_emit(port: &SystemClipboardPort, rounds: usize) {
    for round in 0..rounds {
        assert_eq!(port.poll_changed().await.expect("poll text"), None);
        assert_eq!(port.read().await.expect("read text"), None);
        assert_eq!(
            port.poll_changed_files().expect("poll files"),
            None,
            "第 {round} 轮不得重复上报同一批本地文件"
        );
    }
}

#[tokio::test]
async fn local_file_copy_emits_once_across_interleaved_polls_without_os_sequence() {
    let files = vec![PathBuf::from("D:\\Docs\\a.pdf")];
    let (_backend, port) = local_file_copy_port(files.clone(), 0);

    assert_eq!(port.poll_changed_files().expect("first"), Some(files));
    assert_no_repeat_file_emit(&port, 6).await;
}

#[tokio::test]
async fn local_file_copy_uses_independent_file_cursor_and_reemits_only_on_real_user_actions() {
    let a = vec![PathBuf::from("D:\\Docs\\a.pdf")];
    let b = vec![PathBuf::from("D:\\Docs\\b.pdf")];
    let (backend, port) = local_file_copy_port(a.clone(), 700);

    assert_eq!(port.poll_changed_files().expect("emit a"), Some(a.clone()));
    assert_no_repeat_file_emit(&port, 4).await;

    // 用户复制另一批文件：序列号推进，正常上报
    backend.simulate_local_file_copy(b.clone()).expect("copy b");
    backend.simulate_change_sequence(701);
    assert_eq!(port.poll_changed_files().expect("emit b"), Some(b));
    assert_no_repeat_file_emit(&port, 2).await;

    // 用户改复制文本（文件列表消失）后再次复制 a：属于新的用户动作，必须重新上报
    backend
        .simulate_local_file_copy(Vec::new())
        .expect("clear files");
    backend.simulate_non_payload_format(false);
    backend
        .simulate_local_copy(Some(ClipboardPayload::Text("plain".to_owned())))
        .expect("copy text");
    backend.simulate_change_sequence(702);
    assert_eq!(port.poll_changed_files().expect("text only"), None);

    backend.simulate_local_copy(None).expect("clear text");
    backend.simulate_non_payload_format(true);
    backend
        .simulate_local_file_copy(a.clone())
        .expect("copy a again");
    backend.simulate_change_sequence(703);
    assert_eq!(port.poll_changed_files().expect("re-emit a"), Some(a));
    assert_no_repeat_file_emit(&port, 2).await;
}

/// 文件列表保持不变但系统序列号推进时，用户再次复制必须产生新供给。
#[tokio::test]
async fn copying_same_files_again_with_new_sequence_emits_again() {
    let files = vec![PathBuf::from("D:\\Docs\\a.pdf")];
    let (backend, port) = local_file_copy_port(files.clone(), 810);
    assert_eq!(
        port.poll_changed_files().expect("first"),
        Some(files.clone())
    );
    assert_no_repeat_file_emit(&port, 2).await;
    backend
        .simulate_local_file_copy(files.clone())
        .expect("copy again");
    backend.simulate_change_sequence(811);
    assert_eq!(port.poll_changed_files().expect("second copy"), Some(files));
    assert_no_repeat_file_emit(&port, 2).await;
}

/// 系统序列号变化不能解除远端文件防回环和虚拟文件来源限制。
#[test]
fn new_sequence_keeps_remote_file_echo_suppressed() {
    let files = vec![PathBuf::from("D:\\Docs\\remote.pdf")];
    let (backend, port) = local_file_copy_port(files.clone(), 820);
    port.write_files(&files).expect("remote files");
    backend.simulate_change_sequence(821);
    assert_eq!(port.poll_changed_files().expect("remote echo"), None);
    backend.simulate_virtual_origin_marker(true);
    backend.simulate_change_sequence(822);
    assert_eq!(port.poll_changed_files().expect("virtual origin"), None);
    backend.simulate_virtual_origin_marker(false);
    backend.simulate_privacy_marker(true);
    backend.simulate_change_sequence(823);
    assert_eq!(port.poll_changed_files().expect("private content"), None);
}

struct RacingFileBackend {
    sequence: AtomicU64,
    advance_after_sample: AtomicBool,
    advance_on_read: AtomicBool,
    private_after_read: AtomicBool,
    virtual_after_read: AtomicBool,
    files: Vec<PathBuf>,
}

impl ClipboardBackend for RacingFileBackend {
    /// 测试只涉及文件格式，文本读取保持空值。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, nndesk_infrastructure::InfraError> {
        Ok(None)
    }

    /// 测试不写入系统剪贴板，避免引入真实环境副作用。
    fn write_raw(&self, _: &ClipboardPayload) -> Result<(), nndesk_infrastructure::InfraError> {
        Ok(())
    }

    /// 模拟锁外观察到旧序号后，另一轮轮询先完成新序号。
    fn change_sequence(&self) -> Option<u64> {
        let value = self.sequence.load(Ordering::SeqCst);
        if self.advance_after_sample.swap(false, Ordering::SeqCst) {
            self.sequence.fetch_add(1, Ordering::SeqCst);
        }
        Some(value)
    }

    /// 模拟读取时剪贴板被其他进程替换。
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, nndesk_infrastructure::InfraError> {
        if self.advance_on_read.swap(false, Ordering::SeqCst) {
            self.sequence.fetch_add(1, Ordering::SeqCst);
        }
        Ok(self.files.clone())
    }

    /// 模拟读取期间出现隐私标记。
    fn is_privacy_marked(&self) -> bool {
        self.private_after_read.load(Ordering::SeqCst) && self.sequence.load(Ordering::SeqCst) > 900
    }

    /// 模拟读取期间出现远端虚拟文件标记。
    fn is_virtual_clipboard_origin(&self) -> bool {
        self.virtual_after_read.load(Ordering::SeqCst) && self.sequence.load(Ordering::SeqCst) > 900
    }
}

/// 锁外过期快照不能使同一版本文件供给被重复发送。
#[test]
fn stale_sequence_before_lock_does_not_republish_current_files() {
    let backend = Arc::new(RacingFileBackend {
        sequence: AtomicU64::new(900),
        advance_after_sample: AtomicBool::new(true),
        advance_on_read: AtomicBool::new(false),
        private_after_read: AtomicBool::new(false),
        virtual_after_read: AtomicBool::new(false),
        files: vec![PathBuf::from("D:\\Docs\\same.pdf")],
    });
    let port = SystemClipboardPort::with_backend(backend);
    assert!(port.poll_changed_files().unwrap().is_some());
    assert_eq!(port.poll_changed_files().unwrap(), None);
}

/// 读取跨代或内容被标为隐私时不能提前推进游标或泄露文件。
#[test]
fn changed_or_private_files_during_read_are_not_published() {
    let backend = Arc::new(RacingFileBackend {
        sequence: AtomicU64::new(900),
        advance_after_sample: AtomicBool::new(false),
        advance_on_read: AtomicBool::new(true),
        private_after_read: AtomicBool::new(true),
        virtual_after_read: AtomicBool::new(false),
        files: vec![PathBuf::from("D:\\Docs\\private.pdf")],
    });
    let port = SystemClipboardPort::with_backend(backend.clone());
    assert_eq!(port.poll_changed_files().unwrap(), None);
    backend.private_after_read.store(false, Ordering::SeqCst);
    assert!(port.poll_changed_files().unwrap().is_some());
}

/// 仅序列变化和虚拟来源变化也各自拒绝跨代文件，留给下一轮重新读取。
#[test]
fn switching_sequence_or_virtual_origin_during_read_retries() {
    for virtual_origin in [false, true] {
        let backend = Arc::new(RacingFileBackend {
            sequence: AtomicU64::new(900),
            advance_after_sample: AtomicBool::new(false),
            advance_on_read: AtomicBool::new(true),
            private_after_read: AtomicBool::new(false),
            virtual_after_read: AtomicBool::new(virtual_origin),
            files: vec![PathBuf::from("D:\\Docs\\changed.pdf")],
        });
        let port = SystemClipboardPort::with_backend(backend.clone());
        assert_eq!(port.poll_changed_files().unwrap(), None);
        backend.virtual_after_read.store(false, Ordering::SeqCst);
        assert!(port.poll_changed_files().unwrap().is_some());
    }
}
