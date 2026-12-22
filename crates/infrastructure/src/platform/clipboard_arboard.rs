//! OS clipboard backend implementation based on a persistent single-thread `arboard` and the system
//! file list (`CF_HDROP`).
//!
//! @author kongweiguang

use std::{borrow::Cow, path::PathBuf, time::Duration};

use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::{
        clipboard_codec::{
            MAX_CLIPBOARD_PAYLOAD_BYTES, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, decode_png_to_rgba,
            encode_rgba_to_png_fitting_budget,
        },
        clipboard_files::{
            ClipboardBackend, SingleThreadClipboardDriver, read_system_clipboard_files,
            write_system_clipboard_files,
        },
        clipboard_privacy::{
            system_clipboard_change_sequence, system_clipboard_has_any_format,
            system_clipboard_privacy_marked,
        },
        clipboard_worker::PersistentClipboardWorkerBackend,
        win_virtual_file_drop::system_clipboard_has_virtual_origin_marker,
    },
};

struct ArboardSingleThreadDriver {
    clipboard: arboard::Clipboard,
}

/// On Windows, when other apps (Office, browsers, clipboard managers) briefly hold the clipboard it
/// returns
/// `ClipboardOccupied` (`ERROR_ACCESS_DENIED` from `OpenClipboard`); bounded backoff retries run on
/// the dedicated clipboard thread,
/// so one failed lock grab does not drop the user's copied content, without blocking the
/// controller/control threads.
fn retry_clipboard_occupied<T>(
    mut operation: impl FnMut() -> Result<T, arboard::Error>,
) -> Result<T, arboard::Error> {
    let mut retries = 0_u32;
    loop {
        match operation() {
            Err(arboard::Error::ClipboardOccupied) if retries < 4 => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(5 * u64::from(retries)));
            }
            result => return result,
        }
    }
}

impl ArboardSingleThreadDriver {
    /// Creates the single `arboard` instance after attaching to the active input desktop.
    fn open() -> Result<Self, InfraError> {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        let clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("Failed to initialize the system clipboard: {err}"),
        })?;
        Ok(Self { clipboard })
    }

    /// After the Windows desktop switches between `Winlogon` and `Default`, reattaches the current
    /// clipboard thread to the latest active desktop and rebuilds the handle.
    fn sync_desktop_and_reopen(&mut self) -> bool {
        if !crate::platform::win_session::sync_current_thread_to_active_input_desktop() {
            return false;
        }
        if let Ok(reopened) = arboard::Clipboard::new() {
            self.clipboard = reopened;
            true
        } else {
            false
        }
    }

    /// Reads text first, then an image, adaptively compressed into the single frame budget.
    fn read_once(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        match retry_clipboard_occupied(|| self.clipboard.get_text()) {
            Ok(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: format!(
                            "Clipboard text exceeds the limit ({} > {MAX_CLIPBOARD_PAYLOAD_BYTES} bytes)",
                            text.len()
                        ),
                    });
                }
                return Ok(Some(ClipboardPayload::Text(text)));
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(err) => {
                return Err(InfraError::Clipboard {
                    reason: format!("Failed to read the system clipboard text: {err}"),
                });
            }
        }

        match retry_clipboard_occupied(|| self.clipboard.get_image()) {
            Ok(image_data) => {
                let width = u32::try_from(image_data.width).map_err(|_| InfraError::Clipboard {
                    reason: "Clipboard image width exceeds the u32 range".to_owned(),
                })?;
                let height =
                    u32::try_from(image_data.height).map_err(|_| InfraError::Clipboard {
                        reason: "Clipboard image height exceeds the u32 range".to_owned(),
                    })?;
                let png = encode_rgba_to_png_fitting_budget(
                    width,
                    height,
                    image_data.bytes.as_ref(),
                    SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
                )?;
                Ok(Some(ClipboardPayload::ImagePng(png)))
            }
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(err) => Err(InfraError::Clipboard {
                reason: format!("Failed to read the system clipboard image: {err}"),
            }),
        }
    }

    /// Writes text or a decoded RGBA image.
    fn write_once(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        match payload {
            ClipboardPayload::Text(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: "The clipboard text to write exceeds the size limit".to_owned(),
                    });
                }
                retry_clipboard_occupied(|| self.clipboard.set_text(text.as_str())).map_err(|err| {
                    InfraError::Clipboard {
                        reason: format!("Failed to write the system clipboard text: {err}"),
                    }
                })
            }
            ClipboardPayload::ImagePng(png) => {
                let (width, height, rgba) = decode_png_to_rgba(png)?;
                retry_clipboard_occupied(|| {
                    let image_data = arboard::ImageData {
                        width: width as usize,
                        height: height as usize,
                        bytes: Cow::Borrowed(rgba.as_slice()),
                    };
                    self.clipboard.set_image(image_data)
                })
                .map_err(|err| InfraError::Clipboard {
                    reason: format!("Failed to write the system clipboard image: {err}"),
                })
            }
        }
    }
}

