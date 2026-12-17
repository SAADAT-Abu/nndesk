//! 剪贴板四重防回环、容量 32 环形多指纹池、64×64 5-bit 像素感知哈希、密码管理器隐私豁免
//! 与粘贴前 `<=80ms` 微超时抢同步集成测试（纯内存后端，严禁触碰真实宿主机剪贴板）。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::{
    CLIPBOARD_FINGERPRINT_HISTORY_TTL, CLIPBOARD_FINGERPRINT_POOL_CAPACITY,
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW, CLIPBOARD_PERCEPTUAL_MATCH_WINDOW,
    CLIPBOARD_PRIVACY_MARKER_FORMATS, ClipboardBackend, ClipboardLoopSuppressor,
    ClipboardReadDecision, InfraError, MemoryClipboardBackend, PRE_PASTE_SYNC_BUDGET,
    SystemClipboardPort, canonical_clipboard_digest, clipboard_changed_since,
    clipboard_fingerprints, contains_privacy_marker, encode_rgba_to_png, is_privacy_marker_format,
    perceptual_image_hash,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 构造指定尺寸与像素生成器的测试 PNG。
fn make_pattern_png(
    width: u32,
    height: u32,
    mut pixel_fn: impl FnMut(u32, u32) -> [u8; 4],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&pixel_fn(x, y));
        }
    }
    Ok(encode_rgba_to_png(width, height, &rgba)?)
}

/// 验证容量 32 环形多指纹池：最近 32 次远端写入在 TTL 内均被抑制（防 A→B→C→A 多机乒乓），
/// 写入第 33 条时最旧的第 1 条被淘汰放行。
#[test]
fn clipboard_ring_pool_retains_32_fingerprints_and_evicts_oldest() -> TestResult {
    assert_eq!(CLIPBOARD_FINGERPRINT_POOL_CAPACITY, 32);
    let mut suppressor = ClipboardLoopSuppressor::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW);
    let t0 = Instant::now();

    let mut digests = Vec::with_capacity(33);
    for idx in 0..33u32 {
        let payload = ClipboardPayload::Text(format!("ring-item-{idx}"));
        digests.push(canonical_clipboard_digest(&payload)?);
    }

    for (idx, digest) in digests.iter().take(32).enumerate() {
        suppressor.record_remote_write(*digest, t0 + Duration::from_millis(idx as u64 * 10));
    }
    assert_eq!(suppressor.fingerprint_pool_len(), 32);

    // 任意历史项（包括最早的第 0 项与中间项）在 60s TTL 内均判定为远端回环。
    let check_time = t0 + Duration::from_secs(5);
    for idx in [0usize, 7, 15, 31] {
        assert_eq!(
            suppressor.evaluate_read(digests[idx], true, check_time),
            ClipboardReadDecision::SuppressRemoteEcho,
            "环形池内第 {idx} 项必须被抑制"
        );
    }

    // 写入第 33 项后，环形池保持容量 32，第 0 项被淘汰，第 1 项仍受保护。
    suppressor.record_remote_write(digests[32], t0 + Duration::from_secs(6));
    assert_eq!(suppressor.fingerprint_pool_len(), 32);
    assert_eq!(
        suppressor.evaluate_read(digests[1], true, t0 + Duration::from_secs(7)),
        ClipboardReadDecision::SuppressRemoteEcho
    );
    assert_eq!(
        suppressor.evaluate_read(digests[0], true, t0 + Duration::from_secs(7)),
        ClipboardReadDecision::Emit
    );

    // 超过历史 TTL（60s）后，非 armed 的历史项自动失效，允许用户主动重新复制旧文本。
    assert_eq!(
        suppressor.evaluate_read(
            digests[10],
            true,
            t0 + CLIPBOARD_FINGERPRINT_HISTORY_TTL + Duration::from_secs(20)
        ),
        ClipboardReadDecision::Emit
    );
    Ok(())
}

