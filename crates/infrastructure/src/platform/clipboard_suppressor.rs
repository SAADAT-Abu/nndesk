//! 剪贴板四重防回环状态机：容量 `32` 环形多指纹池 + 像素感知哈希 + 1000ms 空读保护窗 + 本地未变去重。
//!
//! 设计要点（吸收 OpenUU `ClipboardSyncManager` 的 `recentHashes` 与 `computeCanonicalImagePixelHash`）：
//! - **多指纹**：文本只有一个规范 BLAKE3；图片同时携带「解码后 RGBA 规范摘要」「原始编码字节摘要」与
//!   「`64×64` 预乘 sRGB RGBA 每通道 `& 0xF8` 像素感知哈希」，任意一枚命中即判定为回环；
//! - **环形池**：最近 `32` 次远端写入全部留档（带 TTL），A→B→C→A 多机中继或延迟重编码回弹都能被吸收；
//! - **感知哈希限时生效**：像素感知哈希只在远端写入后 `CLIPBOARD_PERCEPTUAL_MATCH_WINDOW` 内参与匹配，
//!   首次感知命中会把重编码后的精确摘要「学习」进同一条记录，之后靠精确摘要持续抑制；
//!   这样既免疫 macOS ColorSync / Win GDI+ / Snipaste 的重编码乒乓，又不会把用户稍后截取的「相似新图」误吞。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use image::{RgbaImage, imageops::FilterType as ResizeFilter};
use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::clipboard_codec::{canonical_clipboard_digest, decode_png_to_rgba},
};

/// 剪贴板远端写入后的默认回环抑制保护窗口（毫秒）。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS: u64 = 1_000;
/// 剪贴板远端写入后的默认回环抑制保护时长（1000ms）。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW: Duration =
    Duration::from_millis(CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS);
/// 环形多指纹池容量（最近 32 次远端写入）。
pub const CLIPBOARD_FINGERPRINT_POOL_CAPACITY: usize = 32;
/// 环形池历史条目的精确摘要有效期：超过后即便内容相同也视为用户主动重新复制。
pub const CLIPBOARD_FINGERPRINT_HISTORY_TTL: Duration = Duration::from_secs(60);
/// 像素感知哈希参与匹配的时间窗口：系统/截图工具重编码通常发生在写入后数百毫秒内。
pub const CLIPBOARD_PERCEPTUAL_MATCH_WINDOW: Duration = Duration::from_secs(3);
/// 像素感知哈希缩略边长（`64×64`）。
pub const PERCEPTUAL_HASH_SIDE: u32 = 64;
/// 像素感知哈希每通道掩码：保留高 5 位、抹除低 3 位（±7/255）色彩管理与重采样误差。
pub const PERCEPTUAL_CHANNEL_MASK: u8 = 0xF8;

const PERCEPTUAL_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:perceptual64:v1:";
const RAW_BYTES_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:raw-png:v1:";

/// 剪贴板读取防回环状态机判定结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardReadDecision {
    SuppressRemoteEcho,
    SuppressUnchangedLocal,
    Emit,
}

/// 一次剪贴板内容的多重指纹集合。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClipboardFingerprintSet {
    /// 精确摘要：首项为规范内容摘要（文本归一化 / 图片解码 RGBA），其后可附原始编码字节摘要。
    pub exact: Vec<blake3::Hash>,
    /// 图片专属像素感知哈希；文本为 `None`。
    pub perceptual: Option<blake3::Hash>,
}

impl ClipboardFingerprintSet {
    /// 由单枚规范摘要构造（兼容旧版单指纹调用方与文件列表摘要）。
    pub fn from_digest(digest: blake3::Hash) -> Self {
        Self {
            exact: vec![digest],
            perceptual: None,
        }
    }

    /// 返回首枚规范摘要，供 `last_suppressed_digest` 等兼容接口展示。
    pub fn primary(&self) -> Option<blake3::Hash> {
        self.exact.first().copied()
    }

    /// 判断两组指纹的精确摘要是否存在交集。
    fn exact_intersects(&self, other: &Self) -> bool {
        self.exact.iter().any(|hash| other.exact.contains(hash))
    }

    /// 判断两组指纹的像素感知哈希是否相同（任一方缺失即不相同）。
    fn perceptual_matches(&self, other: &Self) -> bool {
        matches!((self.perceptual, other.perceptual), (Some(a), Some(b)) if a == b)
    }

