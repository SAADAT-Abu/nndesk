//! Windows OLE 双虚表 `IDataObject` 实现：
//! 通过 `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`（`TYMED_ISTREAM`）向 Windows Explorer
//! 提供支持文件夹/空目录、异步后台拉流（`IDataObjectAsyncCapability`）与自回环私有标记的虚拟文件源。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    ptr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

pub use super::ole_medium::{
    clipboard_format_virtual_origin, system_clipboard_has_win_virtual_origin,
};
use super::{
    ole_async_cap::{DualVtableDataObjectBox, VirtualFileFormatEnumerator},
    ole_medium::{
        build_file_group_descriptor_medium, build_origin_marker_medium,
        clipboard_format_file_contents, clipboard_format_file_descriptor_w,
    },
    ole_stream::create_virtual_file_stream_with_cancel,
};
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED,
            E_INVALIDARG, E_NOTIMPL, OLE_E_ADVISENOTSUPPORTED, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            Ole::ReleaseStgMedium,
        },
    },
    core::{BOOL, HRESULT, Ref, Result as WinResult},
};

use crate::{
    error::InfraError,
    platform::virtual_file_source::{
        VirtualFileCancelSignal, VirtualFileChunkSource, VirtualFileDescriptor,
        validate_virtual_file_descriptors,
    },
};

/// 实现双虚表 `IDataObject` + `IDataObjectAsyncCapability` 的虚拟文件数据源。
pub(crate) struct VirtualFileDataObject {
    files: Arc<[VirtualFileDescriptor]>,
    source: Arc<dyn VirtualFileChunkSource>,
    cf_descriptor: u16,
    cf_contents: u16,
    cf_origin: u16,
    include_origin_in_enum: bool,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    active_cancels: Mutex<Vec<Weak<VirtualFileCancelSignal>>>,
}

impl VirtualFileDataObject {
    /// 校验文件/目录树清单并构造 `VirtualFileDataObject` 实例。
    pub(crate) fn try_new(
        files: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
        include_origin_in_enum: bool,
    ) -> Result<Self, InfraError> {
        let validated = validate_virtual_file_descriptors(&files)?;
        if validated.len() > i32::MAX as usize {
            return Err(InfraError::invalid_input(
                "files",
                "The virtual file count exceeds the Win32 lindex limit",
            ));
        }
        Ok(Self {
            files: Arc::from(validated),
            source,
            cf_descriptor: clipboard_format_file_descriptor_w()?,
            cf_contents: clipboard_format_file_contents()?,
            cf_origin: clipboard_format_virtual_origin()?,
            include_origin_in_enum,
            async_mode: AtomicBool::new(true),
            in_operation: AtomicBool::new(false),
            active_cancels: Mutex::new(Vec::new()),
        })
    }

    /// 读取当前异步提取模式开关（默认 `true`）。
    pub(crate) fn async_mode(&self) -> bool {
        self.async_mode.load(Ordering::Acquire)
    }

    /// 更新异步提取模式开关。
    pub(crate) fn set_async_mode(&self, enabled: bool) {
        self.async_mode.store(enabled, Ordering::Release);
    }

    /// 查询当前是否处于 Explorer 异步提取操作期内。
    pub(crate) fn in_async_operation(&self) -> bool {
        self.in_operation.load(Ordering::Acquire)
    }

    /// 更新 Explorer 异步提取操作期标志位。
    pub(crate) fn set_in_async_operation(&self, active: bool) {
        self.in_operation.store(active, Ordering::Release);
    }

    /// 0ms 无锁取消当前对象派发出的全部未完结虚拟文件流（不抢占任何 `IStream::Read` 锁）。
    pub(crate) fn cancel_all_active_streams(&self) {
        let signals: Vec<Arc<VirtualFileCancelSignal>> = {
            let mut guard = self
                .active_cancels
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let upgraded = guard.iter().filter_map(Weak::upgrade).collect();
            guard.clear();
            upgraded
        };
        for sig in signals {
            sig.trigger();
        }
    }

    /// 登记新派发 `IStream` 的无锁取消信号弱引用，自动清理已析构条目。
    fn register_stream_cancel(&self, signal: &Arc<VirtualFileCancelSignal>) {
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.retain(|w| w.strong_count() > 0);
        guard.push(Arc::downgrade(signal));
    }

