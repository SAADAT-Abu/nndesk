//! macOS Finder `NSPasteboardItemDataProvider` deferred virtual file promise manager and local file
//! clipboard reader.
//!
//! Design architecture:
//! - the cross-platform cache and anti-loopback core is implemented by
//!   `virtual_file_source::promise_cache::PasteboardPromiseStageCache`
//!   (instant second paste from the same `offer_id` cache, the `org.nspasteboard.TransientType`
//!   transient exemption, `changeCount` self-loopback suppression, and recursive cleanup at session
//!   end);
//! - under `#[cfg(target_os = "macos")]` it drives `NNDeskPasteboardPromiseProvider` in
//!   `mac_pasteboard_promise.m` through the C ABI
//!   to register deferred `public.file-url` promises with `NSPasteboard.generalPasteboard`,
//!   releasing them safely on withdrawal/drop;
//! - on non-macOS platforms the full type signatures stay usable, and non-pure-state operations
//!   honestly return `InfraError::Unsupported`.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub use crate::platform::virtual_file_source::promise_cache::{
    MAC_PASTEBOARD_FILE_URL_UTI, MAC_PASTEBOARD_ORIGIN_UTI, MAC_PASTEBOARD_TRANSIENT_UTI,
    PasteboardPromiseStageCache, PasteboardPromiseTreeEntry as MacPasteboardTreeEntry,
};
use crate::{error::InfraError, platform::virtual_file_source::VirtualFileChunkSource};

/// macOS `NSPasteboard` deferred virtual file promise session manager (thread-safe `Send + Sync`,
/// reused symmetrically by the controller and the host).
pub struct MacPasteboardPromiseManager {
    cache: Arc<PasteboardPromiseStageCache>,
    provider_raw: Mutex<usize>,
}

impl MacPasteboardPromiseManager {
    /// Builds the deferred pasteboard promise manager with the given session staging root
    /// directory.
    pub fn new(stage_root: PathBuf) -> Self {
        Self {
            cache: Arc::new(PasteboardPromiseStageCache::new(stage_root)),
            provider_raw: Mutex::new(0),
        }
    }

    /// Returns a reference to the underlying cross-platform staging cache coordinator, for
    /// diagnostics and unit test verification.
    pub fn stage_cache(&self) -> &Arc<PasteboardPromiseStageCache> {
        &self.cache
    }

    /// Returns whether the given `NSPasteboard.changeCount` was produced by this manager's own
    /// mount (for polling anti-loopback).
    pub fn should_suppress_change_count(&self, change_count: i64) -> bool {
        self.cache.should_suppress_change_count(change_count)
    }

