//! 剪贴板防回环与图文双向同步集成测试：使用确定性内存后端验证文本与 PNG 图像防回环、
//! 像素级跨重编码抑制以及本地新复制放行，绝不污染宿主机真实剪贴板。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::{
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW, ClipboardBackend, ClipboardLoopSuppressor,
    ClipboardReadDecision, InfraError, MemoryClipboardBackend, PersistentClipboardWorkerBackend,
    SingleThreadClipboardDriver, SystemClipboardPort, canonical_clipboard_digest,
    decode_png_to_rgba, encode_rgba_to_png, normalize_clipboard_line_endings,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 构造指定颜色的 2x2 RGBA8 测试 PNG 图像字节。
fn sample_png(rgba_pixel: [u8; 4]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut pixels = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        pixels.extend_from_slice(&rgba_pixel);
    }
    Ok(encode_rgba_to_png(2, 2, &pixels)?)
}

/// 验证远端文本写入后本机读取自动抑制回环，直到本地用户复制新文本才恢复上报。
#[tokio::test]
async fn clipboard_suppresses_remote_text_echo_until_local_change() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let remote_text = ClipboardPayload::Text("来自远端的剪贴板文本".to_owned());
    port.write(&remote_text).await?;
    assert_eq!(
        port.last_suppressed_digest()?,
        Some(canonical_clipboard_digest(&remote_text)?)
    );

    // 多次读取同一远端写入内容均被抑制，阻断双向同步死循环。
    assert_eq!(port.read().await?, None);
    assert_eq!(port.read().await?, None);

    // 模拟本地用户复制新文本：立即放行并清除对远端写入的抑制标记。
    let local_text = ClipboardPayload::Text("本机用户新复制的文本".to_owned());
    backend.simulate_local_copy(Some(local_text.clone()))?;
    assert_eq!(port.read().await?, Some(local_text));
    assert_eq!(port.last_suppressed_digest()?, None);
    Ok(())
}

/// 验证图像写入即使经过平台 DIB/PNG 重新编码，仍可依据规范 RGBA8 BLAKE3 摘要准确抑制回环。
#[tokio::test]
async fn clipboard_suppresses_remote_image_echo_across_reencode() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::with_png_reencode_simulation());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let red_png = sample_png([255, 0, 0, 255])?;
    let remote_image = ClipboardPayload::ImagePng(red_png);
    port.write(&remote_image).await?;

    // 远端写入图像回读时必须被抑制。
    assert_eq!(port.read().await?, None);

    // 本地用户截图产生不同颜色的新图像后，必须正常读出且像素无损还原。
    let blue_png = sample_png([0, 64, 255, 255])?;
    backend.simulate_local_copy(Some(ClipboardPayload::ImagePng(blue_png)))?;
    let read_back = port.read().await?.ok_or("本地新图像必须被读出")?;
    match read_back {
        ClipboardPayload::ImagePng(bytes) => {
            let (w, h, rgba) = decode_png_to_rgba(&bytes)?;
            assert_eq!((w, h), (2, 2));
            assert_eq!(&rgba[..4], &[0, 64, 255, 255]);
        }
        ClipboardPayload::Text(_) => return Err("期望读取到图像载荷".into()),
    }
    Ok(())
}

/// 验证 `poll_changed` 既抑制远端回环，又对未变化的本地剪贴板去重避免重复广播。
#[tokio::test]
async fn clipboard_poll_changed_deduplicates_unchanged_local_content() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let local_first = ClipboardPayload::Text("first-copy".to_owned());
    backend.simulate_local_copy(Some(local_first.clone()))?;
    assert_eq!(port.poll_changed().await?, Some(local_first));
    assert_eq!(port.poll_changed().await?, None);

    let local_second = ClipboardPayload::Text("second-copy".to_owned());
    backend.simulate_local_copy(Some(local_second.clone()))?;
    assert_eq!(port.poll_changed().await?, Some(local_second));
    Ok(())
}