/// 验证 64×64 5-bit 像素感知哈希免疫 macOS ColorSync / Win GDI+ / Snipaste ±3/255 通道重编码误差，
/// 且在显著变化或尺寸变化时立即区分放行。
#[tokio::test]
async fn clipboard_perceptual_hash_absorbs_colorsync_rounding_and_emits_distinct_image()
-> TestResult {
    // 原图（不透明截图 a=255）通道值取 32 的倍数（160/32、64/192、128），重编码叠加 +3 色彩管理误差
    // 经 64×64 双线性缩略后仍落入同一高 5 位桶（& 0xF8）。
    let orig_png = make_pattern_png(128, 128, |x, y| {
        let r = if x < 64 { 160 } else { 32 };
        let g = if y < 64 { 64 } else { 192 };
        [r, g, 128, 255]
    })?;
    let colorsync_reencoded_png = make_pattern_png(128, 128, |x, y| {
        let r = if x < 64 { 163 } else { 35 };
        let g = if y < 64 { 67 } else { 195 };
        [r, g, 131, 255]
    })?;
    // 明显不同的新截图（颜色跳变）。
    let distinct_png = make_pattern_png(128, 128, |_, _| [16, 232, 32, 255])?;
    // 尺寸不同但视觉同色的图也必须区分（原始宽高参与摘要）。
    let resized_same_color_png = make_pattern_png(160, 128, |x, y| {
        let r = if x < 80 { 160 } else { 32 };
        let g = if y < 64 { 64 } else { 192 };
        [r, g, 128, 255]
    })?;

    let fp_orig = clipboard_fingerprints(&ClipboardPayload::ImagePng(orig_png.clone()))?;
    let fp_drift =
        clipboard_fingerprints(&ClipboardPayload::ImagePng(colorsync_reencoded_png.clone()))?;
    let fp_distinct = clipboard_fingerprints(&ClipboardPayload::ImagePng(distinct_png.clone()))?;
    let fp_resized = clipboard_fingerprints(&ClipboardPayload::ImagePng(resized_same_color_png))?;

    // 精确 RGBA 摘要不同，但像素感知哈希完全一致！
    assert_ne!(fp_orig.exact, fp_drift.exact);
    assert_eq!(fp_orig.perceptual, fp_drift.perceptual);
    assert_ne!(fp_orig.perceptual, fp_distinct.perceptual);
    assert_ne!(fp_orig.perceptual, fp_resized.perceptual);

    // 透明像素预乘归零验证：全透明像素 RGB 无论为 (255,0,0,0) 还是 (0,0,0,0) 感知哈希均一致。
    let transparent_red = [255, 0, 0, 0].repeat(4);
    let transparent_zero = [0, 0, 0, 0].repeat(4);
    assert_eq!(
        perceptual_image_hash(2, 2, &transparent_red)?,
        perceptual_image_hash(2, 2, &transparent_zero)?
    );

    // 端到端通过 SystemClipboardPort 验证：远端写入原图 -> 系统重编码轻微色偏回读 -> 静默吸收。
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    port.write(&ClipboardPayload::ImagePng(orig_png)).await?;
    backend.simulate_local_copy(Some(ClipboardPayload::ImagePng(colorsync_reencoded_png)))?;
    assert_eq!(port.read().await?, None);
    // 二次读取仍被已学习的精确摘要抑制。
    assert_eq!(port.poll_changed().await?, None);

    // 新截图立即放行。
    backend.simulate_local_copy(Some(ClipboardPayload::ImagePng(distinct_png.clone())))?;
    assert_eq!(
        port.poll_changed().await?,
        Some(ClipboardPayload::ImagePng(distinct_png))
    );

    // 感知哈希超过 3s 窗口后不再误吞相似新图。
    let mut suppressor = ClipboardLoopSuppressor::default();
    let t0 = Instant::now();
    suppressor.record_remote_write_set(fp_orig, t0);
    assert_eq!(
        suppressor.evaluate_read_set(
            &fp_drift,
            true,
            t0 + CLIPBOARD_PERCEPTUAL_MATCH_WINDOW + Duration::from_secs(1)
        ),
        ClipboardReadDecision::Emit
    );
    Ok(())
}

/// 验证密码管理器隐私标记格式识别与同步跳过（文本与文件列表均绝不外泄）。
#[tokio::test]
async fn clipboard_privacy_markers_block_password_manager_leak() -> TestResult {
    for marker in CLIPBOARD_PRIVACY_MARKER_FORMATS {
        assert!(is_privacy_marker_format(marker));
        assert!(is_privacy_marker_format(&marker.to_ascii_lowercase()));
    }
    assert!(contains_privacy_marker([
        "public.utf8-plain-text",
        "org.nspasteboard.ConcealedType"
    ]));
    assert!(contains_privacy_marker([
        "CF_UNICODETEXT",
        "ExcludeClipboardContentFromMonitorProcessing"
    ]));
    assert!(contains_privacy_marker(["Clipboard Viewer Ignore"]));
    assert!(!contains_privacy_marker([
        "public.utf8-plain-text",
        "public.png"
    ]));

    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    backend.simulate_privacy_marker(true);
    backend.simulate_local_copy(Some(ClipboardPayload::Text(
        "SuperSecret!1Password".to_owned(),
    )))?;
    backend.simulate_local_file_copy(vec![PathBuf::from(r"C:\vault\secret.kdbx")])?;

    assert_eq!(port.read().await?, None);
    assert_eq!(port.poll_changed().await?, None);
    assert_eq!(port.poll_changed_files()?, None);

    // 清除隐私标记并复制普通内容后，立即恢复正常同步。
    backend.simulate_privacy_marker(false);
    let safe = ClipboardPayload::Text("ordinary-note".to_owned());
    backend.simulate_local_copy(Some(safe.clone()))?;
    assert_eq!(port.poll_changed().await?, Some(safe));
    Ok(())
}

