//! 双向剪贴板同步适配器（持久单线程 `arboard` + `>4MiB` 大图压缩/分块 + 文件列表 `CF_HDROP` + 四重防回环）。
//!
//! 治本设计要点：
//! - **专用长生命周期单线程持有唯一 `arboard::Clipboard` 实例**（见 `clipboard_worker`）：根治 Linux X11/Wayland
//!   写入即丢失与跨线程冲突；
//! - **四重防回环**（见 `clipboard_suppressor`）：OS 序列号快路径 + 容量 32 环形多指纹池 + 像素感知哈希 +
//!   1000ms 空读保护窗，免疫 ColorSync / GDI+ / Snipaste 重编码乒乓；
//! - **隐私豁免**（见 `clipboard_privacy`）：读取前后双重探测密码管理器标记，命中即跳过，绝不外泄；
//! - **粘贴前抢同步**：`sync_before_paste` 以序列号 O(1) 快检 + `<=80ms` 微超时增量读取，超时不阻塞按键。
//!
//! @author kongweiguang

#[path = "clipboard_arboard.rs"]
mod clipboard_arboard;

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub use clipboard_arboard::ArboardClipboardBackend;
use nndesk_application::{
    AppError,
    ports::system::{ClipboardPayload, ClipboardPort},
};
use tokio::task;

use crate::error::InfraError;
pub use crate::platform::{
    clipboard_codec::{
        CLIPBOARD_CONTROL_FRAME_OVERHEAD_BYTES, ClipboardChunkAssembler, ClipboardImageChunk,
        DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES, MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES,
        MAX_CLIPBOARD_PAYLOAD_BYTES, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
        canonical_clipboard_digest, clipboard_payload_fits_control_frame, decode_png_to_rgba,
        encode_rgba_to_png, encode_rgba_to_png_fitting_budget, normalize_clipboard_line_endings,
        normalize_clipboard_payload, split_clipboard_image_chunks,
    },
    clipboard_files::{
        ClipboardBackend, MemoryClipboardBackend, SingleThreadClipboardDriver,
        canonical_file_list_digest, decode_file_uri_list, encode_file_uri_list,
        read_system_clipboard_files, write_system_clipboard_files,
    },
    clipboard_privacy::{
        CLIPBOARD_PRIVACY_MARKER_FORMATS, PRE_PASTE_SYNC_BUDGET, clipboard_changed_since,
        contains_privacy_marker, is_privacy_marker_format, system_clipboard_change_sequence,
        system_clipboard_has_any_format, system_clipboard_privacy_marked,
    },
    clipboard_suppressor::{
        CLIPBOARD_FINGERPRINT_HISTORY_TTL, CLIPBOARD_FINGERPRINT_POOL_CAPACITY,
        CLIPBOARD_LOOP_SUPPRESSION_WINDOW, CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS,
        CLIPBOARD_PERCEPTUAL_MATCH_WINDOW, ClipboardFingerprintSet, ClipboardLoopSuppressor,
        ClipboardReadDecision, PERCEPTUAL_CHANNEL_MASK, PERCEPTUAL_HASH_SIDE,
        clipboard_fingerprints, perceptual_image_hash,
    },
    clipboard_worker::PersistentClipboardWorkerBackend,
    virtual_file_source::{is_own_virtual_clipboard_sequence, record_virtual_clipboard_sequence},
    win_virtual_file_drop::system_clipboard_has_virtual_origin_marker,
};

/// 进程级剪贴板写盘栅栏：每个剪贴板写入者持有唯一令牌，退役后其已排队但未执行的阻塞写必须放弃。
///
/// 设计原因：`arboard` 写盘运行在 `spawn_blocking` 线程，取消异步 Future 无法中断已在执行的
/// 阻塞调用；只有用进程级令牌栅栏在真正触碰 OS 剪贴板前复核，才能保证已取消会话不会覆盖
/// 新会话刚写入的剪贴板内容，同时不误伤并存的其它活跃会话。
static NEXT_CLIPBOARD_WRITE_TOKEN: AtomicU64 = AtomicU64::new(1);
static RETIRED_CLIPBOARD_WRITE_TOKENS: OnceLock<Mutex<VecDeque<u64>>> = OnceLock::new();
/// 退役令牌环形记录上限：只需覆盖当前并发会话数若干倍，避免无限增长。
const RETIRED_WRITE_TOKEN_MEMORY: usize = 256;

