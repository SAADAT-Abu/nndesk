//! macOS `NSPasteboardItemDataProvider` 跨平台延迟落盘缓存状态机（同 `offer_id` 二次秒贴 + `changeCount` 防回环 + 撤回清理）。
//!
//! 设计约束：
//! - 首次触发访达粘贴（`Cmd+V`）时，将当前 `offer_id` 的目录树（含空文件夹与多级子文件）按 64 KiB 流式写入
//!   会话隔离暂存目录 `<stage_root>/offer-<offer_id>/`（先写 `.part` 再原子重命名）；
//! - 同一 `offer_id` 再次粘贴时，核验暂存顶层路径仍存活后 **0ms 直接命中缓存返回**，不重复消耗网络流量；
//! - 携带 `org.nspasteboard.TransientType` 与 `NNDeskVirtualClipboardOrigin` 双标记并登记自有 `changeCount`，
//!   既阻止第三方剪贴板历史工具提前触发下载，也彻底阻断本机轮询自回环；
//! - 会话断开或对端撤回供给时，幂等取消在途拉流并递归清理全部暂存目录。
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
};

use uuid::Uuid;

use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, SequentialVirtualFileStream, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualFileError, WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT,
    record_virtual_clipboard_sequence, sanitize_virtual_relative_descriptor_path,
};

/// macOS `NSPasteboardTypeFileURL` 标准 UTI（`public.file-url`）。
pub const MAC_PASTEBOARD_FILE_URL_UTI: &str = "public.file-url";
/// nspasteboard.org 瞬态类型标记：禁止第三方剪贴板管理器后台预读导致提前拉流。
pub const MAC_PASTEBOARD_TRANSIENT_UTI: &str = "org.nspasteboard.TransientType";
/// NNDesk 自有虚拟剪贴板来源标记类型。
pub const MAC_PASTEBOARD_ORIGIN_UTI: &str = WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT;

/// 单个待挂载至 macOS `NSPasteboard` 延迟承诺的目录树节点描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteboardPromiseTreeEntry {
    /// 相对于复制根的安全相对路径（`/` 分隔）。
    pub relative_path: String,
    /// `true` 表示文件夹（含空目录），`false` 表示普通文件。
    pub is_dir: bool,
    /// 普通文件声明大小；文件夹恒为 `0`。
    pub size_bytes: u64,
    /// 最近修改时间（Unix 纪元秒）。
    pub modified_unix_secs: Option<u64>,
    /// 对应 `VirtualFileChunkSource` 中的拉流索引（文件夹为 `None`）。
    pub source_file_index: Option<usize>,
}

struct CachedOfferState {
    offer_id: u64,
    top_names: Vec<String>,
    entries: Vec<PasteboardPromiseTreeEntry>,
    source: Arc<dyn VirtualFileChunkSource>,
    staged_top_paths: Option<Vec<PathBuf>>,
    offer_dir: PathBuf,
}

/// 跨平台可测的延迟文件承诺落盘缓存与 `changeCount` 自回环协调器。
pub struct PasteboardPromiseStageCache {
    stage_root: PathBuf,
    own_change_count: AtomicI64,
    cancelled: Arc<AtomicBool>,
    active: Mutex<Option<CachedOfferState>>,
}

impl PasteboardPromiseStageCache {
    /// 以会话专属暂存根目录构造延迟承诺缓存协调器。
    pub fn new(stage_root: PathBuf) -> Self {
        Self {
            stage_root,
            own_change_count: AtomicI64::new(-1),
            cancelled: Arc::new(AtomicBool::new(false)),
            active: Mutex::new(None),
        }
    }

    /// 返回每个 `NSPasteboardItem` 必须声明的粘贴板类型三元组（延迟提供 `public.file-url` + 瞬态豁免 + 自有来源标记）。
    pub fn declared_pasteboard_types() -> [&'static str; 3] {
        [
            MAC_PASTEBOARD_FILE_URL_UTI,
            MAC_PASTEBOARD_TRANSIENT_UTI,
            MAC_PASTEBOARD_ORIGIN_UTI,
        ]
    }

    /// 记录本机向 `NSPasteboard` 挂载承诺后返回的 `changeCount`，并同步写入全局虚拟剪贴板防回环序列号表。
    pub fn record_own_change_count(&self, change_count: i64) {
        self.own_change_count.store(change_count, Ordering::Release);
        if change_count > 0 {
            record_virtual_clipboard_sequence(change_count as u64);
        }
    }

