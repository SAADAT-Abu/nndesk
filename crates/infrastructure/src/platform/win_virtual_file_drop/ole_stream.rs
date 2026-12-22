//! Windows OLE 自定义只读顺序 `IStream` 实现（取消信号与 `Read` 互斥锁 100% 解耦）。
//!
//! 根因设计：
//! - **取消与读锁彻底解耦**：`VirtualFileComStream` 在调用阻塞的 `source.read_chunk` 期间**不持有** `buf_state` 锁，
//!   并将 `VirtualFileCancelSignal` 置于独立无锁原子结构；当 Explorer 点击取消（`EndOperation(E_ABORT)` 或释放 `IStream`）
//!   或会话断开时，无需等待最长 15s 的阻塞读即可 0ms 触发 `source.cancel(file_index)` 唤醒阻塞线程；
//! - **`Stat` 零锁访问**：只读元数据直接保存在不可变字段，即使后台正在拉流也能 0ms 响应进度条大小查询；
//! - **大小探测兼容**：完整兼容消费端在首读前调用 `Seek(0, STREAM_SEEK_END)` 后再 `Seek(0, STREAM_SEEK_SET)` 的探测序列。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{Arc, Mutex},
};

use windows::{
    Win32::{
        Foundation::{
            E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FILETIME, S_FALSE, S_OK, STG_E_ACCESSDENIED,
            STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER, STG_E_READFAULT,
        },
        System::Com::{
            CoTaskMemAlloc, ISequentialStream, ISequentialStream_Impl, IStream, IStream_Impl,
            IStream_Vtbl, LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG, STGC, STGM_READ,
            STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
        },
    },
    core::{GUID, HRESULT, Interface, PWSTR, Ref, Result as WinResult},
};

use super::{
    com_box::{ComBox, ComSupportedIids},
    map_virtual_file_error_to_hresult_code, unix_secs_to_win32_filetime,
};
use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileCancelSignal, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualFileError, VirtualSeekOrigin,
};

struct StreamBufferState {
    delivered_offset: u64,
    upstream_offset: u64,
    at_end_size_probe: bool,
    stash: Vec<u8>,
    stash_pos: usize,
    failed: bool,
}

/// 取消信号与 `Read` 阻塞等待彻底解耦的 COM 只读顺序 `IStream` 适配器。
pub(crate) struct VirtualFileComStream {
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_signal: Arc<VirtualFileCancelSignal>,
    /// 仅串行化并发 `Read` 调用自身；`Stat`、`Seek`、`cancel_signal.trigger()` 与 `Drop` 绝不获取该锁。
    read_gate: Mutex<()>,
    /// 纳秒级短临界区缓冲状态锁：调用 `source.read_chunk` 前必须释放，严禁跨网络等待持有。
    buf_state: Mutex<StreamBufferState>,
}

impl Drop for VirtualFileComStream {
    /// `IStream` 释放时（如 Explorer 用户取消粘贴）0ms 无锁幂等通知上游停止发送。
    fn drop(&mut self) {
        self.cancel_signal.trigger();
    }
}

impl ComSupportedIids for VirtualFileComStream {
    /// 声明同时响应 `IStream` 与基接口 `ISequentialStream` 的 `QueryInterface`。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IStream::IID || *iid == ISequentialStream::IID
    }
}

type VirtualFileComStreamBox = ComBox<VirtualFileComStream, IStream>;

static VIRTUAL_FILE_STREAM_VTABLE: IStream_Vtbl = IStream_Vtbl::new::<VirtualFileComStreamBox, 0>();