/// 验证损坏的 PNG 字节在写入时即被校验拦截，不会污染剪贴板或抑制状态。
#[tokio::test]
async fn clipboard_rejects_corrupt_png_payload() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend);

    let invalid = ClipboardPayload::ImagePng(b"not-a-valid-png".to_vec());
    assert!(port.write(&invalid).await.is_err());
    assert_eq!(port.last_suppressed_digest()?, None);
    Ok(())
}

/// 计算标准 PNG 块（chunk type + data）的 IEEE CRC32，用于构造合法 IHDR 头测试解压炸弹门禁。
fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// 回归测试：构造带合法 CRC 的极小 PNG IHDR 声明 `10000x10000` 超大尺寸，验证解码前即被尺寸/内存上限拦截。
#[test]
fn clipboard_rejects_png_decompression_bomb_before_allocating() -> TestResult {
    let mut bomb = Vec::new();
    // PNG 文件签名（8 字节）
    bomb.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    // 合法 IHDR 块（宽 10000、高 10000、8-bit RGBA）
    let mut ihdr = Vec::with_capacity(17);
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&10_000u32.to_be_bytes());
    ihdr.extend_from_slice(&10_000u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    bomb.extend_from_slice(&13u32.to_be_bytes());
    bomb.extend_from_slice(&ihdr);
    bomb.extend_from_slice(&png_crc32(&ihdr).to_be_bytes());

    let err = decode_png_to_rgba(&bomb)
        .err()
        .ok_or("10000x10000 超大尺寸 PNG 必须在解码前被拦截")?;
    assert!(
        err.to_string().contains("size")
            || err.to_string().contains("limits")
            || err.to_string().contains("header"),
        "错误应明确指出尺寸或头部上限限制：{err}"
    );
    Ok(())
}

/// 回归测试：高并发交替执行远端 `write` 与本地轮询 `read`/`poll_changed`，验证绝不发生 TOCTOU 回环泄漏。
#[tokio::test]
async fn clipboard_concurrent_write_and_poll_never_leaks_remote_echo() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend);

    let writer_port = port.clone();
    let writer = tokio::spawn(async move {
        for idx in 0..40u32 {
            let payload = ClipboardPayload::Text(format!("remote-sync-payload-{idx}"));
            writer_port.write(&payload).await?;
        }
        Ok::<(), nndesk_application::AppError>(())
    });

    let reader_port = port.clone();
    let reader = tokio::spawn(async move {
        for _ in 0..80u32 {
            if let Some(leaked) = reader_port.read().await.map_err(|err| err.to_string())? {
                return Err(format!("并发轮询错误回读到远端写入内容：{leaked:?}"));
            }
            if let Some(leaked) = reader_port
                .poll_changed()
                .await
                .map_err(|err| err.to_string())?
            {
                return Err(format!("并发增量轮询错误回读到远端写入内容：{leaked:?}"));
            }
        }
        Ok::<(), String>(())
    });

    writer.await??;
    reader.await?.map_err(std::io::Error::other)?;
    Ok(())
}

/// 验证跨平台文本换行符统一规范为 LF，且 CRLF / CR / LF 产出完全一致的 BLAKE3 内容指纹。
#[tokio::test]
async fn clipboard_normalizes_crlf_and_cr_to_lf_with_identical_digest() -> TestResult {
    assert_eq!(
        normalize_clipboard_line_endings("line1\r\nline2\rline3\n"),
        "line1\nline2\nline3\n"
    );

    let lf = ClipboardPayload::Text("alpha\nbeta\ngamma".to_owned());
    let crlf = ClipboardPayload::Text("alpha\r\nbeta\r\ngamma".to_owned());
    let cr = ClipboardPayload::Text("alpha\rbeta\rgamma".to_owned());
    assert_eq!(
        canonical_clipboard_digest(&lf)?,
        canonical_clipboard_digest(&crlf)?
    );
    assert_eq!(
        canonical_clipboard_digest(&lf)?,
        canonical_clipboard_digest(&cr)?
    );

    // 远端写入 LF，本机平台回读变为 CRLF 时仍须命中防回环抑制；本地新复制的 CRLF 输出统一为 LF。
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    port.write(&lf).await?;
    backend.simulate_local_copy(Some(crlf))?;
    assert_eq!(port.read().await?, None);

    backend.simulate_local_copy(Some(ClipboardPayload::Text("new\r\nlocal".to_owned())))?;
    assert_eq!(
        port.read().await?,
        Some(ClipboardPayload::Text("new\nlocal".to_owned()))
    );
    Ok(())
}