    /// 把另一组的精确摘要并入本组（去重），用于学习重编码后的新字节指纹；上限 8 枚防无界增长。
    fn absorb_exact(&mut self, other: &Self) {
        for hash in &other.exact {
            if self.exact.len() >= 8 {
                break;
            }
            if !self.exact.contains(hash) {
                self.exact.push(*hash);
            }
        }
    }
}

/// 计算剪贴板载荷的多重指纹：文本仅规范摘要；图片一次解码同时得出 RGBA 规范摘要、原始字节摘要与像素感知哈希。
pub fn clipboard_fingerprints(
    payload: &ClipboardPayload,
) -> Result<ClipboardFingerprintSet, InfraError> {
    match payload {
        ClipboardPayload::Text(_) => Ok(ClipboardFingerprintSet::from_digest(
            canonical_clipboard_digest(payload)?,
        )),
        ClipboardPayload::ImagePng(png) => {
            let (width, height, rgba) = decode_png_to_rgba(png)?;
            let canonical = canonical_rgba_digest(width, height, &rgba);
            let mut raw = blake3::Hasher::new();
            raw.update(RAW_BYTES_DIGEST_DOMAIN);
            raw.update(png);
            Ok(ClipboardFingerprintSet {
                exact: vec![canonical, raw.finalize()],
                perceptual: Some(perceptual_image_hash(width, height, &rgba)?),
            })
        }
    }
}

/// 与 `canonical_clipboard_digest` 完全一致的 RGBA 规范摘要，复用已解码像素避免二次解码。
fn canonical_rgba_digest(width: u32, height: u32, rgba: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk:clipboard:rgba:v1:");
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(rgba);
    hasher.finalize()
}