    /// Mounts a new round of deferred promises for remote virtual files/directory trees on the
    /// macOS system pasteboard, returning the system clipboard sequence number after mounting.
    pub fn offer_virtual_tree(
        &self,
        offer_id: u64,
        top_names: Vec<String>,
        entries: Vec<MacPasteboardTreeEntry>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Option<u64>, InfraError> {
        self.withdraw();
        let top_count = self
            .cache
            .install_offer(offer_id, top_names, entries, source)?;
        if top_count == 0 {
            return Ok(None);
        }

        #[cfg(target_os = "macos")]
        {
            let ctx_ptr = Arc::into_raw(Arc::clone(&self.cache)) as *mut std::ffi::c_void;
            let mut new_cc: i64 = -1;
            // SAFETY: `ctx_ptr` comes from `Arc::into_raw`, with ownership handed to the
            // Objective-C provider and reclaimed exactly once through `release_cache_ctx` in its
            // `dealloc`.
            let handle = unsafe {
                ffi::nndesk_mac_pb_promise_mount(
                    offer_id,
                    top_count,
                    ctx_ptr,
                    ffi::resolve_item_path_cb,
                    ffi::release_cache_ctx,
                    &mut new_cc,
                )
            };
            if handle.is_null() {
                self.cache.withdraw_current();
                return Err(InfraError::Clipboard {
                    reason: "Failed to attach the macOS NSPasteboard deferred file promise"
                        .to_owned(),
                });
            }
            self.cache.record_own_change_count(new_cc);
            *self.provider_raw.lock().unwrap_or_else(|p| p.into_inner()) = handle as usize;
            Ok((new_cc > 0).then_some(new_cc as u64))
        }

        #[cfg(not(target_os = "macos"))]
        {
            Err(InfraError::Unsupported {
                feature: "mac_pasteboard_promise",
                reason: "Only macOS supports attaching NSPasteboardItemDataProvider to the system pasteboard".to_owned(),
            })
        }
    }

    /// Withdraws the currently mounted deferred file promise (clearing it if the pasteboard has not
    /// been overwritten by a new user copy) and cleans up that batch's staged files.
    pub fn withdraw(&self) {
        let prev_handle = {
            let mut guard = self.provider_raw.lock().unwrap_or_else(|p| p.into_inner());
            let raw = *guard;
            *guard = 0;
            raw
        };
        let expected_cc = self.cache.own_change_count();
        self.cache.withdraw_current();

        #[cfg(target_os = "macos")]
        if prev_handle != 0 {
            // SAFETY: `prev_handle` is returned by `nndesk_mac_pb_promise_mount`, and the mutex
            // guarantees it is consumed exactly once.
            let cleared_cc = unsafe {
                ffi::nndesk_mac_pb_promise_withdraw(
                    prev_handle as *mut std::ffi::c_void,
                    expected_cc,
                )
            };
            if cleared_cc > 0 {
                crate::platform::virtual_file_source::record_virtual_clipboard_sequence(
                    cleared_cc as u64,
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (prev_handle, expected_cc);
        }
    }

    /// Withdraws the system pasteboard promise and recursively cleans every staging directory when
    /// the session closes.
    pub fn shutdown_and_cleanup(&self) {
        self.withdraw();
        self.cache.cleanup_session_all();
    }
}

impl Drop for MacPasteboardPromiseManager {
    /// Automatically withdraws the system pasteboard deferred promise and recursively cleans the
    /// session staging directory on drop.
    fn drop(&mut self) {
        self.shutdown_and_cleanup();
    }
}

/// Reads the list of real file paths the user copied locally in macOS `NSPasteboard` (automatically
/// skipping local deferred promises and `TransientType`).
pub fn read_mac_pasteboard_local_files(skip_own_change_count: i64) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; 64 * 1024];
        // SAFETY: `buf` provides contiguous writable memory with an exact length cap.
        let len = unsafe {
            ffi::nndesk_mac_pb_read_local_file_paths(
                skip_own_change_count,
                buf.as_mut_ptr().cast::<std::ffi::c_char>(),
                buf.len(),
            )
        };
        if len == 0 || len >= buf.len() {
            return Vec::new();
        }
        let Ok(joined) = std::str::from_utf8(&buf[..len]) else {
            return Vec::new();
        };
        joined
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(PathBuf::from)
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = skip_own_change_count;
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::{
        ffi::{c_char, c_void},
        ptr,
        sync::Arc,
    };

    use super::PasteboardPromiseStageCache;

    pub(super) type ResolveCb =
        unsafe extern "C" fn(*const c_void, u64, usize, *mut c_char, usize) -> bool;
    pub(super) type ReleaseCtxCb = unsafe extern "C" fn(*mut c_void);

    unsafe extern "C" {
        /// Mounts a deferred virtual file promise on macOS `NSPasteboard.generalPasteboard`,
        /// returning the retained handle and the new `changeCount`.
        pub(super) fn nndesk_mac_pb_promise_mount(
            offer_id: u64,
            top_item_count: usize,
            rust_ctx: *mut c_void,
            resolve_fn: ResolveCb,
            release_ctx_fn: ReleaseCtxCb,
            out_change_count: *mut i64,
        ) -> *mut c_void;

        /// Withdraws and releases the previously mounted Objective-C data provider, clearing the
        /// pasteboard when `changeCount` is unchanged.
        pub(super) fn nndesk_mac_pb_promise_withdraw(
            provider_handle: *mut c_void,
            expected_change_count: i64,
        ) -> i64;

        /// Reads the list of real local file paths in the host pasteboard (skipping when a local
        /// promise or `TransientType` is hit).
        pub(super) fn nndesk_mac_pb_read_local_file_paths(
            skip_own_change_count: i64,
            out_buf: *mut c_char,
            out_cap: usize,
        ) -> usize;
    }

    /// Called back from Objective-C `provideDataForType:` on a background thread to fulfill the
    /// `item_index`th top-level promise path.
    pub(super) unsafe extern "C" fn resolve_item_path_cb(
        rust_ctx: *const c_void,
        offer_id: u64,
        item_index: usize,
        out_utf8_path: *mut c_char,
        out_cap: usize,
    ) -> bool {
        if rust_ctx.is_null() || out_utf8_path.is_null() || out_cap < 2 {
            return false;
        }
        let result = std::panic::catch_unwind(|| {
            // SAFETY: `rust_ctx` always points to a valid `PasteboardPromiseStageCache` while the
            // provider is alive.
            let cache = unsafe { &*(rust_ctx.cast::<PasteboardPromiseStageCache>()) };
            let paths = cache.fulfill_offer(offer_id).ok()?;
            let target = paths.get(item_index)?;
            let utf8 = target.to_str()?.as_bytes();
            if utf8.len() + 1 > out_cap {
                return None;
            }
            // SAFETY: `utf8.len() + 1 <= out_cap` has been checked, writing the UTF-8 path and the
            // trailing NUL.
            unsafe {
                ptr::copy_nonoverlapping(utf8.as_ptr(), out_utf8_path.cast::<u8>(), utf8.len());
                ptr::write(out_utf8_path.add(utf8.len()), 0);
            }
            Some(())
        });
        matches!(result, Ok(Some(())))
    }

    /// Lets Objective-C `dealloc` reclaim the `Arc<PasteboardPromiseStageCache>` reference exactly
    /// once.
    pub(super) unsafe extern "C" fn release_cache_ctx(rust_ctx: *mut c_void) {
        if !rust_ctx.is_null() {
            // SAFETY: strictly paired 1:1 with `Arc::into_raw`.
            unsafe {
                drop(Arc::from_raw(
                    rust_ctx.cast::<PasteboardPromiseStageCache>(),
                ));
            }
        }
    }
}