/// 申请一个唯一的剪贴板写盘令牌，供单次会话写盘生命周期使用。
pub fn acquire_clipboard_write_token() -> u64 {
    NEXT_CLIPBOARD_WRITE_TOKEN.fetch_add(1, Ordering::AcqRel)
}

/// 写盘令牌守卫：持有唯一令牌，Drop 时自动退役。
///
/// 设计原因：写入任务被 `abort()` 时不会执行任何收尾代码，只有 RAII 才能在 Future 被丢弃时
/// 退役令牌，从而让已排队但未执行的 `spawn_blocking` 写盘在真正触碰 OS 剪贴板前放弃。
#[derive(Debug)]
pub struct ClipboardWriteToken(u64);

impl ClipboardWriteToken {
    /// 取得一个唯一的写盘令牌。
    pub fn acquire() -> Self {
        Self(acquire_clipboard_write_token())
    }

    /// 返回令牌编号，供阻塞写盘前复核。
    pub fn id(&self) -> u64 {
        self.0
    }
}

impl Drop for ClipboardWriteToken {
    /// 任务结束或被中止时一律退役令牌。
    fn drop(&mut self) {
        retire_clipboard_write_token(self.0);
    }
}

/// 退役指定令牌：此后该令牌已排队但未落盘的阻塞写不得再触碰 OS 剪贴板。
pub fn retire_clipboard_write_token(token: u64) {
    let retired = RETIRED_CLIPBOARD_WRITE_TOKENS.get_or_init(|| Mutex::new(VecDeque::new()));
    let mut retired = retired.lock().unwrap_or_else(|error| error.into_inner());
    if retired.len() >= RETIRED_WRITE_TOKEN_MEMORY {
        retired.pop_front();
    }
    retired.push_back(token);
}

/// 判断写盘令牌是否仍有效；已退役令牌的迟到阻塞写必须放弃，避免覆盖新会话剪贴板。
pub fn clipboard_write_token_is_active(token: u64) -> bool {
    RETIRED_CLIPBOARD_WRITE_TOKENS.get().is_none_or(|retired| {
        !retired
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&token)
    })
}

/// 出站剪贴板去重代次。
///
/// 设计原因：远端写入本机剪贴板（A→B）后，本地刻意重新复制回原内容（A）时，若仍沿用
/// “上次已发送摘要”抑制，第二次 A 会被误判为已同步而永远到不了对端。每次远端覆盖本机
/// 剪贴板都必须推进代次，发送侧只在代次未变且摘要相同才允许抑制。
#[derive(Clone, Debug, Default)]
pub struct ClipboardOutboundGuard {
    generation: Arc<AtomicU64>,
}

impl ClipboardOutboundGuard {
    /// 创建初始代次的出站去重守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前代次快照。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 本机剪贴板被远端覆盖后作废全部历史出站摘要。
    pub fn invalidate(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 跳过"上次已发送摘要"的抑制判定应结合代次，使 `A → B → A` 的第二次 `A` 必定重发。
    pub fn is_duplicate(
        &self,
        last_sent: Option<(u64, blake3::Hash)>,
        digest: blake3::Hash,
    ) -> bool {
        last_sent
            .is_some_and(|(generation, sent)| generation == self.generation() && sent == digest)
    }
}

/// 带多指纹环形池、隐私豁免、OS 序列号快路径、大图压缩与文件列表同步支持的 `ClipboardPort` 实现。
#[derive(Clone)]
pub struct SystemClipboardPort {
    backend: Arc<dyn ClipboardBackend>,
    guard: Arc<Mutex<ClipboardLoopSuppressor>>,
    last_polled_seq: Arc<Mutex<Option<u64>>>,
    /// 文件列表轮询专用序列号游标：与文本/图像游标独立，序列号未变时 O(1) 跳过且零 `OpenClipboard` 抢锁。
    last_polled_files_seq: Arc<Mutex<Option<u64>>>,
}

impl SystemClipboardPort {
    /// 使用真实操作系统剪贴板后端构造。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(ArboardClipboardBackend::new()))
    }