/// 验证 1000ms 回环抑制窗口：窗口内瞬时空读不清除远端指纹，窗口过期后空读清除抑制态以放行后续同内容复制。
#[test]
fn clipboard_suppression_window_absorbs_transient_empty_bounce_and_expires_after_1000ms()
-> TestResult {
    let mut suppressor = ClipboardLoopSuppressor::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW);
    let digest_a = canonical_clipboard_digest(&ClipboardPayload::Text("hello".to_owned()))?;
    let digest_b = canonical_clipboard_digest(&ClipboardPayload::Text("world".to_owned()))?;

    let t0 = Instant::now();
    suppressor.record_remote_write(digest_a, t0);
    assert!(suppressor.is_within_suppression_window(t0 + Duration::from_millis(500)));
    assert!(!suppressor.is_within_suppression_window(t0 + Duration::from_millis(1_000)));

    // 模拟 X11/Wayland 在写入后 200ms 出现短暂空读抖动：抑制指纹必须保留，400ms 回弹仍被抑制。
    suppressor.on_empty_read(t0 + Duration::from_millis(200));
    assert_eq!(suppressor.last_suppressed_digest(), Some(digest_a));
    assert_eq!(
        suppressor.evaluate_read(digest_a, false, t0 + Duration::from_millis(400)),
        ClipboardReadDecision::SuppressRemoteEcho
    );

    // 超出 1000ms 保护期后若剪贴板真实清空，解除抑制标记；此后用户再手动复制相同文本应放行。
    suppressor.on_empty_read(t0 + Duration::from_millis(1_200));
    assert_eq!(suppressor.last_suppressed_digest(), None);
    assert_eq!(
        suppressor.evaluate_read(digest_a, false, t0 + Duration::from_millis(1_300)),
        ClipboardReadDecision::Emit
    );

    // 写入远端内容后若本机立即复制不同内容 B，不需等待 1000ms 立即放行并清空远端抑制标记。
    let t1 = t0 + Duration::from_millis(2_000);
    suppressor.record_remote_write(digest_a, t1);
    assert_eq!(
        suppressor.evaluate_read(digest_b, true, t1 + Duration::from_millis(50)),
        ClipboardReadDecision::Emit
    );
    assert_eq!(suppressor.last_suppressed_digest(), None);
    assert_eq!(
        suppressor.evaluate_read(digest_b, true, t1 + Duration::from_millis(100)),
        ClipboardReadDecision::SuppressUnchangedLocal
    );
    Ok(())
}

/// 观测型单线程剪贴板驱动：记录实例创建次数、执行线程 ID 与 Drop 回收状态。
struct MockPersistentDriver {
    slot: Option<ClipboardPayload>,
    owner_thread: ThreadId,
    observed_threads: Arc<Mutex<Vec<ThreadId>>>,
    dropped: Arc<AtomicBool>,
}

impl SingleThreadClipboardDriver for MockPersistentDriver {
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        let current = thread::current().id();
        assert_eq!(current, self.owner_thread);
        if let Ok(mut guard) = self.observed_threads.lock() {
            guard.push(current);
        }
        Ok(self.slot.clone())
    }

    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let current = thread::current().id();
        assert_eq!(current, self.owner_thread);
        if let Ok(mut guard) = self.observed_threads.lock() {
            guard.push(current);
        }
        self.slot = Some(payload.clone());
        Ok(())
    }
}

