//! 桌面端 macOS `NSPasteboardItemDataProvider` 延迟虚拟文件剪贴板挂载辅助模块（`viewer_virtual_files_sta` 子模块）。
//!
//! 设计约束：
//! - 封装进程级 `MacPasteboardPromiseManager`，将 `VirtualFileDescriptor` 树安全转换为 `MacPasteboardTreeEntry`；
//! - 挂载成功后回调 `SystemClipboardPort::note_external_clipboard_write` 推进防回环 `changeCount` 游标；
//! - 会话断开或对端撤回供给时调用 `shutdown_and_cleanup` 幂等清理粘贴板与暂存目录。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

#[cfg(target_os = "macos")]
use nndesk_infrastructure::{
    MacPasteboardPromiseManager, MacPasteboardTreeEntry,
    platform::virtual_file_source::{VirtualFileChunkSource, VirtualFileDescriptor},
};
#[cfg(target_os = "macos")]
use tracing::warn;

#[cfg(target_os = "macos")]
use super::ClipboardPlacedSeqHook;

#[cfg(target_os = "macos")]
static MAC_MANAGER: OnceLock<MacPasteboardPromiseManager> = OnceLock::new();
#[cfg(target_os = "macos")]
static ACTIVE_MAC_OWNER: OnceLock<Mutex<Option<u64>>> = OnceLock::new();
#[cfg(target_os = "macos")]
static NEXT_MAC_OFFER_ID: AtomicU64 = AtomicU64::new(1);

/// 访问当前持有 macOS 延迟承诺粘贴板所有权的会话令牌槽位。
#[cfg(target_os = "macos")]
fn active_owner_slot() -> &'static Mutex<Option<u64>> {
    ACTIVE_MAC_OWNER.get_or_init(|| Mutex::new(None))
}

/// 获取进程级 macOS `NSPasteboard` 延迟虚拟文件承诺管理器。
#[cfg(target_os = "macos")]
fn manager() -> &'static MacPasteboardPromiseManager {
    MAC_MANAGER.get_or_init(|| {
        let root = std::env::temp_dir()
            .join("nndesk-vclip-stage")
            .join(format!("desktop-{}", std::process::id()));
        MacPasteboardPromiseManager::new(root)
    })
}

/// 仅当当前 macOS 粘贴板延迟承诺仍归属 `owner_token` 时才撤回并清理暂存目录，杜绝跨会话误清。
#[cfg(target_os = "macos")]
pub(super) fn clear_mac_clipboard_for_owner(owner_token: u64) {
    let mut owner_guard = active_owner_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if *owner_guard != Some(owner_token) {
        return;
    }
    *owner_guard = None;
    drop(owner_guard);
    if let Some(mgr) = MAC_MANAGER.get() {
        mgr.shutdown_and_cleanup();
    }
}

/// 将描述符与窗口流源以 `owner_token` 归属挂载为 macOS `NSPasteboardItemDataProvider` 延迟承诺并回写防回环序列号。
#[cfg(target_os = "macos")]
pub(super) fn submit_to_mac_clipboard_for_owner(
    owner_token: u64,
    descriptors: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    on_placed: ClipboardPlacedSeqHook,
) {
    let mut top_names = Vec::new();
    let mut entries = Vec::with_capacity(descriptors.len());
    for (idx, desc) in descriptors.iter().enumerate() {
        let rel = desc.name.replace('\\', "/");
        if let Some(top) = rel.split('/').next().filter(|s| !s.is_empty())
            && !top_names.iter().any(|existing: &String| existing == top)
        {
            top_names.push(top.to_owned());
        }
        entries.push(MacPasteboardTreeEntry {
            relative_path: rel,
            is_dir: desc.is_directory(),
            size_bytes: desc.size,
            modified_unix_secs: desc.modified_unix_secs,
            source_file_index: (!desc.is_directory()).then_some(idx),
        });
    }
    let offer_id = NEXT_MAC_OFFER_ID.fetch_add(1, Ordering::Relaxed);
    match manager().offer_virtual_tree(offer_id, top_names, entries, source) {
        Ok(seq) => {
            *active_owner_slot()
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(owner_token);
            on_placed(seq);
        }
        Err(err) => {
            warn!("Failed to mount the macOS NSPasteboard deferred virtual file promise: {err}")
        }
    }
}