impl VirtualFileComStream {
    /// 构造新的解耦 COM `IStream` 实例并返回绑定的无锁取消信号器。
    pub(crate) fn new_with_cancel(
        file_index: usize,
        descriptor: VirtualFileDescriptor,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> (Self, Arc<VirtualFileCancelSignal>) {
        let is_empty = descriptor.size == 0;
        let cancel_signal = VirtualFileCancelSignal::new(file_index, is_empty, Arc::clone(&source));
        let stream = Self {
            file_index,
            descriptor,
            source,
            cancel_signal: Arc::clone(&cancel_signal),
            read_gate: Mutex::new(()),
            buf_state: Mutex::new(StreamBufferState {
                delivered_offset: 0,
                upstream_offset: 0,
                at_end_size_probe: false,
                stash: Vec::new(),
                stash_pos: 0,
                failed: false,
            }),
        };
        (stream, cancel_signal)
    }

    /// 执行无锁跨网络等待的 64 KiB 分块顺序读取核心循环。
    fn read_unlocked_blocking(&self, dst: &mut [u8]) -> Result<usize, VirtualFileError> {
        if self.cancel_signal.is_cancelled() {
            return Err(VirtualFileError::Cancelled {
                file_index: self.file_index,
            });
        }
        if dst.is_empty() || self.descriptor.size == 0 {
            return Ok(0);
        }

        let _read_guard = self
            .read_gate
            .lock()
            .map_err(|_| VirtualFileError::RemoteIo {
                file_index: self.file_index,
                reason: "Abnormal virtual file stream read gate lock".to_owned(),
            })?;

        let mut written = 0usize;
        while written < dst.len() {
            if self.cancel_signal.is_cancelled() {
                return Err(VirtualFileError::Cancelled {
                    file_index: self.file_index,
                });
            }

            // 第一阶段：极短临界区消费内存暂存或计算下次拉流偏移，随后立即释放 `buf_state` 锁！
            let pull_req = {
                let mut st = self.buf_state.lock().unwrap_or_else(|p| p.into_inner());
                if st.failed {
                    return Err(VirtualFileError::RemoteIo {
                        file_index: self.file_index,
                        reason: "The virtual file stream is already in a failed terminal state"
                            .to_owned(),
                    });
                }
                if st.at_end_size_probe {
                    return Ok(written);
                }
                if st.stash_pos < st.stash.len() {
                    let to_copy = (st.stash.len() - st.stash_pos).min(dst.len() - written);
                    dst[written..written + to_copy]
                        .copy_from_slice(&st.stash[st.stash_pos..st.stash_pos + to_copy]);
                    st.stash_pos += to_copy;
                    written += to_copy;
                    st.delivered_offset = st.delivered_offset.saturating_add(to_copy as u64);
                    if st.stash_pos == st.stash.len() {
                        st.stash.clear();
                        st.stash_pos = 0;
                    }
                    if st.delivered_offset >= self.descriptor.size {
                        self.cancel_signal.mark_eof();
                        break;
                    }
                    None
                } else if st.upstream_offset >= self.descriptor.size {
                    self.cancel_signal.mark_eof();
                    break;
                } else {
                    let req_len = (self.descriptor.size - st.upstream_offset)
                        .min(DEFAULT_VIRTUAL_FILE_CHUNK_BYTES as u64)
                        as usize;
                    Some((st.upstream_offset, req_len))
                }
            };

            let Some((pull_offset, req_len)) = pull_req else {
                continue;
            };

            // 第二阶段：在不持有 `buf_state` 锁的状态下执行跨网络拉流，外部线程可随时 0ms 触发 `cancel_signal`！
            let chunk = self
                .source
                .read_chunk(self.file_index, pull_offset, req_len)
                .inspect_err(|err| {
                    if matches!(err, VirtualFileError::Cancelled { .. }) {
                        self.cancel_signal.trigger();
                    } else {
                        self.buf_state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .failed = true;
                    }
                })?;

            if self.cancel_signal.is_cancelled() {
                return Err(VirtualFileError::Cancelled {
                    file_index: self.file_index,
                });
            }

            // 第三阶段：极短临界区校验并写入暂存块。
            let mut st = self.buf_state.lock().unwrap_or_else(|p| p.into_inner());
            if chunk.is_empty() {
                st.failed = true;
                return Err(VirtualFileError::UnexpectedEof {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: st.upstream_offset,
                });
            }
            let next_up = st.upstream_offset.saturating_add(chunk.len() as u64);
            if next_up > self.descriptor.size {
                st.failed = true;
                return Err(VirtualFileError::SizeOverflow {
                    file_index: self.file_index,
                    declared: self.descriptor.size,
                    actual: next_up,
                });
            }
            st.upstream_offset = next_up;
            st.stash = chunk;
            st.stash_pos = 0;
        }

        let delivered = self
            .buf_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .delivered_offset;
        if delivered >= self.descriptor.size {
            self.cancel_signal.mark_eof();
        }
        Ok(written)
    }
}

/// 直接构造绑定至自定义 `VirtualFileChunkSource` 的 Windows COM `IStream` 对象。
pub fn create_virtual_file_stream(
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
) -> IStream {
    create_virtual_file_stream_with_cancel(file_index, descriptor, source).0
}

/// 构造 Windows COM `IStream` 并同时返回与其 `Read` 锁彻底解耦的无锁取消信号器句柄。
pub fn create_virtual_file_stream_with_cancel(
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
) -> (IStream, Arc<VirtualFileCancelSignal>) {
    let (stream, cancel_signal) =
        VirtualFileComStream::new_with_cancel(file_index, descriptor, source);
    (
        ComBox::into_interface(stream, &VIRTUAL_FILE_STREAM_VTABLE),
        cancel_signal,
    )
}

impl ISequentialStream_Impl for VirtualFileComStreamBox {
    /// 按 64 KiB 分块经数据源拉流填充调用方缓冲区；读满返回 `S_OK`，EOF 短读返回 `S_FALSE`。
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if cb > 0 && pv.is_null() {
            write_u32_out(pcbread, 0);
            return STG_E_INVALIDPOINTER;
        }
        let result = if cb == 0 {
            self.read_unlocked_blocking(&mut [])
        } else {
            // SAFETY: COM 契约保证 `cb > 0` 时 `pv` 指向至少 `cb` 字节可写内存。
            let dst = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) };
            self.read_unlocked_blocking(dst)
        };
        match result {
            Ok(n) => {
                write_u32_out(pcbread, n as u32);
                if n < cb as usize { S_FALSE } else { S_OK }
            }
            Err(err) => {
                write_u32_out(pcbread, 0);
                HRESULT(map_virtual_file_error_to_hresult_code(&err))
            }
        }
    }

    /// 虚拟文件流严格只读，拒绝一切写入。
    fn Write(&self, _pv: *const c_void, _cb: u32, pcbwritten: *mut u32) -> HRESULT {
        write_u32_out(pcbwritten, 0);
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for VirtualFileComStreamBox {
    /// 支持查询当前偏移，并兼容首读前 `Seek(0, STREAM_SEEK_END)` 后 `Seek(0, STREAM_SEEK_SET)` 探测文件总长度。
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> WinResult<()> {
        let origin = if dworigin == STREAM_SEEK_SET {
            VirtualSeekOrigin::Start
        } else if dworigin == STREAM_SEEK_CUR {
            VirtualSeekOrigin::Current
        } else if dworigin == STREAM_SEEK_END {
            VirtualSeekOrigin::End
        } else {
            return Err(STG_E_INVALIDFUNCTION.into());
        };

        let mut st = self
            .buf_state
            .lock()
            .map_err(|_| windows::core::Error::from(STG_E_READFAULT))?;
        let current = if st.at_end_size_probe {
            self.descriptor.size
        } else {
            st.delivered_offset
        };

        let new_pos = if st.delivered_offset == 0 && st.upstream_offset == 0 {
            match (origin, dlibmove) {
                (VirtualSeekOrigin::End, 0) => {
                    st.at_end_size_probe = true;
                    self.descriptor.size
                }
                (VirtualSeekOrigin::Start, 0) => {
                    st.at_end_size_probe = false;
                    0
                }
                (VirtualSeekOrigin::Current, 0) => current,
                _ => return Err(STG_E_INVALIDFUNCTION.into()),
            }
        } else {
            let allowed = match origin {
                VirtualSeekOrigin::Current => dlibmove == 0,
                VirtualSeekOrigin::Start => dlibmove >= 0 && (dlibmove as u64) == current,
                VirtualSeekOrigin::End => dlibmove == 0 && current == self.descriptor.size,
            };
            if !allowed {
                return Err(STG_E_INVALIDFUNCTION.into());
            }
            current
        };

        write_u64_out(plibnewposition, new_pos);
        Ok(())
    }

    /// 顺序流不支持动态修改长度。
    fn SetSize(&self, _libnewsize: u64) -> WinResult<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    /// 按 64 KiB 分块将流内容流式搬运至目标 COM `IStream`。
    fn CopyTo(
        &self,
        pstm: Ref<'_, IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> WinResult<()> {
        let target = pstm
            .as_ref()
            .ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let mut total_read = 0u64;
        let mut total_written = 0u64;
        let mut remaining = cb;
        let mut buffer = vec![0u8; DEFAULT_VIRTUAL_FILE_CHUNK_BYTES];

        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read_len = self
                .read_unlocked_blocking(&mut buffer[..want])
                .map_err(|err| {
                    windows::core::Error::from(HRESULT(map_virtual_file_error_to_hresult_code(
                        &err,
                    )))
                })?;
            if read_len == 0 {
                break;
            }
            total_read = total_read.saturating_add(read_len as u64);
            remaining = remaining.saturating_sub(read_len as u64);

            let mut written_chunk = 0u32;
            // SAFETY: `buffer[..read_len]` 为有效只读切片。
            let write_hr = unsafe {
                target.Write(
                    buffer.as_ptr().cast::<c_void>(),
                    read_len as u32,
                    Some(&mut written_chunk),
                )
            };
            total_written = total_written.saturating_add(u64::from(written_chunk));
            if write_hr.is_err() {
                write_u64_out(pcbread, total_read);
                write_u64_out(pcbwritten, total_written);
                return Err(write_hr.into());
            }
        }
        write_u64_out(pcbread, total_read);
        write_u64_out(pcbwritten, total_written);
        Ok(())
    }

    /// 只读流不支持事务提交。
    fn Commit(&self, _grfcommitflags: &STGC) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读流不支持事务回滚。
    fn Revert(&self) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读顺序流不支持字节区间锁。
    fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 只读顺序流不支持字节区间解锁。
    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 零锁读取不可变描述符向资源管理器报告 `cbSize`、修改时间与可选名称。
    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> WinResult<()> {
        if pstatstg.is_null() {
            return Err(E_POINTER.into());
        }
        let mut stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.descriptor.size,
            grfMode: STGM_READ,
            ..STATSTG::default()
        };
        if let Some(secs) = self.descriptor.modified_unix_secs {
            let (low, high) = unix_secs_to_win32_filetime(secs);
            stat.mtime = FILETIME {
                dwLowDateTime: low,
                dwHighDateTime: high,
            };
        }
        if *grfstatflag != STATFLAG_NONAME {
            let leaf = self
                .descriptor
                .name
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&self.descriptor.name);
            let utf16: Vec<u16> = leaf.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = utf16.len().saturating_mul(std::mem::size_of::<u16>());
            // SAFETY: 按 COM `IStream::Stat` 契约以 `CoTaskMemAlloc` 分配名称缓冲交由调用方释放。
            let raw_mem = unsafe { CoTaskMemAlloc(byte_len) }.cast::<u16>();
            if raw_mem.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: `raw_mem` 已按 `utf16.len() * 2` 字节成功分配。
            unsafe {
                ptr::copy_nonoverlapping(utf16.as_ptr(), raw_mem, utf16.len());
            }
            stat.pwcsName = PWSTR(raw_mem);
        }
        // SAFETY: 已验证 `pstatstg` 非空。
        unsafe {
            ptr::write(pstatstg, stat);
        }
        Ok(())
    }

    /// 顺序拉流禁止克隆多游标并发读取同一远端流。
    fn Clone(&self) -> WinResult<IStream> {
        Err(E_NOTIMPL.into())
    }
}

/// 在输出指针非空时写入计数值。
fn write_u32_out(slot: *mut u32, value: u32) {
    // SAFETY: 仅在 `slot` 非空时写入 4 字节标量。
    if !slot.is_null() {
        unsafe { ptr::write(slot, value) };
    }
}

/// 在输出指针非空时写入 64 位偏移或字节计数。
fn write_u64_out(slot: *mut u64, value: u64) {
    // SAFETY: 仅在 `slot` 非空时写入 8 字节标量。
    if !slot.is_null() {
        unsafe { ptr::write(slot, value) };
    }
}