impl Drop for MockPersistentDriver {
    fn drop(&mut self) {
        assert_eq!(thread::current().id(), self.owner_thread);
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// 验证专用长生命周期后台单线程只创建一次驱动实例（绝不因读写返回销毁 selection owner），
/// 并在 `Drop` 时优雅退出工作线程且在同线程销毁底层驱动实例。
#[test]
fn persistent_clipboard_worker_reuses_single_instance_and_drops_gracefully() -> TestResult {
    let caller_thread = thread::current().id();
    let create_count = Arc::new(AtomicUsize::new(0));
    let observed_threads = Arc::new(Mutex::new(Vec::new()));
    let dropped = Arc::new(AtomicBool::new(false));

    let factory_count = create_count.clone();
    let factory_threads = observed_threads.clone();
    let factory_dropped = dropped.clone();

    {
        let backend = PersistentClipboardWorkerBackend::from_factory(move || {
            factory_count.fetch_add(1, Ordering::SeqCst);
            Ok(MockPersistentDriver {
                slot: None,
                owner_thread: thread::current().id(),
                observed_threads: factory_threads.clone(),
                dropped: factory_dropped.clone(),
            })
        });

        // 惰性初始化：尚未调用读写前不创建驱动实例。
        assert_eq!(create_count.load(Ordering::SeqCst), 0);

        let first = ClipboardPayload::Text("stay-alive-on-x11-wayland".to_owned());
        backend.write_raw(&first)?;
        assert_eq!(backend.read_raw()?, Some(first));

        let second = ClipboardPayload::Text("second-write-same-owner".to_owned());
        backend.write_raw(&second)?;
        assert_eq!(backend.read_raw()?, Some(second));

        // 多次读写全程复用唯一实例，绝不重复创建/销毁。
        assert_eq!(create_count.load(Ordering::SeqCst), 1);
        assert!(!dropped.load(Ordering::SeqCst));
    }

    // Drop 后后台线程必然已优雅退出，且驱动实例在工作线程内部完成析构。
    assert!(dropped.load(Ordering::SeqCst));

    let threads = observed_threads
        .lock()
        .map_err(|_| "threads lock poisoned")?;
    assert_eq!(threads.len(), 4);
    assert!(threads.iter().all(|&tid| tid != caller_thread));
    assert!(threads.iter().all(|&tid| tid == threads[0]));
    Ok(())
}

/// 带 OS 剪贴板序列号模拟的内存后端，用于验证 `poll_changed` 序列号未变时直接跳过底层读取。
struct SequencedMockClipboardBackend {
    seq: AtomicU64,
    read_calls: AtomicUsize,
    slot: Mutex<Option<ClipboardPayload>>,
}

impl SequencedMockClipboardBackend {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            read_calls: AtomicUsize::new(0),
            slot: Mutex::new(None),
        }
    }

    fn set_local(&self, payload: Option<ClipboardPayload>) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = payload;
        self.seq.fetch_add(1, Ordering::SeqCst);
    }
}

impl ClipboardBackend for SequencedMockClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }
}

/// 回归测试：当 OS 剪贴板序列号未变时，`poll_changed` 直接走快路径返回 `None`，绝不触发底层 `read_raw`。
#[tokio::test]
async fn clipboard_poll_changed_skips_backend_read_when_os_sequence_unchanged() -> TestResult {
    let backend = Arc::new(SequencedMockClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    backend.set_local(Some(ClipboardPayload::Text("hello".to_owned())));
    assert_eq!(
        port.poll_changed().await?,
        Some(ClipboardPayload::Text("hello".to_owned()))
    );
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 1);

    assert_eq!(port.poll_changed().await?, None);
    assert_eq!(port.poll_changed().await?, None);
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 1);

    port.write(&ClipboardPayload::Text("from-remote".to_owned()))
        .await?;
    assert_eq!(port.poll_changed().await?, None);
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 1);

    backend.set_local(Some(ClipboardPayload::Text("local-v2".to_owned())));
    assert_eq!(
        port.poll_changed().await?,
        Some(ClipboardPayload::Text("local-v2".to_owned()))
    );
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 2);
    Ok(())
}

