//! Two-way virtual file clipboard directory tree enumeration (skipping symlinks + `1.5s` budget
//! against hangs + strict path sanitization) and authorization shelf.
//!
//! Design and constraints:
//! - both composition roots (`nndesk-desktop` and `nndesk-host`) share the same directory tree
//!   enumeration, path sanitization and clipboard shelf authorization logic;
//! - recursive traversal always uses `symlink_metadata` / `DirEntry::file_type` to skip symlinks
//!   and reparse points, preventing symlink escape reads;
//! - enumeration time is strictly bounded by `VIRTUAL_CLIP_ENUM_BUDGET` (`1.5s`); huge directories
//!   stop at expiry and never hang the clipboard polling thread;
//! - strict path sanitization rejects `..`, `.`, drive letter `:`, absolute roots and every Windows
//!   reserved device name.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

use nndesk_protocol::{
    ControlMessage, DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES, MAX_VIRTUAL_FILE_TREE_ENTRIES,
    PeerCapabilitiesExtInfo, VirtualClipboardTopItem, VirtualClipboardTreeEntry,
    negotiate_virtual_files_offer_for_peer,
};

use crate::error::AppError;
pub use crate::tools::virtual_clip_shelf::{MAX_VIRTUAL_CLIP_SHELF_SLOTS, VirtualClipboardShelf};

/// Default time budget for recursive clipboard directory tree enumeration (1.5 seconds), so copying
/// a huge project directory cannot hang clipboard polling.
pub const VIRTUAL_CLIP_ENUM_BUDGET: Duration = Duration::from_millis(1500);
/// Window cap for a single on-demand virtual file stream request (8 MiB).
pub const VIRTUAL_STREAM_WINDOW_BYTES: u64 = DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES;
/// Chunk size per frame of the virtual file stream (64 KiB), balancing smooth native progress bar
/// updates with low-latency Plane 3 slicing.
pub const VIRTUAL_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_TREE_RECURSION_DEPTH: usize = 96;
const MAX_SEGMENT_UTF16_UNITS: usize = 240;

const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "CLOCK$",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "COM\u{00b9}",
    "COM\u{00b2}",
    "COM\u{00b3}",
    "LPT\u{00b9}",
    "LPT\u{00b2}",
    "LPT\u{00b3}",
];

/// Snapshot of one local clipboard file/folder enumeration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtualClipboardTreeSnapshot {
    pub offer_id: u64,
    pub top_items: Vec<VirtualClipboardTopItem>,
    pub entries: Vec<VirtualClipboardTreeEntry>,
    pub total_file_count: Option<u32>,
    pub total_bytes: Option<u64>,
    pub skipped_symlinks: usize,
    pub budget_exhausted: bool,
}

impl VirtualClipboardTreeSnapshot {
    /// Produces a `ClipboardVirtualFilesOffer` per the peer's negotiated capabilities, or
    /// automatically downgrades to the legacy `RemoteFilesOffered`.
    pub fn to_control_message_for_peer(
        &self,
        peer_caps: &PeerCapabilitiesExtInfo,
        host_to_viewer: bool,
    ) -> Option<ControlMessage> {
        negotiate_virtual_files_offer_for_peer(
            peer_caps,
            host_to_viewer,
            self.offer_id,
            self.top_items.is_empty() && self.entries.is_empty(),
            self.top_items.clone(),
            self.entries.clone(),
            (self.total_file_count, self.total_bytes),
        )
    }
}

