//! Parsec VDD 与 Amyuni `usbmmidd_v2` 底层 Win32 `cfgmgr32` 设备接口枚举与 `CreateFileW + DeviceIoControl` 实现。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

#[cfg(windows)]
use crate::platform::win_idd_driver::{AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128};
use crate::platform::{
    mtt_vdd_pool::{MttVddCountOutcome, MttVddIdleOutcome, MttVddPool, MttVddPoolConfig},
    win_idd_driver::{
        AMYUNI_IOCTL_PLUG, IddDriverTransport, PARSEC_VDD_IOCTL_ADD, PARSEC_VDD_IOCTL_REMOVE,
        PARSEC_VDD_IOCTL_UPDATE, VirtualDisplayDiagKind, VirtualDisplayDiagnostic,
        VirtualDisplayMountMode,
    },
    win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError, probe_primary_hardware_encode_gpu},
};

/// 构造 Amyuni `usbmmidd_v2` IOCTL `0x00234004` 的单字节插拔报文：高半字节 `0x10` 为插屏，`0x00` 为拔屏。
pub const fn encode_amyuni_plug_packet(slot: u8, plug_in: bool) -> [u8; 1] {
    let masked = slot & 0x0F;
    if plug_in { [0x10 | masked] } else { [masked] }
}

/// 构造 Parsec VDD `VDD_IOCTL_REMOVE (0x0022a008)` 所需的 32 字节定长输入缓冲（前 2 字节为大端 `u16` 索引）。
pub fn encode_parsec_remove_buffer(driver_index: u16) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let be = driver_index.to_be_bytes();
    buf[0] = be[0];
    buf[1] = be[1];
    buf
}

/// 基于真实 Win32 `cfgmgr32` 设备接口枚举、`CreateFileW` 与 `DeviceIoControl` 的生产传输实现。
pub struct WindowsIddDriverTransport {
    mtt_pool: Arc<MttVddPool>,
    pending_rebindings: Mutex<Vec<(String, String)>>,
}

impl Default for WindowsIddDriverTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsIddDriverTransport {
    /// 以标准生产配置路径与真实 SetupAPI/CCD 端口构造 Windows IddCx 驱动传输器。
    pub fn new() -> Self {
        Self {
            mtt_pool: Arc::new(MttVddPool::new(
                MttVddPoolConfig::default(),
                Arc::new(crate::platform::win_mtt_pnp::WindowsMttVddPnpPort),
                Arc::new(crate::platform::mtt_vdd_pool::SystemMttVddDisplayEnumerator),
                Arc::new(crate::platform::mtt_vdd_pool::SystemMttVddCcdPort),
            )),
            pending_rebindings: Mutex::new(Vec::new()),
        }
    }

    /// 注入自定义 MttVDD 生命周期池（生产装配与集成测试共用）。
    pub fn with_mtt_pool(mtt_pool: Arc<MttVddPool>) -> Self {
        Self {
            mtt_pool,
            pending_rebindings: Mutex::new(Vec::new()),
        }
    }

    /// 记录最近事务产生的设备名重排映射；锁中毒显式报错。
    fn record_rebindings(
        &self,
        mut rebindings: Vec<(String, String)>,
    ) -> Result<(), MttVddOpError> {
        let mut guard = self
            .pending_rebindings
            .lock()
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 待回填设备名队列锁已中毒".to_owned()))?;
        for pair in rebindings.drain(..) {
            if !guard.iter().any(|existing| {
                existing.0.eq_ignore_ascii_case(&pair.0) && existing.1.eq_ignore_ascii_case(&pair.1)
            }) {
                guard.push(pair);
            }
        }
        Ok(())
    }
}

impl IddDriverTransport for WindowsIddDriverTransport {
    /// 真实 Windows 传输支持完整 MttVDD 池事务与池内 CCD 分离。
    fn supports_mtt_pool_transactions(&self) -> bool {
        true
    }