    /// 使用注入的自定义后端构造。
    pub fn with_backend(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self {
            backend,
            guard: Arc::new(Mutex::new(ClipboardLoopSuppressor::default())),
            last_polled_seq: Arc::new(Mutex::new(None)),
            last_polled_files_seq: Arc::new(Mutex::new(None)),
        }
    }

    /// 返回底层操作系统剪贴板单调变更序列号（非阻塞、零分配），供各会话独立维护游标。
    pub fn change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// 只读、无副作用地窥探底层系统剪贴板当前变更序列号（不修改 `last_polled_seq` 也不触碰防回环锁），
    /// 供 UI 线程在不与后台剪贴板轮询泵竞争游标的前提下判断剪贴板是否变化。
    pub fn peek_change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// 只读查询后台轮询泵最近一次记录的系统剪贴板变更序列号（无写副作用）。
    pub fn peek_last_polled_sequence(&self) -> Option<u64> {
        self.last_polled_seq.lock().ok().and_then(|last| *last)
    }

    /// 登记外部虚拟文件剪贴板写入（如 Windows `OleSetClipboard` 或 macOS `PasteboardPromise`）：
    /// 同时记录自有序号并推进文本与文件两条轮询游标，**绝不清空容量 32 的防回环历史指纹池**。
    pub fn note_external_clipboard_write(&self, seq: Option<u64>) {
        let effective = seq.or_else(|| self.backend.change_sequence());
        if let Some(s) = effective {
            record_virtual_clipboard_sequence(s);
            if let Ok(mut guard) = self.lock_guard() {
                guard.record_virtual_offer_sequence(s);
            }
        }
        self.mark_polled(effective);
        self.mark_files_polled(effective);
    }

    /// 非阻塞快检：自 `last_seen` 以来系统剪贴板是否变化；平台不支持序列号时返回 `None`。
    pub fn changed_since(&self, last_seen: Option<u64>) -> Option<bool> {
        clipboard_changed_since(self.backend.change_sequence(), last_seen)
    }

    /// 主控端 `Ctrl+V`/`Cmd+V` 前抢同步：序列号未变直接 `Ok(None)`；否则在 `budget`（推荐 80ms）内
    /// 执行一次非增量读取，超时即放弃返回 `Ok(None)`，由调用方立即放行按键，绝不卡顿输入。
    ///
    /// 设计原因：此处不得复用 `poll_changed()` 的本地去重状态。后台 250ms 轮询已经通过 `read()`
    /// 观察同一份新剪贴板时，增量去重会把抢同步误判为“未变化”而返回空；若后台任务随后才发送，
    /// 顺序会晚于按键，或在超时后被调用方误记为已同步。改用不消费共享序列号游标的完整读取，
    /// 既能在并发轮询下拿到当前内容，也不会因超时丢弃读取而污染后续轮询。
    pub async fn sync_before_paste(
        &self,
        last_seen: Option<u64>,
        budget: Duration,
    ) -> Result<Option<ClipboardPayload>, AppError> {
        if self.changed_since(last_seen) == Some(false) {
            return Ok(None);
        }
        let port = self.clone();
        let read = task::spawn_blocking(move || port.read_inner(false));
        match tokio::time::timeout(budget, read).await {
            Ok(joined) => joined
                .map_err(|err| {
                    AppError::from(InfraError::TaskJoin {
                        reason: format!("读取粘贴前剪贴板：{err}"),
                    })
                })?
                .map_err(AppError::from),
            Err(_elapsed) => Ok(None),
        }
    }