/// Strictly validates and normalizes a virtual clipboard relative path (rejecting `..`, `.`,
/// absolute roots, drive letter `:`, illegal characters and Windows reserved device names).
///
/// Design constraint: in-depth validation for inbound network directory trees and before writing to
/// disk; any path trying to escape or hitting a reserved device name returns `PermissionDenied`
/// directly.
pub fn sanitize_virtual_relative_path(raw: &str) -> Result<String, AppError> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.ends_with('/')
        || raw.ends_with('\\')
        || raw.contains('\0')
    {
        return Err(AppError::PermissionDenied(format!(
            "Virtual clipboard relative paths must not be empty or start/end with a path separator: {raw}"
        )));
    }

    let mut normalized_segments = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() {
            return Err(AppError::PermissionDenied(format!(
                "The virtual clipboard relative path contains an empty path segment: {raw}"
            )));
        }
        let trimmed = seg.trim_end_matches([' ', '.']).trim_start();
        if trimmed.is_empty() || seg == "." || seg == ".." || trimmed == "." || trimmed == ".." {
            return Err(AppError::PermissionDenied(format!(
                "The virtual clipboard relative path contains a relative parent segment: {raw}"
            )));
        }
        if seg.chars().any(|ch| {
            (ch as u32) < 0x20
                || ch == '\x7f'
                || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        }) {
            return Err(AppError::PermissionDenied(format!(
                "The virtual clipboard relative path contains a drive letter or cross-platform illegal characters: {raw}"
            )));
        }
        if is_windows_reserved_device_segment(trimmed) {
            return Err(AppError::PermissionDenied(format!(
                "The virtual clipboard relative path is a Windows reserved device name: {raw}"
            )));
        }
        if trimmed.encode_utf16().count() > MAX_SEGMENT_UTF16_UNITS {
            return Err(AppError::PermissionDenied(format!(
                "A virtual clipboard single-level name exceeds the UTF-16 safety limit: {raw}"
            )));
        }
        normalized_segments.push(trimmed.to_owned());
    }

    if normalized_segments.is_empty() {
        return Err(AppError::PermissionDenied(
            "The virtual clipboard relative path is empty".to_owned(),
        ));
    }
    Ok(normalized_segments.join("/"))
}