    /// 优先走完整 MttVDD 池事务（XML/PnP/等待/CCD 激活/回滚闭环）。
    fn mtt_attach_display(
        &self,
        _slot: u8,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Option<Result<MttVddCountOutcome, MttVddOpError>> {
        let result =
            self.mtt_pool
                .attach_display(count, gpu, requested_mode, mode, tracked_outputs);
        if let Ok(ref outcome) = result
            && let Err(err) = self.record_rebindings(outcome.rebound.clone())
        {
            return Some(Err(err));
        }
        Some(result)
    }

    /// 释放路径同样走完整 MttVDD 池事务（未屏归零/防黑屏/回滚闭环）。
    fn mtt_release_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Option<Result<MttVddCountOutcome, MttVddOpError>> {
        let result =
            self.mtt_pool
                .detach_display(remaining_count, gpu, tracked_outputs, target_device);
        if let Ok(ref outcome) = result
            && let Err(err) = self.record_rebindings(outcome.rebound.clone())
        {
            return Some(Err(err));
        }
        Some(result)
    }

    /// 取出并清空重排映射，确保控制器与端口句柄只消费一次；队列锁中毒显式报错。
    fn take_mtt_rebindings(&self) -> Result<Vec<(String, String)>, MttVddOpError> {
        self.pending_rebindings
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 待回填设备名队列锁已中毒".to_owned()))
    }

    /// 空闲回收：独占锁下写 count=0 并停用 PnP；无头唯一显示保持 count=1 存活。
    fn mtt_reclaim_idle(&self) -> Result<MttVddIdleOutcome, MttVddOpError> {
        self.mtt_pool.reclaim_idle()
    }

    /// 跨进程活动占用探测，供启动自愈在触碰显示/XML/PnP 前先行判断。
    fn mtt_other_process_active(&self) -> Result<bool, MttVddOpError> {
        self.mtt_pool.other_process_active()
    }

    /// 启动自愈时尝试恢复崩溃/回滚失败遗留的 MttVDD 事务恢复日志。
    fn mtt_recover_pending(&self) -> Result<bool, MttVddOpError> {
        self.mtt_pool.recover_pending()
    }

    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        probe_primary_hardware_encode_gpu()
    }

    /// 兼容旧接口：直接按目标屏数触发完整池事务，绝不静默忽略 XML/PnP 错误。
    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
    ) -> Result<(), MttVddOpError> {
        let outcome = if count == 0 {
            self.mtt_pool.detach_display(0, gpu, &[], None)?
        } else {
            self.mtt_pool.attach_display(
                count,
                gpu,
                requested_mode,
                VirtualDisplayMountMode::Extended,
                &[],
            )?
        };
        self.record_rebindings(outcome.rebound)?;
        Ok(())
    }

    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        let in_buf = [0u8; 32];
        let out = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_ADD, &in_buf)?;
        u16::try_from(out).map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: format!("Parsec VDD 返回异常槽位索引 {out}"),
            user_action_hint: "请检查 Parsec Virtual Display Adapter 驱动状态".to_owned(),
        })
    }

    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic> {
        let in_buf = encode_parsec_remove_buffer(driver_index);
        let _ = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_REMOVE, &in_buf)?;
        Ok(())
    }

    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        let in_buf = [0u8; 32];
        let _ = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_UPDATE, &in_buf)?;
        Ok(())
    }

    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic> {
        let packet = encode_amyuni_plug_packet(slot, plug_in);
        sys_ioctl::amyuni_ioctl(AMYUNI_IOCTL_PLUG, &packet)
    }
}

#[cfg(windows)]
mod sys_ioctl {
    use std::{ffi::c_void, ptr};