/// 计算 `64×64` 预乘 sRGB RGBA 每通道 `& 0xF8` 的像素感知哈希（附原始宽高）。
///
/// 取舍：先预乘 alpha 使全透明像素归零（GDI+ 会清零透明像素颜色、macOS 则保留），
/// 再以三角滤波缩略并掩掉低 3 位，令 PNG↔TIFF↔DIB 往返与色彩管理的 ±7/255 误差得到同一摘要；
/// 原始宽高一并入摘要，避免不同尺寸的纯色图互相误判。
pub fn perceptual_image_hash(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<blake3::Hash, InfraError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| InfraError::Clipboard {
            reason: "感知哈希图像尺寸计算溢出".to_owned(),
        })?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(InfraError::Clipboard {
            reason: format!(
                "感知哈希 RGBA 缓冲区非法：{width}x{height} 期望 {expected} 字节，实际 {} 字节",
                rgba.len()
            ),
        });
    }
    let mut premultiplied = rgba.to_vec();
    let (chunks, _) = premultiplied.as_chunks_mut::<4>();
    for px in chunks {
        let alpha = u16::from(px[3]);
        for channel in &mut px[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
    let image =
        RgbaImage::from_raw(width, height, premultiplied).ok_or_else(|| InfraError::Clipboard {
            reason: "构造感知哈希 RGBA 图像矩阵失败".to_owned(),
        })?;
    let thumb = image::imageops::resize(
        &image,
        PERCEPTUAL_HASH_SIDE,
        PERCEPTUAL_HASH_SIDE,
        ResizeFilter::Triangle,
    );
    let mut masked = thumb.into_raw();
    for byte in &mut masked {
        *byte &= PERCEPTUAL_CHANNEL_MASK;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(PERCEPTUAL_DIGEST_DOMAIN);
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(&masked);
    Ok(hasher.finalize())
}

#[derive(Clone, Debug)]
struct RemoteWriteRecord {
    fingerprints: ClipboardFingerprintSet,
    written_at: Instant,
}

impl RemoteWriteRecord {
    /// 判断读取指纹是否为本条远端写入的回环：精确摘要在 TTL 内（或作为当前生效条目）命中，
    /// 或像素感知哈希在感知窗口内命中；感知命中时学习新精确摘要。
    fn matches_and_learn(
        &mut self,
        read: &ClipboardFingerprintSet,
        now: Instant,
        ignore_ttl: bool,
    ) -> bool {
        let age = now.saturating_duration_since(self.written_at);
        if (ignore_ttl || age < CLIPBOARD_FINGERPRINT_HISTORY_TTL)
            && self.fingerprints.exact_intersects(read)
        {
            return true;
        }
        if age < CLIPBOARD_PERCEPTUAL_MATCH_WINDOW && self.fingerprints.perceptual_matches(read) {
            self.fingerprints.absorb_exact(read);
            return true;
        }
        false
    }
}

/// 纯逻辑剪贴板回环抑制状态机（容量 `32` 环形多指纹池 + 最近 `16` 次虚拟文件挂载序列号环）。
#[derive(Clone, Debug)]
pub struct ClipboardLoopSuppressor {
    suppression_window: Duration,
    /// 当前生效（armed）的最近一次远端写入：在本地出现不同内容前无限期抑制。
    armed: Option<RemoteWriteRecord>,
    /// 最近 32 次远端写入的历史环形池（含当前生效条目的副本）。
    history: VecDeque<RemoteWriteRecord>,
    /// 最近 16 次本机挂载远端虚拟文件剪贴板产生的系统序列号，杜绝双向文件轮询回环。
    virtual_offer_sequences: VecDeque<u64>,
    /// 文本/图像通道的本地上次观测值（可被非载荷格式清空）。
    last_observed_local: Option<ClipboardFingerprintSet>,
    /// 文件列表通道的本地上次观测摘要：与文本/图像槽物理隔离，
    /// 本地复制 `CF_HDROP` 时文本读取触发的 `on_non_payload_format()` 绝不会清空它，根治每拍无限重发风暴。
    last_observed_local_files: Option<blake3::Hash>,
}

impl Default for ClipboardLoopSuppressor {
    /// 以默认 `1000ms` 空读保护窗口构造四重防回环状态机。
    fn default() -> Self {
        Self::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW)
    }
}

impl ClipboardLoopSuppressor {
    /// 以指定空读保护窗口构造防回环状态机。
    pub fn new(suppression_window: Duration) -> Self {
        Self {
            suppression_window,
            armed: None,
            history: VecDeque::with_capacity(CLIPBOARD_FINGERPRINT_POOL_CAPACITY),
            virtual_offer_sequences: VecDeque::with_capacity(16),
            last_observed_local: None,
            last_observed_local_files: None,
        }
    }

    /// 登记一次本机挂载或撤回远端虚拟文件剪贴板后的系统序列号（保留最近 16 条，严防 C↔H 乒乓风暴）。
    pub fn record_virtual_offer_sequence(&mut self, seq: u64) {
        if seq == 0 {
            return;
        }
        if self.virtual_offer_sequences.len() >= 16 {
            let _ = self.virtual_offer_sequences.pop_front();
        }
        if !self.virtual_offer_sequences.contains(&seq) {
            self.virtual_offer_sequences.push_back(seq);
        }
    }

    /// 判断当前系统剪贴板序列号是否由本机自身的虚拟文件供给挂载产生。
    pub fn is_virtual_offer_sequence(&self, seq: Option<u64>) -> bool {
        seq.is_some_and(|s| s != 0 && self.virtual_offer_sequences.contains(&s))
    }

    /// 登记一次成功的远端文件列表写入：压入防回环池并同步标记文件通道本地观测值。
    pub fn record_remote_file_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.record_remote_write(digest, now);
        self.last_observed_local_files = Some(digest);
    }

    /// 登记一次成功的远端剪贴板写入单指纹（兼容旧接口，文件列表等无感知哈希场景使用）。
    pub fn record_remote_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.record_remote_write_set(ClipboardFingerprintSet::from_digest(digest), now);
    }

    /// 登记一次成功的远端剪贴板写入多指纹：设为当前生效条目并压入环形池，满 32 条淘汰最旧。
    pub fn record_remote_write_set(&mut self, fingerprints: ClipboardFingerprintSet, now: Instant) {
        let record = RemoteWriteRecord {
            fingerprints: fingerprints.clone(),
            written_at: now,
        };
        if self.history.len() >= CLIPBOARD_FINGERPRINT_POOL_CAPACITY {
            let _ = self.history.pop_front();
        }
        self.history.push_back(record.clone());
        self.armed = Some(record);
        self.last_observed_local = Some(fingerprints);
    }

    /// 判断给定时刻 `now` 是否仍处于最近一次远端写入后的空读保护窗口内。
    pub fn is_within_suppression_window(&self, now: Instant) -> bool {
        self.armed.as_ref().is_some_and(|record| {
            now.saturating_duration_since(record.written_at) < self.suppression_window
        })
    }

    /// 返回当前生效的远端写入规范指纹。
    pub fn last_suppressed_digest(&self) -> Option<blake3::Hash> {
        self.armed
            .as_ref()
            .and_then(|record| record.fingerprints.primary())
    }

    /// 返回环形池当前留档条数（诊断与测试用）。
    pub fn fingerprint_pool_len(&self) -> usize {
        self.history.len()
    }

    /// 处理空剪贴板读取：保护窗口内保留全部状态抗 X11/Wayland 瞬时空读抖动；
    /// 窗口外视为剪贴板被真实清空，清除生效条目、环形池与本地去重，之后任何内容都是用户新动作。
    pub fn on_empty_read(&mut self, now: Instant) {
        if self.is_within_suppression_window(now) {
            return;
        }
        self.armed = None;
        self.history.clear();
        self.last_observed_local = None;
        self.last_observed_local_files = None;
    }

    /// 处理非文本/非图像自定义格式（如 `OleSetClipboard` 挂载虚拟文件、`CF_HDROP` 或 Excel/图形应用私有格式）：
    /// 仅清除文本/图像通道的本地上次观测值，**严格保留文件列表观测槽、容量 32 的远端防回环历史指纹池与当前抑制态**。
    pub fn on_non_payload_format(&mut self) {
        self.last_observed_local = None;
    }

    /// 剪贴板已不含文件列表时清空文件通道观测槽，使用户之后重新复制同一批文件仍作为新动作上报。
    pub fn on_file_list_absent(&mut self) {
        self.last_observed_local_files = None;
    }

    /// 评估一次读取到的本地文件列表规范摘要：先匹配远端回环，再与独立的文件通道观测槽去重。
    pub fn evaluate_file_list_read(
        &mut self,
        digest: blake3::Hash,
        now: Instant,
    ) -> ClipboardReadDecision {
        self.evaluate_file_list_read_since(digest, false, now)
    }

    /// 带序列号语义的文件列表评估：`sequence_changed == true` 表示 OS 已确认消费者没见过的新一代剪贴板，
    /// 此时必须放行（仍拦远端回环），否则第二个消费者（Desktop / RemoteApp）会因共享的文件去重槽
    /// 被第一个消费者消费而永远错过同一次 Explorer 复制。
    pub fn evaluate_file_list_read_since(
        &mut self,
        digest: blake3::Hash,
        sequence_changed: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if self.matches_remote_echo(&ClipboardFingerprintSet::from_digest(digest), now) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }
        self.armed = None;
        if !sequence_changed && self.last_observed_local_files == Some(digest) {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local_files = Some(digest);
        ClipboardReadDecision::Emit
    }

    /// 判断读取结果是否命中当前生效条目（精确不限时）或环形池任一条目（精确 TTL / 感知限窗）。
    fn matches_remote_echo(&mut self, read: &ClipboardFingerprintSet, now: Instant) -> bool {
        if let Some(armed) = self.armed.as_mut()
            && armed.matches_and_learn(read, now, true)
        {
            return true;
        }
        self.history
            .iter_mut()
            .rev()
            .any(|record| record.matches_and_learn(read, now, false))
    }

    /// 评估一次读取到的单枚规范指纹（兼容旧接口）。
    pub fn evaluate_read(
        &mut self,
        digest: blake3::Hash,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        self.evaluate_read_set(
            &ClipboardFingerprintSet::from_digest(digest),
            deduplicate_local,
            now,
        )
    }

    /// 评估一次读取到的多指纹应被抑制还是放行：
    /// 1. 命中当前生效条目（精确摘要不限时 / 感知哈希限窗）→ 回环；
    /// 2. 命中环形池任一条目（精确摘要 TTL 内 / 感知哈希限窗）→ 回环；
    /// 3. 否则视为本地新内容：解除生效条目；若开启本地去重且与上次观测相同 → 未变化；
    /// 4. 其余放行并记为最新本地观测。
    pub fn evaluate_read_set(
        &mut self,
        read: &ClipboardFingerprintSet,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if read.exact.is_empty() && read.perceptual.is_none() {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        if self.matches_remote_echo(read, now) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }
        self.armed = None;
        if deduplicate_local
            && self
                .last_observed_local
                .as_ref()
                .is_some_and(|last| last.exact_intersects(read))
        {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local = Some(read.clone());
        ClipboardReadDecision::Emit
    }
}