/// Returns whether a single-level file name (with or without extension) is a Windows reserved
/// device name.
pub fn is_windows_reserved_device_segment(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim();
    WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Converts a locally copied single-level file name into a safe name exportable across platforms;
/// illegal or reserved device names return `None` and are skipped.
fn export_safe_local_segment(raw: &str) -> Option<String> {
    if raw.is_empty() || raw == "." || raw == ".." || raw.contains('\0') {
        return None;
    }
    let replaced: String = raw
        .chars()
        .map(|ch| {
            if (ch as u32) < 0x20
                || ch == '\x7f'
                || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let cleaned = replaced.trim_end_matches([' ', '.']).trim_start();
    if cleaned.is_empty()
        || cleaned == "."
        || cleaned == ".."
        || is_windows_reserved_device_segment(cleaned)
    {
        return None;
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in cleaned.chars() {
        let len = ch.len_utf16();
        if units + len > MAX_SEGMENT_UTF16_UNITS {
            break;
        }
        out.push(ch);
        units += len;
    }
    let final_seg = out.trim_end_matches([' ', '.']).to_owned();
    (!final_seg.is_empty()
        && final_seg != "."
        && final_seg != ".."
        && !is_windows_reserved_device_segment(&final_seg))
    .then_some(final_seg)
}

/// Deduplicates exported segment names under the same parent (e.g. `a.txt` -> `a (1).txt`),
/// preventing overwrites from duplicate names or sanitization collisions.
fn deduplicate_segment(candidate: String, used_lower: &mut BTreeSet<String>) -> String {
    if used_lower.insert(candidate.to_lowercase()) {
        return candidate;
    }
    let (stem, ext) = match candidate.rfind('.') {
        Some(idx) if idx > 0 => (&candidate[..idx], &candidate[idx..]),
        _ => (candidate.as_str(), ""),
    };
    for n in 1..10_000usize {
        let next = format!("{stem} ({n}){ext}");
        if used_lower.insert(next.to_lowercase()) {
            return next;
        }
    }
    candidate
}

/// Recursively enumerates locally copied files and folders with the default `1.5s` time budget
/// (strictly skipping every symlink).
pub fn enumerate_virtual_clipboard_tree(
    offer_id: u64,
    roots: &[PathBuf],
) -> VirtualClipboardTreeSnapshot {
    enumerate_virtual_clipboard_tree_with_budget(offer_id, roots, VIRTUAL_CLIP_ENUM_BUDGET)
}

/// Recursively enumerates locally copied files and folders with a custom time budget.
pub fn enumerate_virtual_clipboard_tree_with_budget(
    offer_id: u64,
    roots: &[PathBuf],
    budget: Duration,
) -> VirtualClipboardTreeSnapshot {
    let started = Instant::now();
    enumerate_virtual_clipboard_tree_until(offer_id, roots, || started.elapsed() > budget)
}

/// Deterministic directory tree enumerator with an injectable deadline predicate, so unit tests can
/// precisely cover the timeout budget truncation branch without sleeping.
pub fn enumerate_virtual_clipboard_tree_until(
    offer_id: u64,
    roots: &[PathBuf],
    mut is_expired: impl FnMut() -> bool,
) -> VirtualClipboardTreeSnapshot {
    let mut snapshot = VirtualClipboardTreeSnapshot {
        offer_id,
        ..VirtualClipboardTreeSnapshot::default()
    };
    let mut accepted_roots = Vec::new();
    let mut used_top_names = BTreeSet::new();

    for root in roots {
        let Ok(meta) = fs::symlink_metadata(root) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            snapshot.skipped_symlinks += 1;
            continue;
        }
        if !meta.is_file() && !meta.is_dir() {
            continue;
        }
        let Some(raw_name) = root.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(safe_name) = export_safe_local_segment(raw_name) else {
            continue;
        };
        let unique_name = deduplicate_segment(safe_name, &mut used_top_names);
        snapshot.top_items.push(VirtualClipboardTopItem {
            name: unique_name.clone(),
            is_dir: meta.is_dir(),
        });
        accepted_roots.push((root.clone(), unique_name, meta));
    }

    let mut file_count = 0u32;
    let mut total_bytes = 0u64;

    for (path, rel_name, meta) in accepted_roots {
        if snapshot.budget_exhausted || snapshot.entries.len() >= MAX_VIRTUAL_FILE_TREE_ENTRIES {
            snapshot.budget_exhausted = true;
            break;
        }
        let mut stats = TreeWalkStats {
            snapshot: &mut snapshot,
            file_count: &mut file_count,
            total_bytes: &mut total_bytes,
        };
        walk_clipboard_node(&path, rel_name, &meta, 0, &mut stats, &mut is_expired);
    }

    if !snapshot.budget_exhausted {
        snapshot.total_file_count = Some(file_count);
        snapshot.total_bytes = Some(total_bytes);
    }
    snapshot
}

struct TreeWalkStats<'a> {
    snapshot: &'a mut VirtualClipboardTreeSnapshot,
    file_count: &'a mut u32,
    total_bytes: &'a mut u64,
}

/// Depth-first collection of a single file or folder node within a bounded time budget and maximum
/// recursion depth (strictly skipping symlinks).
fn walk_clipboard_node(
    path: &Path,
    rel_path: String,
    meta: &fs::Metadata,
    depth: usize,
    stats: &mut TreeWalkStats<'_>,
    is_expired: &mut impl FnMut() -> bool,
) {
    if is_expired() || stats.snapshot.entries.len() >= MAX_VIRTUAL_FILE_TREE_ENTRIES {
        stats.snapshot.budget_exhausted = true;
        return;
    }
    let modified_unix_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let is_dir = meta.is_dir();
    let size_bytes = if is_dir { 0 } else { meta.len() };
    stats.snapshot.entries.push(VirtualClipboardTreeEntry {
        relative_path: rel_path.clone(),
        remote_path: path.to_string_lossy().into_owned(),
        is_dir,
        size_bytes,
        modified_unix_secs,
    });

    if !is_dir || depth >= MAX_TREE_RECURSION_DEPTH {
        if !is_dir {
            *stats.file_count = stats.file_count.saturating_add(1);
            *stats.total_bytes = stats.total_bytes.saturating_add(size_bytes);
        }
        return;
    }

    let Ok(read_dir) = fs::read_dir(path) else {
        return;
    };
    let mut children = Vec::new();
    for entry_res in read_dir {
        if is_expired() {
            stats.snapshot.budget_exhausted = true;
            return;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            stats.snapshot.skipped_symlinks += 1;
            continue;
        }
        if !ft.is_dir() && !ft.is_file() {
            continue;
        }
        let child_path = entry.path();
        let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        if child_meta.file_type().is_symlink() {
            stats.snapshot.skipped_symlinks += 1;
            continue;
        }
        let Some(raw_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(safe_seg) = export_safe_local_segment(&raw_name) else {
            continue;
        };
        children.push((child_meta.is_dir(), safe_seg, child_path, child_meta));
    }

    children.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });

    let mut used_names = BTreeSet::new();
    for (_, safe_seg, child_path, child_meta) in children {
        if stats.snapshot.budget_exhausted
            || stats.snapshot.entries.len() >= MAX_VIRTUAL_FILE_TREE_ENTRIES
        {
            stats.snapshot.budget_exhausted = true;
            return;
        }
        let unique_seg = deduplicate_segment(safe_seg, &mut used_names);
        walk_clipboard_node(
            &child_path,
            format!("{rel_path}/{unique_seg}"),
            &child_meta,
            depth + 1,
            stats,
            is_expired,
        );
    }
}
