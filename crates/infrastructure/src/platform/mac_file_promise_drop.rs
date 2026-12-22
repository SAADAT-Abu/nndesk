//! macOS file promise (`NSFilePromiseProvider`) peer on-demand streaming write bridge module.
//!
//! Design architecture:
//! - cross-platform core: `write_promised_file` / `write_promised_file_to_path` pull the stream
//!   through `SequentialVirtualFileStream`
//!   in 64 KiB loops into a hidden `.part` temp file in the same directory, renaming it atomically
//!   to the final file once fully written;
//!   any cancellation, timeout, broken link, length anomaly or local I/O failure automatically
//!   deletes the leftover `.part` after closing the handle and notifies the upstream `cancel`;
//! - upper AppKit integration point: `MacFilePromiseSession` provides, for the
//!   `NSFilePromiseProviderDelegate` methods
//!   `-filePromiseProvider:fileNameForType:` and
//!   `-filePromiseProvider:writePromiseToURL:completionHandler:`,
//!   a thread-safe bridge session and UTI derivation without extra crate dependencies;
//! - `#[cfg(target_os = "macos")]` only depends on the system `libobjc` for `NSFilePromiseProvider`
//!   runtime probing.
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use uuid::Uuid;

use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, SequentialVirtualFileStream, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualFileError, sanitize_virtual_file_name,
    validate_virtual_file_descriptors,
};

/// Structured result report after a single file promise finishes its streaming write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromisedFileWriteReport {
    /// Final target file path after the atomic rename.
    pub final_path: PathBuf,
    /// Total bytes actually written and verified (always equal to the `size` the descriptor
    /// declares).
    pub bytes_written: u64,
    /// Number of 64 KiB chunk writes performed during the streaming write.
    pub chunk_count: usize,
}

/// Spec of a single virtual file promise for macOS `NSFilePromiseProvider`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacFilePromiseSpec {
    /// 0-based file index within the current batch, passed back to
    /// `MacFilePromiseSession::fulfill_*`.
    pub file_index: usize,
    /// Safe single-level file name after path traversal sanitization.
    pub file_name: String,
    /// Uniform Type Identifier (UTI) used by `NSFilePromiseProvider(fileType:delegate:)`.
    pub uti: &'static str,
    /// Exact file size (bytes) declared by the metadata.
    pub size: u64,
}

/// Derives the macOS Uniform Type Identifier (UTI) from the virtual file's MIME hint or extension,
/// falling back to `public.data`.
pub fn infer_macos_uti(descriptor: &VirtualFileDescriptor) -> &'static str {
    if let Some(mime) = descriptor.mime_type.as_deref() {
        let lower = mime.trim().to_ascii_lowercase();
        if let Some(uti) = uti_from_mime(&lower) {
            return uti;
        }
    }

    if let Some(ext) = Path::new(&descriptor.name)
        .extension()
        .and_then(|e| e.to_str())
    {
        let lower = ext.to_ascii_lowercase();
        if let Some(uti) = uti_from_extension(&lower) {
            return uti;
        }
    }

    "public.data"
}

/// Validates and builds the list of macOS `NSFilePromiseProvider` promise specs for a batch of
/// virtual files.
pub fn build_mac_file_promise_specs(
    files: &[VirtualFileDescriptor],
) -> Result<Vec<MacFilePromiseSpec>, VirtualFileError> {
    let validated = validate_virtual_file_descriptors(files)?;
    Ok(validated
        .into_iter()
        .enumerate()
        .map(|(file_index, desc)| {
            let uti = infer_macos_uti(&desc);
            MacFilePromiseSpec {
                file_index,
                file_name: desc.name,
                uti,
                size: desc.size,
            }
        })
        .collect())
}