/// 可注入读取延迟与序列号的模拟后端，用于验证粘贴前 `<=80ms` 抢同步快路径与超时放行。
struct DelayedSequenceBackend {
    seq: AtomicU64,
    read_calls: AtomicUsize,
    delay: Mutex<Duration>,
    slot: Mutex<Option<ClipboardPayload>>,
    privacy: AtomicBool,
}

impl DelayedSequenceBackend {
    fn new(delay: Duration) -> Self {
        Self {
            seq: AtomicU64::new(10),
            read_calls: AtomicUsize::new(0),
            delay: Mutex::new(delay),
            slot: Mutex::new(None),
            privacy: AtomicBool::new(false),
        }
    }

    fn set_local(&self, payload: ClipboardPayload, delay: Duration) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload);
        *self.delay.lock().unwrap_or_else(|p| p.into_inner()) = delay;
        self.seq.fetch_add(1, Ordering::SeqCst);
    }
}

impl ClipboardBackend for DelayedSequenceBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        let sleep_for = *self.delay.lock().unwrap_or_else(|p| p.into_inner());
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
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

    fn is_privacy_marked(&self) -> bool {
        self.privacy.load(Ordering::SeqCst)
    }
}

/// 验证粘贴前抢同步不会被后台同代读取的本地去重误判为空，且超时后不会阻断后续常规读取。
#[tokio::test]
async fn clipboard_sync_before_paste_survives_concurrent_poll_and_timeout() -> TestResult {
    let backend = Arc::new(DelayedSequenceBackend::new(Duration::ZERO));
    let port = SystemClipboardPort::with_backend(backend.clone());
    let before = port.change_sequence();
    let local = ClipboardPayload::Text("fresh-shared-with-background-poll".to_owned());
    backend.set_local(local.clone(), Duration::ZERO);
    // 模拟后台轮询先通过 read() 读取同一代内容并记录本地观测槽。
    assert_eq!(port.read().await?, Some(local.clone()));
    // 粘贴前抢同步必须仍返回当前内容，不能被 `poll_changed()` 的本地去重误吞。
    assert_eq!(
        port.sync_before_paste(before, PRE_PASTE_SYNC_BUDGET)
            .await?,
        Some(local)
    );

    // 模拟慢读取超时：丢弃的抢同步任务不得阻止后台后续常规轮询读取当前代。
    let before_slow = port.change_sequence();
    let slow = ClipboardPayload::Text("slow-but-must-still-sync".to_owned());
    backend.set_local(slow.clone(), Duration::from_millis(80));
    assert_eq!(
        port.sync_before_paste(before_slow, Duration::from_millis(15))
            .await?,
        None
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(port.read().await?, Some(slow));
    Ok(())
}

/// 验证非阻塞 `change_sequence()` / `changed_since()` 与 `sync_before_paste` 80ms 微超时抢同步。
#[tokio::test]
async fn clipboard_sync_before_paste_fast_path_and_micro_timeout() -> TestResult {
    assert_eq!(PRE_PASTE_SYNC_BUDGET, Duration::from_millis(80));
    assert_eq!(clipboard_changed_since(Some(5), Some(5)), Some(false));
    assert_eq!(clipboard_changed_since(Some(6), Some(5)), Some(true));
    assert_eq!(clipboard_changed_since(None, Some(5)), None);

    let backend = Arc::new(DelayedSequenceBackend::new(Duration::ZERO));
    let port = SystemClipboardPort::with_backend(backend.clone());

    // 1) 序列号未变时零延迟返回 None，绝不触发底层 read_raw。
    let seq0 = port.change_sequence();
    assert_eq!(port.changed_since(seq0), Some(false));
    assert_eq!(
        port.sync_before_paste(seq0, PRE_PASTE_SYNC_BUDGET).await?,
        None
    );
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 0);

    // 2) 序列号变更且读取快速完成：在 80ms 预算内成功抢同步。
    let fresh = ClipboardPayload::Text("fresh-before-ctrl-v".to_owned());
    backend.set_local(fresh.clone(), Duration::from_millis(5));
    assert_eq!(port.changed_since(seq0), Some(true));
    assert_eq!(
        port.sync_before_paste(seq0, PRE_PASTE_SYNC_BUDGET).await?,
        Some(fresh)
    );

    // 3) 剪贴板读取阻塞超过微超时（例如远端大图编码/锁竞争）：必须按预算超时返回 Ok(None) 不卡按键。
    let seq1 = port.change_sequence();
    backend.set_local(
        ClipboardPayload::Text("slow-payload".to_owned()),
        Duration::from_millis(220),
    );
    let started = Instant::now();
    let res = port
        .sync_before_paste(seq1, Duration::from_millis(30))
        .await?;
    assert_eq!(res, None);
    assert!(
        started.elapsed() < Duration::from_millis(160),
        "微超时抢同步不应阻塞等待底层慢读取完成：{:?}",
        started.elapsed()
    );
    Ok(())
}