    /// 返回当前记录的自有 `NSPasteboard.changeCount`（未挂载时为 `-1`）。
    pub fn own_change_count(&self) -> i64 {
        self.own_change_count.load(Ordering::Acquire)
    }

    /// 判断给定 `NSPasteboard.changeCount` 是否由本协调器自身挂载产生（用于阻止轮询自回环与提前拉流）。
    pub fn should_suppress_change_count(&self, observed_change_count: i64) -> bool {
        let own = self.own_change_count.load(Ordering::Acquire);
        own >= 0 && own == observed_change_count
    }

    /// 注册新一轮远端虚拟文件目录树供给（若 `offer_id` 变化则自动清理上一批暂存文件）。
    pub fn install_offer(
        &self,
        offer_id: u64,
        top_names: Vec<String>,
        entries: Vec<PasteboardPromiseTreeEntry>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<usize, VirtualFileError> {
        let mut clean_tops = Vec::with_capacity(top_names.len());
        for name in top_names {
            let safe = sanitize_virtual_relative_descriptor_path(&name, '/')?;
            if safe.contains('/') {
                return Err(VirtualFileError::InvalidFileName {
                    raw: name,
                    reason: "Top-level promise entry names cannot contain path separators"
                        .to_owned(),
                });
            }
            clean_tops.push(safe);
        }

        let mut clean_entries = Vec::with_capacity(entries.len());
        for mut item in entries {
            item.relative_path =
                sanitize_virtual_relative_descriptor_path(&item.relative_path, '/')?;
            clean_entries.push(item);
        }

        self.cancelled.store(false, Ordering::Release);
        let mut guard = self.active.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = guard.take()
            && prev.offer_id != offer_id
        {
            let _ = fs::remove_dir_all(&prev.offer_dir);
        }
        let offer_dir = self.stage_root.join(format!("offer-{offer_id}"));
        let count = clean_tops.len();
        *guard = Some(CachedOfferState {
            offer_id,
            top_names: clean_tops,
            entries: clean_entries,
            source,
            staged_top_paths: None,
            offer_dir,
        });
        Ok(count)
    }

    /// 按需兑现指定 `offer_id` 的完整顶层路径列表：若同 `offer_id` 已落盘且文件仍在，0ms 直接返回缓存实现二次秒贴。
    pub fn fulfill_offer(&self, offer_id: u64) -> Result<Vec<PathBuf>, VirtualFileError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(VirtualFileError::Cancelled { file_index: 0 });
        }

        let mut guard = self.active.lock().unwrap_or_else(|p| p.into_inner());
        let state = guard
            .as_mut()
            .ok_or_else(|| VirtualFileError::Disconnected {
                file_index: 0,
                reason: "There is no active remote clipboard file promise".to_owned(),
            })?;
        if state.offer_id != offer_id {
            return Err(VirtualFileError::Disconnected {
                file_index: 0,
                reason: format!(
                    "The remote clipboard offer was updated (requested {offer_id}, current {})",
                    state.offer_id
                ),
            });
        }

        if let Some(ref cached) = state.staged_top_paths
            && !cached.is_empty()
            && cached.iter().all(|p| fs::symlink_metadata(p).is_ok())
        {
            return Ok(cached.clone());
        }

        if state.offer_dir.exists() {
            let _ = fs::remove_dir_all(&state.offer_dir);
        }
        fs::create_dir_all(&state.offer_dir).map_err(|err| VirtualFileError::LocalIo {
            context: "create_mac_promise_stage_dir",
            reason: err.to_string(),
        })?;