    use windows::{
        Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, GetLastError, HANDLE,
            INVALID_HANDLE_VALUE,
        },
        core::GUID,
    };

    use super::{
        AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128, VirtualDisplayDiagKind,
        VirtualDisplayDiagnostic,
    };

    const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000;
    const SHARE_RW: u32 = 0x0000_0001 | 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

    #[repr(C)]
    struct RawOverlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Get_Device_Interface_List_SizeW(
            len: *mut u32,
            interface_class_guid: *const GUID,
            device_id: *const u16,
            flags: u32,
        ) -> u32;
        fn CM_Get_Device_Interface_ListW(
            interface_class_guid: *const GUID,
            device_id: *const u16,
            buffer: *mut u16,
            buffer_len: u32,
            flags: u32,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attrs: *const c_void,
            creation_disposition: u32,
            flags_and_attrs: u32,
            template_file: isize,
        ) -> isize;
        fn CreateEventW(
            event_attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> isize;
        fn DeviceIoControl(
            device: isize,
            io_control_code: u32,
            in_buffer: *const c_void,
            in_buffer_size: u32,
            out_buffer: *mut c_void,
            out_buffer_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut RawOverlapped,
        ) -> i32;
        fn GetOverlappedResult(
            file: isize,
            overlapped: *const RawOverlapped,
            bytes_transferred: *mut u32,
            wait: i32,
        ) -> i32;
    }

    fn first_device_interface_path(guid_u128: u128) -> Option<Vec<u16>> {
        let guid = GUID::from_u128(guid_u128);
        let mut char_len = 0u32;
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut char_len, &guid, ptr::null(), 0) } != 0
            || char_len <= 1
        {
            return None;
        }
        let mut buf = vec![0u16; char_len as usize];
        if unsafe {
            CM_Get_Device_Interface_ListW(&guid, ptr::null(), buf.as_mut_ptr(), char_len, 0)
        } != 0
            || buf[0] == 0
        {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let mut first = buf[..end].to_vec();
        first.push(0);
        Some(first)
    }

    struct OwnedRawHandle(isize);
    impl Drop for OwnedRawHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE.0 as isize {
                // SAFETY: RAII 配对释放有效内核句柄，杜绝早退泄漏。
                let _ = unsafe { CloseHandle(HANDLE(self.0 as *mut c_void)) };
            }
        }
    }

    pub(super) fn parsec_ioctl(
        code: u32,
        in_buf: &[u8; 32],
    ) -> Result<u32, VirtualDisplayDiagnostic> {
        let path = first_device_interface_path(PARSEC_VDD_ADAPTER_GUID_U128).ok_or_else(|| {
            VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "未检测到 Parsec VDD 在线设备接口".to_owned(),
                user_action_hint: "请安装受支持的虚拟显示器驱动".to_owned(),
            }
        })?;
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_RW,
                SHARE_RW,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE.0 as isize {
            let err = unsafe { GetLastError() };
            let kind = if err == ERROR_ACCESS_DENIED {
                VirtualDisplayDiagKind::ElevationRequired
            } else {
                VirtualDisplayDiagKind::DriverNotInstalled
            };
            return Err(VirtualDisplayDiagnostic {
                kind,
                message: format!("打开 Parsec VDD 接口失败（错误码 {}）", err.0),
                user_action_hint: "请以管理员或系统服务运行".to_owned(),
            });
        }
        let _dev_guard = OwnedRawHandle(handle);

        // SAFETY: `GetOverlappedResult(..., bWait=TRUE)` 规范要求必须绑定手动重置（`manual_reset = 1`）专用事件句柄。
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event == 0 {
            let err = unsafe { GetLastError() };
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!(
                    "创建 Parsec VDD Overlapped 事件句柄失败（错误码 {}）",
                    err.0
                ),
                user_action_hint: "请检查系统内核句柄配额后重试".to_owned(),
            });
        }
        let _evt_guard = OwnedRawHandle(event);

        let mut overlapped = RawOverlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: event,
        };
        let mut out_val = 0u32;
        let mut transferred = 0u32;
        let ok = unsafe {
            let mut r = DeviceIoControl(
                handle,
                code,
                in_buf.as_ptr().cast::<c_void>(),
                in_buf.len() as u32,
                (&mut out_val as *mut u32).cast::<c_void>(),
                4,
                &mut transferred,
                &mut overlapped,
            );
            if r == 0 && GetLastError() == ERROR_IO_PENDING {
                r = GetOverlappedResult(handle, &overlapped, &mut transferred, 1);
            }
            r
        };
        if ok == 0 {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!("Parsec VDD IOCTL 0x{code:08x} 失败"),
                user_action_hint: "请检查 Parsec VDD 驱动状态".to_owned(),
            });
        }
        Ok(out_val)
    }

    pub(super) fn amyuni_ioctl(code: u32, packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
        let path = first_device_interface_path(AMYUNI_USBMMIDD_GUID_U128).ok_or_else(|| {
            VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "未检测到 Amyuni usbmmidd_v2 在线接口".to_owned(),
                user_action_hint: "请安装 WHQL 签名 MttVDD 虚拟显示器驱动".to_owned(),
            }
        })?;
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_RW,
                SHARE_RW,
                ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE.0 as isize {
            let err = unsafe { GetLastError() };
            let kind = if err == ERROR_ACCESS_DENIED {
                VirtualDisplayDiagKind::ElevationRequired
            } else {
                VirtualDisplayDiagKind::DriverNotInstalled
            };
            return Err(VirtualDisplayDiagnostic {
                kind,
                message: format!("打开 Amyuni usbmmidd_v2 失败（错误码 {}）", err.0),
                user_action_hint: "请以管理员或系统服务运行".to_owned(),
            });
        }
        let _dev_guard = OwnedRawHandle(handle);
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                code,
                packet.as_ptr().cast::<c_void>(),
                packet.len() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: format!("Amyuni IOCTL 0x{code:08x} 失败"),
                user_action_hint: "Windows 11 24H2+ 建议改用 WHQL MttVDD 驱动".to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod sys_ioctl {
    use super::{VirtualDisplayDiagKind, VirtualDisplayDiagnostic};

    pub(super) fn parsec_ioctl(
        _code: u32,
        _in_buf: &[u8; 32],
    ) -> Result<u32, VirtualDisplayDiagnostic> {
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "非 Windows 平台不支持 Parsec IOCTL".to_owned(),
            user_action_hint: String::new(),
        })
    }

    pub(super) fn amyuni_ioctl(_code: u32, _packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "非 Windows 平台不支持 Amyuni IOCTL".to_owned(),
            user_action_hint: String::new(),
        })
    }
}