impl SingleThreadClipboardDriver for ArboardSingleThreadDriver {
    /// Syncs the current input desktop on the single-thread driver and reads text or an image once.
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        match self.read_once() {
            Ok(val) => Ok(val),
            Err(first_err) => {
                if self.sync_desktop_and_reopen() {
                    self.read_once()
                } else {
                    Err(first_err)
                }
            }
        }
    }

    /// Syncs the current input desktop on the single-thread driver and writes text or an image
    /// once.
    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        match self.write_once(payload) {
            Ok(()) => Ok(()),
            Err(first_err) => {
                if self.sync_desktop_and_reopen() {
                    self.write_once(payload)
                } else {
                    Err(first_err)
                }
            }
        }
    }

    /// Probes privacy markers on the dedicated clipboard thread (already attached to the active
    /// input desktop), seeing the same clipboard as the actual read.
    fn is_privacy_marked(&mut self) -> bool {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        system_clipboard_privacy_marked()
    }
}

/// Real OS clipboard backend based on `arboard` and the system file clipboard (`CF_HDROP`).
pub struct ArboardClipboardBackend {
    worker: PersistentClipboardWorkerBackend,
}

impl Default for ArboardClipboardBackend {
    /// Builds the default OS clipboard backend.
    fn default() -> Self {
        Self::new()
    }
}

impl ArboardClipboardBackend {
    /// Builds the default OS clipboard backend.
    pub fn new() -> Self {
        Self {
            worker: PersistentClipboardWorkerBackend::from_factory(ArboardSingleThreadDriver::open),
        }
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    /// Reads the raw text or image payload of the system clipboard through the persistent
    /// single-thread worker.
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.worker.read_raw()
    }

    /// Writes a text or image payload to the system clipboard through the persistent single-thread
    /// worker.
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.worker.write_raw(payload)
    }

    /// Non-blocking query of the current OS clipboard monotonic change sequence number.
    fn change_sequence(&self) -> Option<u64> {
        system_clipboard_change_sequence()
    }

    /// Reads the local file list in the host system clipboard (automatically skipping remote
    /// virtual file mount markers).
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        read_system_clipboard_files()
    }

    /// Writes a local file path list into the host system clipboard.
    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        write_system_clipboard_files(paths)
    }

    /// Probes the password manager privacy exemption marker through the dedicated clipboard thread.
    fn is_privacy_marked(&self) -> bool {
        self.worker.probe_privacy_marked()
    }

    /// Detects whether the system clipboard currently holds non-empty data in non-text/image
    /// formats.
    fn has_non_empty_non_payload_format(&self) -> bool {
        system_clipboard_has_any_format()
    }

    /// Detects whether the system clipboard currently holds the `NNDeskVirtualClipboardOrigin`
    /// source marker of a locally mounted remote virtual file.
    fn is_virtual_clipboard_origin(&self) -> bool {
        system_clipboard_has_virtual_origin_marker()
    }
}