/// 回归测试（Finding 4A）：两个并发会话共享同一个 `SystemClipboardPort` 单例时，
/// 各自维护独立的 `last_polled_seq` + `change_sequence()` + `read()`：
/// 1) 一次本地复制使 `change_sequence` 递增后，两个并发消费者都能完整观测到该变更，互不饿死；
/// 2) 序列号未变时双方重复轮询均走 O(1) 快路径，触发零次底层 `read_raw`；
/// 3) 远端 `write()` 写入的内容仍由共享 `SystemClipboardPort` 统一抑制回环，双方均返回 `None`。
#[tokio::test]
async fn clipboard_per_session_sequence_allows_two_consumers_without_starvation_and_skips_unchanged()
-> TestResult {
    async fn poll_session(
        port: &dyn ClipboardPort,
        last_polled_seq: &mut Option<u64>,
    ) -> Result<Option<ClipboardPayload>, nndesk_application::AppError> {
        let seq_before = port.change_sequence();
        if seq_before.is_some() && seq_before == *last_polled_seq {
            return Ok(None);
        }
        let result = port.read().await?;
        *last_polled_seq = seq_before;
        Ok(result)
    }

    let backend = Arc::new(SequencedMockClipboardBackend::new());
    let port: Arc<dyn ClipboardPort> = Arc::new(SystemClipboardPort::with_backend(backend.clone()));
    let mut session_a_seq = None;
    let mut session_b_seq = None;

    // 1. 本地复制一次：两个并发会话均能观测到新内容，不再因共享序列号被先到者消费而饿死。
    backend.set_local(Some(ClipboardPayload::Text("shared-local-v1".to_owned())));
    assert_eq!(
        poll_session(port.as_ref(), &mut session_a_seq).await?,
        Some(ClipboardPayload::Text("shared-local-v1".to_owned()))
    );
    assert_eq!(
        poll_session(port.as_ref(), &mut session_b_seq).await?,
        Some(ClipboardPayload::Text("shared-local-v1".to_owned()))
    );
    let reads_after_first_change = backend.read_calls.load(Ordering::SeqCst);
    assert_eq!(reads_after_first_change, 2);

    // 2. 序列号未变化时，双方继续高频轮询必须零次触发底层 `read_raw`。
    for _ in 0..5 {
        assert_eq!(poll_session(port.as_ref(), &mut session_a_seq).await?, None);
        assert_eq!(poll_session(port.as_ref(), &mut session_b_seq).await?, None);
    }
    assert_eq!(
        backend.read_calls.load(Ordering::SeqCst),
        reads_after_first_change
    );

    // 3. 远端写入后，双方均受共享防回环保护返回 `None`，且序列号未再变时同样零次底层读取。
    port.write(&ClipboardPayload::Text("remote-echo-v1".to_owned()))
        .await?;
    assert_eq!(poll_session(port.as_ref(), &mut session_a_seq).await?, None);
    assert_eq!(poll_session(port.as_ref(), &mut session_b_seq).await?, None);
    let reads_after_remote_echo = backend.read_calls.load(Ordering::SeqCst);
    assert_eq!(reads_after_remote_echo, reads_after_first_change + 2);
    assert_eq!(poll_session(port.as_ref(), &mut session_a_seq).await?, None);
    assert_eq!(poll_session(port.as_ref(), &mut session_b_seq).await?, None);
    assert_eq!(
        backend.read_calls.load(Ordering::SeqCst),
        reads_after_remote_echo
    );

    // 4. 本地再次复制新内容后，两个会话再次同时观测到新值。
    backend.set_local(Some(ClipboardPayload::Text("shared-local-v2".to_owned())));
    assert_eq!(
        poll_session(port.as_ref(), &mut session_b_seq).await?,
        Some(ClipboardPayload::Text("shared-local-v2".to_owned()))
    );
    assert_eq!(
        poll_session(port.as_ref(), &mut session_a_seq).await?,
        Some(ClipboardPayload::Text("shared-local-v2".to_owned()))
    );
    assert_eq!(
        backend.read_calls.load(Ordering::SeqCst),
        reads_after_remote_echo + 2
    );
    Ok(())
}