    /// 构造供 `IEnumFORMATETC` 枚举的格式列表（剪贴板模式下额外包含 `NNDeskVirtualClipboardOrigin`）。
    fn supported_formats(&self) -> Vec<FORMATETC> {
        let mut list = vec![
            FORMATETC {
                cfFormat: self.cf_descriptor,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
            FORMATETC {
                cfFormat: self.cf_contents,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_ISTREAM.0 as u32,
            },
        ];
        if self.include_origin_in_enum {
            list.push(FORMATETC {
                cfFormat: self.cf_origin,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            });
        }
        list
    }
}

impl IDataObject_Impl for DualVtableDataObjectBox<VirtualFileDataObject> {
    /// 响应 Explorer 对 `CFSTR_FILEDESCRIPTORW`、私有标记格式及 `CFSTR_FILECONTENTS(lindex)` 的按需取数。
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: 已验证 `pformatetcin` 非空。
        let fmt = unsafe { ptr::read(pformatetcin) };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT.into());
        }

        if fmt.cfFormat == self.cf_descriptor {
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(DV_E_TYMED.into());
            }
            return build_file_group_descriptor_medium(&self.files);
        }

        if fmt.cfFormat == self.cf_origin {
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(DV_E_TYMED.into());
            }
            return build_origin_marker_medium();
        }

        if fmt.cfFormat == self.cf_contents {
            if (fmt.tymed & (TYMED_ISTREAM.0 as u32)) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex < 0 || (fmt.lindex as usize) >= self.files.len() {
                return Err(DV_E_LINDEX.into());
            }
            let file_index = fmt.lindex as usize;
            if self.files[file_index].is_directory() {
                return Err(DV_E_LINDEX.into());
            }
            let (stream, cancel_sig) = create_virtual_file_stream_with_cancel(
                file_index,
                self.files[file_index].clone(),
                Arc::clone(&self.source),
            );
            self.register_stream_cancel(&cancel_sig);
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        Err(DV_E_FORMATETC.into())
    }

    /// 虚拟文件仅支持由 `GetData` 分配返回媒介。
    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    /// 查询指定剪贴板格式、`lindex`（拒绝目录索引的 `IStream` 查询）与媒介类型支持性。
    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: 已验证 `pformatetc` 非空。
        let fmt = unsafe { ptr::read(pformatetc) };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }

        if fmt.cfFormat == self.cf_descriptor || fmt.cfFormat == self.cf_origin {
            if fmt.lindex != -1 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            return S_OK;
        }

        if fmt.cfFormat == self.cf_contents {
            if (fmt.tymed & (TYMED_ISTREAM.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            if fmt.lindex == -1 {
                return S_OK;
            }
            if fmt.lindex >= 0
                && let Some(desc) = self.files.get(fmt.lindex as usize)
                && !desc.is_directory()
            {
                return S_OK;
            }
            return DV_E_LINDEX;
        }

        DV_E_FORMATETC
    }

    /// 报告所有格式均与输出设备无关。
    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if pformatectin.is_null() || pformatetcout.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: 已验证输入输出指针均非空。
        unsafe {
            let mut canonical = ptr::read(pformatectin);
            canonical.ptd = ptr::null_mut();
            ptr::write(pformatetcout, canonical);
        }
        DATA_S_SAMEFORMATETC
    }

    /// 接收并妥善释放 Explorer 异步粘贴完成后回写的 `Performed DropEffect` 等反馈媒介，防止 `HGLOBAL` 泄漏。
    fn SetData(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: BOOL,
    ) -> WinResult<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(E_INVALIDARG.into());
        }
        if frelease.as_bool() {
            // SAFETY: 当 `frelease == TRUE` 时 COM 调用方将 `pmedium` 所有权移交本对象释放。
            unsafe {
                ReleaseStgMedium(pmedium.cast_mut());
            }
        }
        Ok(())
    }

    /// 枚举 `DATADIR_GET` 支持的虚拟文件格式列表。
    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        Ok(VirtualFileFormatEnumerator::into_interface(
            self.supported_formats(),
        ))
    }

    /// 不支持 OLE Advise 变更订阅。
    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> WinResult<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    /// 不支持取消 Advise 连接。
    fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    /// 不支持枚举 Advise 连接。
    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// 构造双虚表（`IDataObject` + `IDataObjectAsyncCapability`）虚拟文件 COM 对象（`EnumFormatEtc` 暴露标准双格式，保持既有测试兼容）。
pub fn create_virtual_file_data_object(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<IDataObject, InfraError> {
    let data_object = VirtualFileDataObject::try_new(files, source, false)?;
    Ok(DualVtableDataObjectBox::into_data_object(data_object))
}

/// 构造专用于 `OleSetClipboard` 剪贴板投放的双虚表 COM 对象（`EnumFormatEtc` 同步暴露 `NNDeskVirtualClipboardOrigin` 防回环标记）。
pub fn create_virtual_file_clipboard_data_object(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<IDataObject, InfraError> {
    let data_object = VirtualFileDataObject::try_new(files, source, true)?;
    Ok(DualVtableDataObjectBox::into_data_object(data_object))
}
