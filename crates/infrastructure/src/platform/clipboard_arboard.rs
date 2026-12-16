//! 基于持久单线程 `arboard` 与系统文件列表（`CF_HDROP`）的操作系统剪贴板后端实现。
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

/// Windows 上其他应用（Office、浏览器、剪贴板管理器）短暂持有剪贴板时会返回
/// `ClipboardOccupied`（`OpenClipboard` 的 `ERROR_ACCESS_DENIED`）；在专用剪贴板线程内
/// 做有界退避重试，避免单次抢锁失败直接丢弃用户复制内容，同时不阻塞主控/控制线程。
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
    /// 附着活动输入桌面后创建唯一 `arboard` 实例。
    fn open() -> Result<Self, InfraError> {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        let clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("初始化系统剪贴板失败：{err}"),
        })?;
        Ok(Self { clipboard })
    }

    /// Windows 桌面在 `Winlogon` ↔ `Default` 切换后将当前剪贴板线程重新附着至最新活动桌面并重建句柄。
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

    /// 优先读取文本，其次读取图像并自适应压缩至单帧预算内。
    fn read_once(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        match retry_clipboard_occupied(|| self.clipboard.get_text()) {
            Ok(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: format!(
                            "剪贴板文本超过上限（{} > {MAX_CLIPBOARD_PAYLOAD_BYTES} 字节）",
                            text.len()
                        ),
                    });
                }
                return Ok(Some(ClipboardPayload::Text(text)));
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(err) => {
                return Err(InfraError::Clipboard {
                    reason: format!("读取系统剪贴板文本失败：{err}"),
                });
            }
        }

        match retry_clipboard_occupied(|| self.clipboard.get_image()) {
            Ok(image_data) => {
                let width = u32::try_from(image_data.width).map_err(|_| InfraError::Clipboard {
                    reason: "剪贴板图像宽度超出 u32 范围".to_owned(),
                })?;
                let height =
                    u32::try_from(image_data.height).map_err(|_| InfraError::Clipboard {
                        reason: "剪贴板图像高度超出 u32 范围".to_owned(),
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
                reason: format!("读取系统剪贴板图像失败：{err}"),
            }),
        }
    }

    /// 写入文本或解码后的 RGBA 图像。
    fn write_once(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        match payload {
            ClipboardPayload::Text(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: "待写入剪贴板文本超过大小上限".to_owned(),
                    });
                }
                retry_clipboard_occupied(|| self.clipboard.set_text(text.as_str())).map_err(|err| {
                    InfraError::Clipboard {
                        reason: format!("写入系统剪贴板文本失败：{err}"),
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
                    reason: format!("写入系统剪贴板图像失败：{err}"),
                })
            }
        }
    }
}

impl SingleThreadClipboardDriver for ArboardSingleThreadDriver {
    /// 在单线程驱动上同步当前输入桌面并读取一次文本或图像。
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

    /// 在单线程驱动上同步当前输入桌面并写入一次文本或图像。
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

    /// 在剪贴板专用线程（已附着活动输入桌面）上探测隐私标记，与实际读取看到同一剪贴板。
    fn is_privacy_marked(&mut self) -> bool {
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        system_clipboard_privacy_marked()
    }
}

/// 基于 `arboard` 与系统文件剪贴板（`CF_HDROP`）的真实操作系统剪贴板后端。
pub struct ArboardClipboardBackend {
    worker: PersistentClipboardWorkerBackend,
}

impl Default for ArboardClipboardBackend {
    /// 构造默认操作系统剪贴板后端。
    fn default() -> Self {
        Self::new()
    }
}

impl ArboardClipboardBackend {
    /// 构造默认操作系统剪贴板后端。
    pub fn new() -> Self {
        Self {
            worker: PersistentClipboardWorkerBackend::from_factory(ArboardSingleThreadDriver::open),
        }
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    /// 经持久单线程工作器读取系统剪贴板原始文本或图像载荷。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.worker.read_raw()
    }

    /// 经持久单线程工作器向系统剪贴板写入文本或图像载荷。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.worker.write_raw(payload)
    }

    /// 无阻塞查询当前操作系统剪贴板单调变更序列号。
    fn change_sequence(&self) -> Option<u64> {
        system_clipboard_change_sequence()
    }

    /// 读取宿主系统剪贴板中的本地文件列表（自动跳过远端虚拟文件挂载标记）。
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        read_system_clipboard_files()
    }

    /// 将本地文件路径列表写入宿主系统剪贴板。
    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        write_system_clipboard_files(paths)
    }

    /// 经专用剪贴板线程探测密码管理器隐私豁免标记。
    fn is_privacy_marked(&self) -> bool {
        self.worker.probe_privacy_marked()
    }

    /// 检测系统剪贴板当前是否持有非空的非文本/图像格式数据。
    fn has_non_empty_non_payload_format(&self) -> bool {
        system_clipboard_has_any_format()
    }

    /// 检测系统剪贴板当前是否持有本机挂载的远端虚拟文件来源标记 `NNDeskVirtualClipboardOrigin`。
    fn is_virtual_clipboard_origin(&self) -> bool {
        system_clipboard_has_virtual_origin_marker()
    }
}