/// Streams a remote virtual file in 64 KiB chunks into a hidden `.part` file under `dest_dir` and
/// renames it atomically to the target file name.
///
/// Constraints and safety guarantees:
/// - runs `sanitize_virtual_file_name` on `descriptor.name` again against path traversal, defending
///   in depth against structs that bypass the constructor;
/// - on a mid-way error or cancellation it closes the file and deletes the leftover `.part`
///   automatically, sending `cancel(file_index)` to `source` through the state machine;
/// - the `.part` and target files are in the same directory `dest_dir`, so `fs::rename` stays on
///   the same file system for an atomic write.
pub fn write_promised_file(
    dest_dir: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    write_promised_file_with_cancel(dest_dir, file_index, descriptor, source, None)
}

/// Same as `write_promised_file`, additionally supporting an external cancel signal (such as a
/// macOS `NSOperation` cancel or session disconnect).
pub fn write_promised_file_with_cancel(
    dest_dir: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let safe_name = sanitize_virtual_file_name(&descriptor.name)?;
    ensure_existing_dir(dest_dir)?;

    let final_path = dest_dir.join(&safe_name);
    if final_path.parent() != Some(dest_dir) {
        return Err(VirtualFileError::InvalidFileName {
            raw: descriptor.name.clone(),
            reason: "The joined target path escapes the output directory".to_string(),
        });
    }

    let safe_descriptor = VirtualFileDescriptor {
        name: safe_name,
        size: descriptor.size,
        modified_unix_secs: descriptor.modified_unix_secs,
        mime_type: descriptor.mime_type.clone(),
    };
    stream_to_part_and_rename(
        dest_dir,
        &final_path,
        file_index,
        safe_descriptor,
        source,
        cancel_flag,
    )
}

/// Streams directly to the target file path Finder / AppKit `writePromiseToURL` specifies
/// (same-directory `.part` -> atomic `rename`).
///
/// Constraint: `dest_path` must carry a legal parent directory and legal final file name, and the
/// parent directory must exist.
pub fn write_promised_file_to_path(
    dest_path: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let parent_dir = dest_path
        .parent()
        .ok_or_else(|| VirtualFileError::LocalIo {
            context: "validate_promise_dest_parent",
            reason: format!(
                "The target path has no parent directory: {}",
                dest_path.display()
            ),
        })?;
    ensure_existing_dir(parent_dir)?;

    let file_name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| VirtualFileError::InvalidFileName {
            raw: dest_path.display().to_string(),
            reason: "The target file path has no valid UTF-8 file name".to_string(),
        })?;
    let safe_name = sanitize_virtual_file_name(file_name)?;
    let safe_descriptor = VirtualFileDescriptor {
        name: safe_name,
        size: descriptor.size,
        modified_unix_secs: descriptor.modified_unix_secs,
        mime_type: descriptor.mime_type.clone(),
    };

    stream_to_part_and_rename(
        parent_dir,
        dest_path,
        file_index,
        safe_descriptor,
        source,
        cancel_flag,
    )
}

/// Stateful bridge session for macOS `NSFilePromiseProviderDelegate`.
///
/// Typical integration order for the upper layer (GPUI / AppKit window delegate):
/// 1. build `MacFilePromiseSession::new(files, source)`;
/// 2. iterate `session.specs()`, creating an `NSFilePromiseProvider` from each item's `uti` and
///    `file_name` and binding `file_index`;
/// 3. when `writePromiseToURL` runs on an `NSOperationQueue` background thread, call
///    `session.fulfill_to_url(file_index, url_path)`;
/// 4. if the user cancels the drag or the remote session breaks, call `session.cancel_all()` to
///    stop the in-progress 64 KiB write loop immediately and clean up `.part`.
pub struct MacFilePromiseSession {
    files: Vec<VirtualFileDescriptor>,
    specs: Vec<MacFilePromiseSpec>,
    source: Arc<dyn VirtualFileChunkSource>,
    cancelled: Arc<AtomicBool>,
}