    /// 面向定时轮询的增量读取：序列号自上次轮询/写入以来未变化时 O(1) 返回 `Ok(None)`，
    /// 避免 250ms 周期反复唤醒 `spawn_blocking`、`arboard` 与 PNG 编解码。
    pub async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        if let Some(seq) = self.backend.change_sequence()
            && self
                .last_polled_seq
                .lock()
                .ok()
                .is_some_and(|last| *last == Some(seq))
        {
            return Ok(None);
        }
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(true))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("轮询剪贴板变化：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 读取剪贴板中的本地文件列表（独立序列号快路径 + 虚拟文件源标记跳过 + 隐私豁免 + 防回环 + 独立文件槽去重）。
    ///
    /// 设计原因：文件通道与文本/图像通道各自维护序列号游标与去重槽，同一轮询周期内交替调用
    /// `poll_changed_files()` / `poll_changed()` / `read()` 不会互相抹掉观测状态；序列号未变时不触碰系统剪贴板锁。
    /// 锁内重取序列并在读取后确认同代，防止并发倒退游标或读取中换代；无序列号时继续按内容去重。
    /// 读取失败（如其他进程暂时占用剪贴板）时不推进游标，保证下一拍自动重试。
    pub fn poll_changed_files(&self) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let mut cursor = self
            .last_polled_files_seq
            .lock()
            .ok()
            .and_then(|last| *last);
        let files = self.poll_changed_files_since(&mut cursor)?;
        if let Ok(mut last) = self.last_polled_files_seq.lock() {
            *last = cursor;
        }
        Ok(files)
    }

    /// 面向单消费者的文件列表增量读取：游标由调用方各自持有，Desktop 与 RemoteApp 并发轮询同一
    /// `SystemClipboardPort` 时不会互相吞掉 Explorer 文件复制。
    ///
    /// 设计约束：共享单一文件游标会让先到达的会话把序列号消费掉，另一个会话再也看不到本次复制，
    /// 而它们各自维护独立的虚拟剪贴板挂载，因此必须按消费者隔离游标。
    pub fn poll_changed_files_since(
        &self,
        cursor: &mut Option<u64>,
    ) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let cur_seq = self.backend.change_sequence();
        if let Some(seq) = cur_seq
            && *cursor == Some(seq)
        {
            return Ok(None);
        }
        let mut state = self.lock_guard()?;
        let cur_seq = self.backend.change_sequence();
        let previous_seq = *cursor;
        if cur_seq.is_some() && cur_seq == previous_seq {
            return Ok(None);
        }
        if self.backend.is_virtual_clipboard_origin()
            || cur_seq.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(cur_seq)
        {
            if self.backend.change_sequence() != cur_seq {
                return Ok(None);
            }
            state.on_non_payload_format();
            *cursor = cur_seq;
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            if self.backend.change_sequence() == cur_seq {
                *cursor = cur_seq;
            }
            return Ok(None);
        }
        let now = Instant::now();
        let files = self.backend.read_files_raw()?;
        if self.backend.is_privacy_marked()
            || self.backend.is_virtual_clipboard_origin()
            || self.backend.change_sequence() != cur_seq
        {
            return Ok(None);
        }
        *cursor = cur_seq;
        if files.is_empty() {
            state.on_file_list_absent();
            return Ok(None);
        }
        let digest = canonical_file_list_digest(&files)?;
        if cur_seq.is_some() && previous_seq.is_some() && cur_seq != previous_seq {
            state.on_file_list_absent();
        }
        // 有序列号且自本消费者游标以来确实换代 → 必须是新一代复制，不能被共享去重槽吞掉。
        let sequence_changed = cur_seq.is_some() && cur_seq != previous_seq;
        match state.evaluate_file_list_read_since(digest, sequence_changed, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(files)),
        }
    }

    /// 将远端同步到本地的剪贴板文件路径列表写入系统剪贴板，登记防回环指纹并推进文件轮询游标。
    pub fn write_files(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        let digest = canonical_file_list_digest(paths)?;
        let mut state = self.lock_guard()?;
        self.backend.write_files_raw(paths)?;
        state.record_remote_file_write(digest, Instant::now());
        self.mark_files_polled(self.backend.change_sequence());
        Ok(())
    }

    /// 返回当前生效的最近一次远端写入规范 `blake3` 摘要。
    pub fn last_suppressed_digest(&self) -> Result<Option<blake3::Hash>, InfraError> {
        Ok(self.lock_guard()?.last_suppressed_digest())
    }

    /// 获取防回环状态锁；中毒时显式报错而非静默恢复，避免在不一致状态下放行回环。
    fn lock_guard(&self) -> Result<MutexGuard<'_, ClipboardLoopSuppressor>, InfraError> {
        self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })
    }

    /// 记录本轮已消费的 OS 序列号游标。
    fn mark_polled(&self, seq: Option<u64>) {
        if let Some(seq) = seq
            && let Ok(mut last) = self.last_polled_seq.lock()
        {
            *last = Some(seq);
        }
    }

    /// 记录文件列表通道本轮已消费的 OS 序列号游标（与文本/图像游标互不干扰）。
    fn mark_files_polled(&self, seq: Option<u64>) {
        if let Some(seq) = seq
            && let Ok(mut last) = self.last_polled_files_seq.lock()
        {
            *last = Some(seq);
        }
    }

    /// 读取核心：序列号快路径 → 隐私探测 → 读取 → 再次隐私探测（夹逼竞态）→ 多指纹防回环判定。
    fn read_inner(&self, deduplicate_local: bool) -> Result<Option<ClipboardPayload>, InfraError> {
        let mut state = self.lock_guard()?;
        let seq_before = if deduplicate_local {
            let seq = self.backend.change_sequence();
            if let Some(current) = seq
                && self
                    .last_polled_seq
                    .lock()
                    .ok()
                    .is_some_and(|last| *last == Some(current))
            {
                return Ok(None);
            }
            seq
        } else {
            None
        };
        if self.backend.is_virtual_clipboard_origin()
            || seq_before.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(seq_before)
        {
            state.on_non_payload_format();
            self.mark_polled(seq_before);
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            self.mark_polled(seq_before);
            return Ok(None);
        }
        let now = Instant::now();
        let Some(raw_payload) = self.backend.read_raw()? else {
            if self.backend.has_non_empty_non_payload_format() {
                state.on_non_payload_format();
            } else {
                state.on_empty_read(now);
            }
            self.mark_polled(seq_before);
            return Ok(None);
        };
        // 读取与首次探测之间若密码管理器恰好写入机密内容，第二次探测兜底拦截，宁可丢一次也不外泄。
        if self.backend.is_virtual_clipboard_origin()
            || seq_before.is_some_and(is_own_virtual_clipboard_sequence)
            || state.is_virtual_offer_sequence(seq_before)
        {
            state.on_non_payload_format();
            self.mark_polled(seq_before);
            return Ok(None);
        }
        if self.backend.is_privacy_marked() {
            self.mark_polled(seq_before);
            return Ok(None);
        }
        let payload = normalize_clipboard_payload(raw_payload);
        let fingerprints = clipboard_fingerprints(&payload)?;
        self.mark_polled(seq_before);
        match state.evaluate_read_set(&fingerprints, deduplicate_local, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(payload)),
        }
    }

    /// 写入核心：先校验并计算多指纹（损坏 PNG 在写入前即被拦截），写入成功后登记环形池并推进序列号游标。
    fn write_inner(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let normalized = normalize_clipboard_payload(payload.clone());
        let fingerprints = clipboard_fingerprints(&normalized)?;
        let mut state = self.lock_guard()?;
        self.backend.write_raw(&normalized)?;
        state.record_remote_write_set(fingerprints, Instant::now());
        self.mark_polled(self.backend.change_sequence());
        Ok(())
    }

    /// 在指定写盘令牌栅栏下写入：真正触碰 OS 剪贴板前复核令牌，已退役会话的迟到阻塞写直接放弃。
    ///
    /// 返回 `false` 表示本次写入因会话已退役而跳过，调用方可据此区分「被取代」与写入失败。
    pub async fn write_fenced(
        &self,
        payload: &ClipboardPayload,
        token: u64,
    ) -> Result<bool, AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || {
            if !clipboard_write_token_is_active(token) {
                return Ok(false);
            }
            port.write_inner(&payload).map(|()| true)
        })
        .await
        .map_err(|err| {
            AppError::from(InfraError::TaskJoin {
                reason: format!("写入系统剪贴板：{err}"),
            })
        })?
        .map_err(AppError::from)
    }
}

#[async_trait::async_trait]
impl ClipboardPort for SystemClipboardPort {
    /// 非阻塞查询当前系统剪贴板变更序列号。
    fn change_sequence(&self) -> Option<u64> {
        self.backend.change_sequence()
    }

    /// 异步执行一次完整的防回环/隐私豁免系统剪贴板读取。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(false))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("读取系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 异步执行面向定时轮询的增量剪贴板读取。
    async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        Self::poll_changed(self).await
    }

    /// 异步将远端剪贴板载荷写入本地系统剪贴板并登记防回环多指纹池。
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || port.write_inner(&payload))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("写入系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 启用写盘令牌栅栏的写入：已退役会话的阻塞写不会覆盖新会话剪贴板。
    async fn write_fenced(&self, payload: &ClipboardPayload, token: u64) -> Result<bool, AppError> {
        Self::write_fenced(self, payload, token).await
    }
}