        for entry in &state.entries {
            if self.cancelled.load(Ordering::Acquire) {
                let _ = fs::remove_dir_all(&state.offer_dir);
                return Err(VirtualFileError::Cancelled {
                    file_index: entry.source_file_index.unwrap_or(0),
                });
            }
            let target_path = join_relative_under(&state.offer_dir, &entry.relative_path)?;
            if entry.is_dir {
                fs::create_dir_all(&target_path).map_err(|err| VirtualFileError::LocalIo {
                    context: "create_mac_promise_subdir",
                    reason: err.to_string(),
                })?;
                continue;
            }
            let file_index = entry
                .source_file_index
                .ok_or(VirtualFileError::InvalidFileIndex {
                    file_index: 0,
                    total_files: state.entries.len(),
                })?;
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent).map_err(|err| VirtualFileError::LocalIo {
                    context: "create_mac_promise_parent",
                    reason: err.to_string(),
                })?;
            }
            if let Err(err) = stream_entry_to_target(
                &target_path,
                file_index,
                entry.size_bytes,
                entry.modified_unix_secs,
                Arc::clone(&state.source),
                &self.cancelled,
            ) {
                let _ = fs::remove_dir_all(&state.offer_dir);
                return Err(err);
            }
        }

        let top_paths: Vec<PathBuf> = state
            .top_names
            .iter()
            .map(|name| state.offer_dir.join(name))
            .collect();
        state.staged_top_paths = Some(top_paths.clone());
        Ok(top_paths)
    }

    /// 撤回当前虚拟文件承诺（取消在途拉流并删除该批次暂存文件）。
    pub fn withdraw_current(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.own_change_count.store(-1, Ordering::Release);
        let prev = self.active.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(st) = prev {
            for entry in &st.entries {
                if let Some(idx) = entry.source_file_index {
                    st.source.cancel(idx);
                }
            }
            let _ = fs::remove_dir_all(&st.offer_dir);
        }
    }

    /// 会话结束时彻底撤回承诺并递归清理整个会话暂存根目录。
    pub fn cleanup_session_all(&self) {
        self.withdraw_current();
        let _ = fs::remove_dir_all(&self.stage_root);
    }
}

impl Drop for PasteboardPromiseStageCache {
    /// 缓存协调器析构时自动撤回承诺并递归清理会话暂存目录。
    fn drop(&mut self) {
        self.cleanup_session_all();
    }
}

/// 将净化后的 `/` 分隔相对路径安全拼接在 `base` 暂存目录下，二次拦截任何越界成分。
fn join_relative_under(base: &Path, clean_rel: &str) -> Result<PathBuf, VirtualFileError> {
    let mut out = base.to_path_buf();
    for seg in clean_rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(VirtualFileError::InvalidFileName {
                raw: clean_rel.to_owned(),
                reason: "Staging refused an illegal relative segment".to_owned(),
            });
        }
        out.push(seg);
    }
    if !out.starts_with(base) {
        return Err(VirtualFileError::InvalidFileName {
            raw: clean_rel.to_owned(),
            reason: "The staging path escapes the root directory".to_owned(),
        });
    }
    Ok(out)
}

/// 将单个远端文件按 64 KiB 分块流式写入同目录 `.part` 临时文件，校验完整后原子重命名为目标路径。
fn stream_entry_to_target(
    final_path: &Path,
    file_index: usize,
    size_bytes: u64,
    modified_unix_secs: Option<u64>,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: &AtomicBool,
) -> Result<(), VirtualFileError> {
    let parent = final_path.parent().ok_or(VirtualFileError::LocalIo {
        context: "mac_promise_target_parent",
        reason: "Missing parent directory".to_owned(),
    })?;
    let leaf = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.bin");
    let mut desc = VirtualFileDescriptor::new(leaf, size_bytes)?;
    if let Some(ts) = modified_unix_secs {
        desc = desc.with_modified_unix_secs(ts);
    }
    let mut stream = SequentialVirtualFileStream::new(file_index, desc, source);
    let part_path = parent.join(format!(".nndesk-pb-{}.part", Uuid::new_v4().simple()));
    let mut part_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|err| VirtualFileError::LocalIo {
            context: "open_mac_promise_part",
            reason: err.to_string(),
        })?;

    let mut buf = vec![0u8; DEFAULT_VIRTUAL_FILE_CHUNK_BYTES];
    let write_res = (|| -> Result<(), VirtualFileError> {
        loop {
            if cancel_flag.load(Ordering::Acquire) {
                stream.cancel();
                return Err(VirtualFileError::Cancelled { file_index });
            }
            let n = stream.read_into(&mut buf)?;
            if n == 0 {
                break;
            }
            part_file
                .write_all(&buf[..n])
                .map_err(|err| VirtualFileError::LocalIo {
                    context: "write_mac_promise_part",
                    reason: err.to_string(),
                })?;
        }
        part_file.flush().map_err(|err| VirtualFileError::LocalIo {
            context: "flush_mac_promise_part",
            reason: err.to_string(),
        })?;
        Ok(())
    })();

    drop(part_file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&part_path, final_path) {
        let _ = fs::remove_file(&part_path);
        return Err(VirtualFileError::LocalIo {
            context: "rename_mac_promise_part",
            reason: err.to_string(),
        });
    }
    Ok(())
}