/// 单帧预算必须为 4 MiB 线缆帧预留包装开销，恰好 4 MiB 的内容不得再被判为可发送。
#[test]
fn clipboard_payload_budget_leaves_control_frame_margin() {
    let limit = nndesk_infrastructure::MAX_CLIPBOARD_PAYLOAD_BYTES;
    assert_eq!(
        limit + nndesk_infrastructure::CLIPBOARD_CONTROL_FRAME_OVERHEAD_BYTES,
        4 * 1024 * 1024,
        "净预算 + 包装余量必须恰好等于 4 MiB 控制帧上限"
    );
    let fits = ClipboardPayload::Text("a".repeat(limit));
    let exact_frame = ClipboardPayload::Text("a".repeat(4 * 1024 * 1024));
    assert!(nndesk_infrastructure::clipboard_payload_fits_control_frame(
        &fits
    ));
    assert!(
        !nndesk_infrastructure::clipboard_payload_fits_control_frame(&exact_frame),
        "恰好 4 MiB 的文本必须被入队前预算拦截，而不是让异步组帧失败打死轮询"
    );
}

/// 两个消费者（Desktop / RemoteApp）各自持有文件游标时都必须看到同一次 Explorer 复制。
#[test]
fn per_consumer_file_cursor_does_not_steal_offers() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    let paths = vec![PathBuf::from(r"C:\Copied\report.txt")];
    backend.simulate_local_file_copy(paths.clone())?;
    backend.simulate_change_sequence(10);

    let mut desktop: Option<u64> = None;
    let mut remote_app: Option<u64> = None;
    let first = port.poll_changed_files_since(&mut desktop)?;
    let second = port.poll_changed_files_since(&mut remote_app)?;
    assert_eq!(first, Some(paths.clone()), "首个消费者必须看到文件供给");
    assert_eq!(
        second,
        Some(paths.clone()),
        "第二个消费者不得因为共享游标被吞掉而错过同一次复制"
    );
    assert_eq!(desktop, remote_app);
    Ok(())
}

/// 远端覆写后必须作废旧出站摘要，使 A → B → A 的第二次 A 重新发送。
#[test]
fn outbound_guard_invalidates_on_remote_write() {
    let guard = nndesk_infrastructure::ClipboardOutboundGuard::new();
    let alpha = blake3::hash(b"A");
    let initial_generation = guard.generation();
    assert!(!guard.is_duplicate(None, alpha));
    let sent = Some((initial_generation, alpha));
    assert!(guard.is_duplicate(sent, alpha), "同一代次同一摘要可抑制");
    guard.invalidate();
    assert!(
        !guard.is_duplicate(sent, alpha),
        "远端覆写后同一摘要必须重新发送"
    );
}

/// 退役令牌后的阻塞写必须被栅栏拦下，绝不覆盖新会话剪贴板。
#[tokio::test]
async fn retired_write_token_never_overwrites_clipboard() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    let token = nndesk_infrastructure::acquire_clipboard_write_token();
    assert!(
        port.write_fenced(&ClipboardPayload::Text("live".to_owned()), token)
            .await?
    );
    nndesk_infrastructure::retire_clipboard_write_token(token);
    assert!(
        !port
            .write_fenced(&ClipboardPayload::Text("late".to_owned()), token)
            .await?
    );
    assert_eq!(
        backend.read_raw()?,
        Some(ClipboardPayload::Text("live".to_owned()))
    );
    Ok(())
}
