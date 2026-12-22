//! Sender-side local virtual file clipboard authorization shelf (`VirtualClipboardShelf`).
//!
//! Design and constraints:
//! - keeps directory tree snapshots from the last `MAX_VIRTUAL_CLIP_SHELF_SLOTS` (4) copies, so a
//!   new copy while pasting a large file does not interrupt the previous stream,
//!   while strictly limiting the peer to pulling only ordinary file paths this machine explicitly
//!   offered;
//! - when the peer issues a `StreamRangeRequest`, `symlink_metadata` reverifies non-symlink and
//!   regular file identity before opening the source file, preventing TOCTOU symlink swaps from
//!   escalating access.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{
    error::AppError,
    tools::virtual_clip_tree::{
        VIRTUAL_CLIP_ENUM_BUDGET, VirtualClipboardTreeSnapshot,
        enumerate_virtual_clipboard_tree_with_budget,
    },
};

/// Cap on history batches kept by the local clipboard shelf (the last 4 copies, so copying again
/// while pasting does not interrupt the previous stream).
pub const MAX_VIRTUAL_CLIP_SHELF_SLOTS: usize = 4;

/// Sender-side local virtual clipboard authorization shelf: records the last 4 copy snapshots, so
/// the peer cannot forge unoffered paths to read local files.
pub struct VirtualClipboardShelf {
    next_offer_id: AtomicU64,
    snapshots: StdMutex<VecDeque<(Vec<PathBuf>, VirtualClipboardTreeSnapshot)>>,
}

impl Default for VirtualClipboardShelf {
    /// Builds a virtual clipboard authorization shelf with the default monotonically increasing
    /// `offer_id`.
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClipboardShelf {
    /// Creates a virtual clipboard shelf with a monotonically increasing `offer_id`.
    pub fn new() -> Self {
        Self {
            next_offer_id: AtomicU64::new(1),
            snapshots: StdMutex::new(VecDeque::with_capacity(MAX_VIRTUAL_CLIP_SHELF_SLOTS)),
        }
    }

    /// Enumerates and registers a batch of locally copied paths with the default `1.5s` time
    /// budget, returning a directory tree snapshot that can be broadcast.
    pub fn offer_paths(&self, paths: &[PathBuf]) -> VirtualClipboardTreeSnapshot {
        self.offer_paths_with_budget(paths, VIRTUAL_CLIP_ENUM_BUDGET)
    }

    /// Enumerates and registers locally copied paths with the given time budget.
    pub fn offer_paths_with_budget(
        &self,
        paths: &[PathBuf],
        budget: Duration,
    ) -> VirtualClipboardTreeSnapshot {
        let offer_id = self.next_offer_id.fetch_add(1, Ordering::Relaxed);
        let snapshot = enumerate_virtual_clipboard_tree_with_budget(offer_id, paths, budget);
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        guard.push_back((paths.to_vec(), snapshot.clone()));
        while guard.len() > MAX_VIRTUAL_CLIP_SHELF_SLOTS {
            guard.pop_front();
        }
        snapshot
    }

    /// Clears the local shelf and returns a new withdrawal `offer_id` (used to send the `withdrawn
    /// = true` control message).
    pub fn clear_and_withdraw(&self) -> u64 {
        self.snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.next_offer_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Validates that the `remote_path` the peer asks to stream really is an offered regular file,
    /// and reverifies it is not a symlink right before opening (preventing TOCTOU swaps).
    pub fn authorize_stream_source(
        &self,
        requested_remote_path: &str,
    ) -> Result<PathBuf, AppError> {
        let trimmed = requested_remote_path.trim();
        if trimmed.is_empty() {
            return Err(AppError::PermissionDenied(
                "The virtual clipboard pull request path cannot be empty".to_owned(),
            ));
        }
        let matched = {
            let guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().rev().find_map(|(_, snap)| {
                snap.entries
                    .iter()
                    .find(|e| !e.is_dir && e.remote_path == trimmed)
                    .map(|e| PathBuf::from(&e.remote_path))
            })
        }
        .ok_or_else(|| {
            AppError::PermissionDenied(format!(
                "The requested file is not within the currently offered clipboard scope: {trimmed}"
            ))
        })?;

        let meta = fs::symlink_metadata(&matched).map_err(|err| {
            AppError::NotFound(format!(
                "Cannot access the offered clipboard source file {trimmed}: {err}"
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(AppError::PermissionDenied(format!(
                "Refusing to pull a symlink or non-regular file: {trimmed}"
            )));
        }
        Ok(matched)
    }
}