impl MacFilePromiseSession {
    /// Validates the file list and creates a new macOS file promise session.
    pub fn new(
        files: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Self, VirtualFileError> {
        let validated = validate_virtual_file_descriptors(&files)?;
        let specs = build_mac_file_promise_specs(&validated)?;
        Ok(Self {
            files: validated,
            specs,
            source,
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns the promise spec (index, sanitized file name, UTI and size) of each virtual file in
    /// the current session.
    pub fn specs(&self) -> &[MacFilePromiseSpec] {
        &self.specs
    }

    /// Returns the shared cancel flag, so the upper layer can link it with `NSOperation` or the
    /// window lifecycle.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Cancels every virtual file promise of the current session and idempotently tells the
    /// upstream data source to stop pulling the stream.
    pub fn cancel_all(&self) {
        self.cancelled.store(true, Ordering::Release);
        for idx in 0..self.files.len() {
            self.source.cancel(idx);
        }
    }

    /// Streams the virtual file at the given index into the directory `dest_dir` (for paste
    /// directories or test environments).
    pub fn fulfill_into_dir(
        &self,
        file_index: usize,
        dest_dir: &Path,
    ) -> Result<PromisedFileWriteReport, VirtualFileError> {
        let descriptor = self.descriptor_at(file_index)?;
        write_promised_file_with_cancel(
            dest_dir,
            file_index,
            descriptor,
            Arc::clone(&self.source),
            Some(self.cancelled.as_ref()),
        )
    }

    /// Streams the virtual file at the given index to the target file URL path Finder passes (the
    /// `writePromiseToURL` callback entry).
    pub fn fulfill_to_url(
        &self,
        file_index: usize,
        dest_path: &Path,
    ) -> Result<PromisedFileWriteReport, VirtualFileError> {
        let descriptor = self.descriptor_at(file_index)?;
        write_promised_file_to_path(
            dest_path,
            file_index,
            descriptor,
            Arc::clone(&self.source),
            Some(self.cancelled.as_ref()),
        )
    }

    /// Looks up the virtual file descriptor by index, returning `InvalidFileIndex` when out of
    /// bounds.
    fn descriptor_at(&self, file_index: usize) -> Result<&VirtualFileDescriptor, VirtualFileError> {
        self.files
            .get(file_index)
            .ok_or(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files: self.files.len(),
            })
    }
}

/// Probes whether the AppKit `NSFilePromiseProvider` class is available in the current macOS
/// runtime (always `true` on macOS 10.12+).
#[cfg(target_os = "macos")]
pub fn is_ns_file_promise_provider_available() -> bool {
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *const c_void;
    }

    let class_name: &CStr = c"NSFilePromiseProvider";
    // SAFETY: `class_name` is a legal static NUL-terminated C string, and `objc_getClass` only
    // queries the class registry read-only.
    let cls = unsafe { objc_getClass(class_name.as_ptr()) };
    !cls.is_null()
}

/// RAII guard for cleaning up leftover `.part` files: unless explicitly `disarm`ed, it always tries
/// to delete the unfinished temp file on drop.
struct PartFileCleanupGuard {
    path: Option<PathBuf>,
}

impl PartFileCleanupGuard {
    /// Registers the path of a newly created `.part` temp file.
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Disarms the guard after the atomic rename succeeds, keeping the final target file.
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for PartFileCleanupGuard {
    /// If the write is cancelled, fails or the rename fails, silently cleans up the leftover
    /// `.part` file so the user's directory is not polluted.
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Checks the write target directory exists and is a real directory.
fn ensure_existing_dir(dir: &Path) -> Result<(), VirtualFileError> {
    let meta = fs::metadata(dir).map_err(|err| VirtualFileError::LocalIo {
        context: "stat_promise_dest_dir",
        reason: format!(
            "Cannot access the target directory {}: {err}",
            dir.display()
        ),
    })?;
    if !meta.is_dir() {
        return Err(VirtualFileError::LocalIo {
            context: "validate_promise_dest_dir",
            reason: format!("The target path is not a directory: {}", dir.display()),
        });
    }
    Ok(())
}

/// Core executor of 64 KiB streaming writes to `.part` -> closing the handle -> atomic `rename`.
fn stream_to_part_and_rename(
    parent_dir: &Path,
    final_path: &Path,
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let mut stream = SequentialVirtualFileStream::new(file_index, descriptor, source);

    if is_cancelled(cancel_flag) {
        stream.cancel();
        return Err(VirtualFileError::Cancelled { file_index });
    }

    let part_name = format!(".nndesk-promise-{}.part", Uuid::new_v4().simple());
    let part_path = parent_dir.join(part_name);

    let mut cleanup = PartFileCleanupGuard::new(part_path.clone());
    let mut part_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|err| VirtualFileError::LocalIo {
            context: "create_promise_part_file",
            reason: format!(
                "Failed to create the temporary file {}: {err}",
                part_path.display()
            ),
        })?;

    let mut buf = vec![0u8; DEFAULT_VIRTUAL_FILE_CHUNK_BYTES];
    let mut bytes_written = 0u64;
    let mut chunk_count = 0usize;

    loop {
        if is_cancelled(cancel_flag) {
            stream.cancel();
            drop(part_file);
            return Err(VirtualFileError::Cancelled { file_index });
        }

        let read_len = match stream.read_into(&mut buf) {
            Ok(n) => n,
            Err(err) => {
                drop(part_file);
                return Err(err);
            }
        };

        if read_len == 0 {
            break;
        }

        if let Err(err) = part_file.write_all(&buf[..read_len]) {
            stream.cancel();
            drop(part_file);
            return Err(VirtualFileError::LocalIo {
                context: "write_promise_part_chunk",
                reason: format!("Failed to write a temporary file chunk: {err}"),
            });
        }
        bytes_written = bytes_written.saturating_add(read_len as u64);
        chunk_count = chunk_count.saturating_add(1);
    }

    if let Err(err) = part_file.flush() {
        drop(part_file);
        return Err(VirtualFileError::LocalIo {
            context: "flush_promise_part_file",
            reason: format!("Failed to flush the temporary file buffer: {err}"),
        });
    }

    // The `.part` handle must be closed before renaming, keeping Windows cross-platform tests
    // consistent with file system semantics.
    drop(part_file);

    if is_cancelled(cancel_flag) {
        return Err(VirtualFileError::Cancelled { file_index });
    }

    fs::rename(&part_path, final_path).map_err(|err| VirtualFileError::LocalIo {
        context: "rename_promise_part_file",
        reason: format!(
            "Failed to atomically rename the temporary file {} to {}: {err}",
            part_path.display(),
            final_path.display()
        ),
    })?;
    cleanup.disarm();

    Ok(PromisedFileWriteReport {
        final_path: final_path.to_path_buf(),
        bytes_written,
        chunk_count,
    })
}

/// Checks whether the optional external atomic cancel flag is set.
fn is_cancelled(cancel_flag: Option<&AtomicBool>) -> bool {
    cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Maps common MIME types to standard macOS UTIs.
fn uti_from_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("public.png"),
        "image/jpeg" | "image/jpg" => Some("public.jpeg"),
        "image/gif" => Some("com.compuserve.gif"),
        "image/webp" => Some("org.webmproject.webp"),
        "application/pdf" => Some("com.adobe.pdf"),
        "text/plain" => Some("public.plain-text"),
        "text/markdown" => Some("net.daringfireball.markdown"),
        "application/json" => Some("public.json"),
        "application/zip" => Some("public.zip-archive"),
        "video/mp4" => Some("public.mpeg-4"),
        "audio/mpeg" => Some("public.mp3"),
        _ => None,
    }
}

/// Maps common file extensions to standard macOS UTIs.
fn uti_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("public.png"),
        "jpg" | "jpeg" => Some("public.jpeg"),
        "gif" => Some("com.compuserve.gif"),
        "webp" => Some("org.webmproject.webp"),
        "pdf" => Some("com.adobe.pdf"),
        "txt" | "log" => Some("public.plain-text"),
        "md" | "markdown" => Some("net.daringfireball.markdown"),
        "json" => Some("public.json"),
        "zip" => Some("public.zip-archive"),
        "mp4" => Some("public.mpeg-4"),
        "mp3" => Some("public.mp3"),
        _ => None,
    }
}
