//! Windows GDI/DXGI 显示适配器枚举、物理拓扑快照采集与 `dwFlags = 0` 内存态临时分辨率切换实现。
//!
//! 根因治本约束：
//! - 彻底废除注册表持久化标志：所有 `ChangeDisplaySettingsExW` 分辨率与高刷（60/90/120/144Hz）切换
//!   强制使用 `CDS_TYPE(0)`（`dwFlags = 0` 纯内存临时态），杜绝非提权写注册表失败与崩溃后永久污染用户注册表；
//! - 能力探测严格检查真实在线的 IddCx 管道（`\\.\pipe\MttVirtualDisplayPipe`）与在线 PnP 设备接口
//!   （SudoVDA / Parsec VDD / Amyuni），绝不凭磁盘残留的 `vdd_settings.xml` 误报可用。
//!
//! @author kongweiguang

use std::time::Duration;
#[cfg(windows)]
use std::{mem::size_of, time::Instant};

#[cfg(windows)]
use windows::{
    Win32::Graphics::Gdi::{
        CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER,
        DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
        DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW, EnumDisplaySettingsExW,
    },
    core::PCWSTR,
};

#[cfg(windows)]
use crate::platform::virtual_display::{
    DisplayModeCandidate, DisplayTopologyEntry, classify_virtual_driver, format_disp_change_error,
    pick_plugged_virtual_adapter, select_best_display_mode,
};
use crate::{
    error::InfraError,
    platform::virtual_display::{
        DisplayAdapterInfo, DisplayTopologySnapshot, rank_usable_virtual_adapters,
    },
};

/// Windows 宿主机当前在线可握手的 IddCx 虚拟屏驱动接口快照（不含任何磁盘残留 XML 猜测）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OnlineIddInterfaces {
    /// `\\.\pipe\MttVirtualDisplayPipe` 真实命名管道是否在线。
    pub mtt_vdd_pipe_online: bool,
    /// MttVDD 控制管道在线但当前令牌触发 `ERROR_ACCESS_DENIED`。
    pub mtt_vdd_pipe_access_denied: bool,
    /// SudoVDA（`SUDO_VDA_INTERFACE_GUID_U128`）PnP 设备接口是否在线。
    pub sudo_vda_online: bool,
    /// Parsec VDD PnP 设备接口是否在线。
    pub parsec_vdd_online: bool,
    /// Amyuni `usbmmidd_v2` PnP 设备接口是否在线。
    pub amyuni_vdd_online: bool,
    /// `Root\MttVDD` 已安装（含被空闲停用）且配置目录可写/配置有效，可随时通过 PnP 事务唤醒；
    /// 管道明确拒绝访问时 MUST 为假，避免掩盖权限受限状态。
    pub mtt_vdd_pnp_ready: bool,
    /// 查询 `Root\MttVDD` PnP 状态失败（错误已记录警告日志，不再静默当作 Missing）。
    pub mtt_vdd_pnp_query_failed: bool,
}

impl OnlineIddInterfaces {
    /// 判断是否存在至少一个真实在线且当前进程可直接主动握手的 IddCx 驱动接口。
    ///
    /// 设计约束与取舍：
    /// - `mtt_vdd_pipe_online` 仅在 `!mtt_vdd_pipe_access_denied` 时算可握手，杜绝管道拒绝访问却误报能力可用；
    /// - `sudo_vda_online` 在接入真实 SudoVDA IOCTL 插屏握手前不计入主动可握手接口，
    ///   仅当其已作为可用 GDI 显示适配器出现时由 `rank_usable_virtual_adapters` 承接，防止空壳误报 `Ready` 后点击超级屏报错。
    pub const fn has_any_connectable(&self) -> bool {
        (self.mtt_vdd_pipe_online && !self.mtt_vdd_pipe_access_denied)
            || (self.mtt_vdd_pnp_ready && !self.mtt_vdd_pipe_access_denied)
            || self.parsec_vdd_online
            || self.amyuni_vdd_online
    }

    /// 按驱动优先级返回首选在线可握手驱动的可读名称，供健康报告与 UI 卡片展示。
    ///
    /// 与 `has_any_connectable()` 保持严格一致：仅返回当前确实可主动握手的驱动标签，
    /// 排除无 IOCTL 握手的 `sudo_vda_online` 及权限被拒的 MttVDD 管道。
    pub const fn primary_driver_label(&self) -> Option<&'static str> {
        if (self.mtt_vdd_pipe_online || self.mtt_vdd_pnp_ready) && !self.mtt_vdd_pipe_access_denied
        {
            Some("Virtual Display Driver (MttVDD)")
        } else if self.parsec_vdd_online {
            Some("Parsec Virtual Display Adapter")
        } else if self.amyuni_vdd_online {
            Some("Amyuni Virtual Display (usbmmidd_v2)")
        } else {
            None
        }
    }
}

/// 纯函数综合评估虚拟显示器能力：仅当存在真实在线 IddCx 接口或可用虚拟显示适配器时返回 `true`。
///
/// 根因约束：严禁以磁盘文件（如残留 `C:\VirtualDisplayDriver\vdd_settings.xml`）作为可用依据。
pub fn evaluate_virtual_display_capability<F>(
    interfaces: OnlineIddInterfaces,
    adapters: &[DisplayAdapterInfo],
    is_usable: F,
) -> bool
where
    F: FnMut(&DisplayAdapterInfo) -> bool,
{
    interfaces.has_any_connectable()
        || !rank_usable_virtual_adapters(adapters, is_usable).is_empty()
}

/// 枚举当前宿主操作系统的全部显示适配器；非 Windows 平台返回空切片。
#[cfg(windows)]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    const MAX_ADAPTERS: u32 = 128;
    let mut adapters = Vec::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并设置准确大小 `cb`，`lpdevice` 传入 `None` 按索引枚举本机显示适配器。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        let device_string = utf16_null_terminated(&device.DeviceString);
        let device_id = utf16_null_terminated(&device.DeviceID);
        let flags = device.StateFlags.0;
        let active = (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) != 0;
        let primary = (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let mirroring_driver = (flags & DISPLAY_DEVICE_MIRRORING_DRIVER.0) != 0;
        let detected_virtual_driver = classify_virtual_driver(&device_string, &device_id);
        adapters.push(DisplayAdapterInfo {
            device_name,
            device_string,
            device_id,
            active,
            primary,
            mirroring_driver,
            detected_virtual_driver,
        });
    }
    Ok(adapters)
}

/// 非 Windows 平台当前无本地 Windows GDI 显示适配器枚举实现，返回空列表。
#[cfg(not(windows))]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    Ok(Vec::new())
}

/// 采集当前主机所有显示器的只读拓扑快照（分辨率、刷新率、坐标与主屏状态），供超级屏退出或崩溃时精确回滚。
#[cfg(windows)]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    let adapters = enumerate_host_display_adapters()?;
    let mut entries = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let mode = read_current_display_mode(&adapter.device_name);
        let (x, y, width, height, refresh_hz, bits_per_pel) = mode.unwrap_or_default();
        entries.push(DisplayTopologyEntry {
            device_name: adapter.device_name,
            device_string: adapter.device_string,
            device_id: adapter.device_id,
            active: adapter.active,
            primary: adapter.primary,
            position_x: x,
            position_y: y,
            width,
            height,
            refresh_hz,
            bits_per_pel,
            detected_virtual_driver: adapter.detected_virtual_driver,
        });
    }
    Ok(DisplayTopologySnapshot { entries })
}

/// 非 Windows 平台返回空拓扑快照。
#[cfg(not(windows))]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    Ok(DisplayTopologySnapshot {
        entries: Vec::new(),
    })
}

/// 枚举指定 Windows 显示设备支持的候选分辨率与刷新率列表。
#[cfg(windows)]
pub(crate) fn enumerate_supported_modes(
    device_name: &str,
) -> Result<Vec<DisplayModeCandidate>, InfraError> {
    const MAX_MODES: u32 = 2048;
    let wide_name = to_wide_null(device_name);
    let mut modes = Vec::new();
    for index in 0..MAX_MODES {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已清零并填充准确 `dmSize`。
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() {
            break;
        }
        if dm.dmPelsWidth == 0
            || dm.dmPelsHeight == 0
            || (dm.dmBitsPerPel > 0 && dm.dmBitsPerPel < 16)
        {
            continue;
        }
        // Win32 中 `dmDisplayFrequency` 为 0 或 1 表示驱动硬件默认刷新率，归一化为 60Hz 避免菜单展示 `@0Hz`/`@1Hz` 或误入窗口自适应匹配。
        let refresh_hz = match u16::try_from(dm.dmDisplayFrequency) {
            Ok(hz) if hz > 1 => hz,
            _ => 60,
        };
        let candidate = DisplayModeCandidate {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz,
            bits_per_pel: dm.dmBitsPerPel,
        };
        if !modes.contains(&candidate) {
            modes.push(candidate);
        }
    }
    Ok(modes)
}

/// 探测单个 Windows 虚拟显示适配器当前是否已挂载桌面或已暴露有效显示模式。
#[cfg(windows)]
pub(crate) fn is_windows_virtual_adapter_usable(adapter: &DisplayAdapterInfo) -> bool {
    if adapter.mirroring_driver || adapter.detected_virtual_driver.is_none() {
        return false;
    }
    if adapter.active {
        return true;
    }
    enumerate_supported_modes(&adapter.device_name)
        .map(|modes| !modes.is_empty())
        .unwrap_or(false)
}

/// 非 Windows 平台无 Windows 虚拟显示适配器可用性探测。
#[cfg(not(windows))]
pub(crate) fn is_windows_virtual_adapter_usable(_adapter: &DisplayAdapterInfo) -> bool {
    false
}

/// 只读探测当前 Windows 宿主机是否具备可握手激活的 IddCx 虚拟屏驱动或已就绪虚拟显示输出。
#[cfg(windows)]
pub(crate) fn has_usable_windows_virtual_display() -> bool {
    let interfaces = probe_online_idd_interfaces();
    if interfaces.has_any_connectable() {
        return true;
    }
    enumerate_host_display_adapters()
        .map(|adapters| {
            evaluate_virtual_display_capability(
                interfaces,
                &adapters,
                is_windows_virtual_adapter_usable,
            )
        })
        .unwrap_or(false)
}

/// 只读探测当前主机所有真实在线的 IddCx 虚拟屏驱动接口（MttVDD 命名管道 / SudoVDA / Parsec VDD / Amyuni PnP 接口）。
///
/// 根因修复：彻底移除对 `C:\VirtualDisplayDriver\vdd_settings.xml` 的文件存在性判断，
/// 改用 Win32 `WaitNamedPipeW` 与 `CM_Get_Device_Interface_List_SizeW(..., PRESENT)` 核验驱动真实在线态，
/// 彻底消除卸载驱动后残留 XML 文件导致永久误报支持虚拟屏的 Bug。
#[cfg(windows)]
pub fn probe_online_idd_interfaces() -> OnlineIddInterfaces {
    use windows::{
        Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SEM_TIMEOUT, GetLastError},
        core::GUID,
    };

    use crate::platform::{
        win_idd_driver::{
            AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128, SUDO_VDA_INTERFACE_GUID_U128,
        },
        win_idd_mtt::MTT_VDD_PIPE_PATH,
    };

    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Get_Device_Interface_List_SizeW(
            len: *mut u32,
            interface_class_guid: *const GUID,
            device_id: *const u16,
            flags: u32,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WaitNamedPipeW(named_pipe_name: *const u16, timeout_ms: u32) -> i32;
    }

    let (mtt_vdd_pipe_online, mtt_vdd_pipe_access_denied) = {
        let wide_pipe = to_wide_null(MTT_VDD_PIPE_PATH);
        // SAFETY: `wide_pipe` 以 NUL 结尾，传入极短超时（1ms）仅探测命名管道服务端是否真实在线，不阻塞也不打开句柄。
        let ok = unsafe { WaitNamedPipeW(wide_pipe.as_ptr(), 1) };
        if ok != 0 {
            (true, false)
        } else {
            let err = unsafe { GetLastError() };
            if err == ERROR_SEM_TIMEOUT {
                (true, false)
            } else if err == ERROR_ACCESS_DENIED {
                (true, true)
            } else {
                (false, false)
            }
        }
    };

    let has_pnp_interface = |raw_guid: u128| -> bool {
        let guid = GUID::from_u128(raw_guid);
        let mut len = 0u32;
        // SAFETY: 只读查询 PnP 在线（`CM_GET_DEVICE_INTERFACE_LIST_PRESENT = 0`）设备接口列表字符长度。
        let rc =
            unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &guid, std::ptr::null(), 0) };
        rc == 0 && len > 1
    };

    let (mtt_vdd_pnp_ready, mtt_vdd_pnp_query_failed) = {
        use crate::platform::{
            win_idd_mtt::MTT_VDD_DEFAULT_XML_PATH,
            win_mtt_pnp::{
                MTT_VDD_HARDWARE_ID, MttVddPnpPort, MttVddPnpState, WindowsMttVddPnpPort,
            },
        };
        match WindowsMttVddPnpPort.query_state(MTT_VDD_HARDWARE_ID) {
            Ok(state) => {
                let ready = !mtt_vdd_pipe_access_denied
                    && matches!(state, MttVddPnpState::Disabled | MttVddPnpState::Enabled)
                    && crate::platform::win_mtt_settings::mtt_vdd_config_is_ready(
                        std::path::Path::new(MTT_VDD_DEFAULT_XML_PATH),
                    );
                (ready, false)
            }
            Err(err) => {
                tracing::warn!(%err, "查询 Root\\MttVDD PnP 设备状态失败");
                (false, true)
            }
        }
    };

    OnlineIddInterfaces {
        mtt_vdd_pipe_online,
        mtt_vdd_pipe_access_denied,
        sudo_vda_online: has_pnp_interface(SUDO_VDA_INTERFACE_GUID_U128),
        parsec_vdd_online: has_pnp_interface(PARSEC_VDD_ADAPTER_GUID_U128),
        amyuni_vdd_online: has_pnp_interface(AMYUNI_USBMMIDD_GUID_U128),
        mtt_vdd_pnp_ready,
        mtt_vdd_pnp_query_failed,
    }
}

/// 非 Windows 平台无本地 Windows IddCx 驱动接口，返回全离线快照。
#[cfg(not(windows))]
pub fn probe_online_idd_interfaces() -> OnlineIddInterfaces {
    OnlineIddInterfaces::default()
}

/// 只读检查系统是否存在真实在线的 MttVDD 管道或 SudoVDA / Parsec VDD / Amyuni `usbmmidd_v2` 在线 PnP 接口。
#[cfg(windows)]
#[allow(dead_code)]
fn has_connectable_idd_interface() -> bool {
    probe_online_idd_interfaces().has_any_connectable()
}

/// 在已附着桌面的虚拟或物理显示器上使用强制 `dwFlags = 0`（内存临时态）切换分辨率与刷新率（支持 60/90/120/144Hz），
/// 并回读 `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 返回 Windows 实际生效的 `(width, height)`。
///
/// 设计铁律：严禁传入注册表持久化标志，保证临时远控分辨率仅驻留内存，绝不污染 Windows 注册表；
/// MttVDD 的配置热重载已统一改为 PnP 启停事务并在调用前等待新适配器就绪，因此这里不再需要
/// 猜测驱动异步重载窗口的延时重试，仅做一次有界模式表等待后切换并回读校准。
#[cfg(windows)]
pub(crate) fn apply_in_memory_display_mode(
    device_name: &str,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(u32, u32), InfraError> {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Threading::{CreateEventW, WaitForSingleObject},
    };

    let wait_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() };
    let wait_ms = |ms: u32| {
        if let Some(ev) = wait_event {
            // SAFETY: 内核事件永不触发，最多等待 `ms` 毫秒供驱动模式表完成异步刷新。
            let _ = unsafe { WaitForSingleObject(ev, ms) };
        } else {
            std::thread::sleep(Duration::from_millis(u64::from(ms)));
        }
    };

    let mode_deadline = Instant::now() + Duration::from_millis(500);
    let mut supported = enumerate_supported_modes(device_name)?;
    while !supported
        .iter()
        .any(|m| m.width == width && m.height == height)
        && Instant::now() < mode_deadline
    {
        wait_ms(50);
        supported = enumerate_supported_modes(device_name)?;
    }

    let chosen = select_best_display_mode(&supported, width, height, refresh_hz).unwrap_or(
        DisplayModeCandidate {
            width,
            height,
            refresh_hz: refresh_hz.max(60),
            bits_per_pel: 32,
        },
    );

    let wide_name = to_wide_null(device_name);
    let dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: chosen.width,
        dmPelsHeight: chosen.height,
        dmDisplayFrequency: u32::from(chosen.refresh_hz.max(30)),
        dmBitsPerPel: if chosen.bits_per_pel >= 16 {
            chosen.bits_per_pel
        } else {
            32
        },
        dmFields: DEVMODE_FIELD_FLAGS(
            DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_DISPLAYFREQUENCY.0 | DM_BITSPERPEL.0,
        ),
        ..Default::default()
    };

    let apply_once = || -> Result<(), InfraError> {
        // SAFETY: 强制 `CDS_TYPE(0)`（`dwFlags = 0`），仅修改当前会话内存态分辨率与刷新率，零注册表写入。
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if rc != DISP_CHANGE_SUCCESSFUL {
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "In-memory switch of virtual display {device_name} to {}x{}@{}Hz failed: {}",
                    chosen.width,
                    chosen.height,
                    chosen.refresh_hz,
                    format_disp_change_error(rc.0)
                ),
            });
        }
        Ok(())
    };

    let res = (|| -> Result<(u32, u32), InfraError> {
        apply_once()?;
        let applied = read_current_display_mode(device_name)
            .filter(|&(_, _, w, h, _, _)| w > 0 && h > 0)
            .map(|(_, _, w, h, _, _)| (w, h))
            .unwrap_or((chosen.width, chosen.height));
        Ok(applied)
    })();

    if let Some(ev) = wait_event
        && !ev.is_invalid()
    {
        // SAFETY: 配对关闭临时内核等待事件句柄。
        let _ = unsafe { CloseHandle(HANDLE(ev.0)) };
    }
    res
}

/// 在 IddCx 驱动完成管道/IOCTL 插屏握手后，有界等待 Windows PnP 将新虚拟屏挂载到桌面并返回该适配器。
///
/// 根因修复：接收刚完成插屏握手的协议标识 `preferred_selector`，优先匹配对应协议族的新适配器，
/// 避免多套虚拟屏驱动并存时把其他驱动的既有空闲适配器错配到本次插屏槽位。
#[cfg(windows)]
pub(crate) fn wait_for_plugged_virtual_adapter(
    previously_claimed: &[String],
    preferred_selector: Option<&str>,
    timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Threading::{CreateEventW, WaitForSingleObject},
    };

    let deadline = Instant::now() + timeout;
    // SAFETY: 创建未命名手动重置内核事件用于有界内核等待，等待结束后立即关闭句柄。
    let wait_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() };
    let res = loop {
        let adapters = enumerate_host_display_adapters()?;
        if let Some(found) = pick_plugged_virtual_adapter(
            &adapters,
            is_windows_virtual_adapter_usable,
            previously_claimed,
            preferred_selector,
            false,
        ) {
            break Ok(found);
        }
        if Instant::now() >= deadline {
            if let Some(found) = pick_plugged_virtual_adapter(
                &adapters,
                is_windows_virtual_adapter_usable,
                previously_claimed,
                preferred_selector,
                true,
            ) {
                break Ok(found);
            }
            break Err(InfraError::VirtualDisplay {
                reason: "The IddCx driver accepted the plug-in command, but Windows did not enumerate a usable virtual display output within the timeout (if you use the old usbmmidd_v2 on Windows 11 24H2+, switch to the WHQL-signed MttVDD driver)".to_owned(),
            });
        }
        if let Some(ev) = wait_event {
            // SAFETY: 内核事件永不触发，最多等待 40ms 让出时间片供 PnP 完成 `IddCxMonitorArrival`。
            let _ = unsafe { WaitForSingleObject(ev, 40) };
        }
    };
    if let Some(ev) = wait_event
        && !ev.is_invalid()
    {
        // SAFETY: 配对关闭临时内核等待事件句柄。
        let _ = unsafe { CloseHandle(HANDLE(ev.0)) };
    }
    res
}

/// 非 Windows 平台不支持等待 IddCx PnP 插屏。
#[cfg(not(windows))]
pub(crate) fn wait_for_plugged_virtual_adapter(
    _previously_claimed: &[String],
    _preferred_selector: Option<&str>,
    _timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "This operating system does not support mounting Windows IddCx virtual displays"
            .to_owned(),
    })
}

/// 读取单个显示设备的当前运行模式（位置、分辨率、刷新率与色深）。
#[cfg(windows)]
pub(crate) fn read_current_display_mode(
    device_name: &str,
) -> Option<(i32, i32, u32, u32, u16, u32)> {
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充正确大小。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: `dmPosition` 属于 `DEVMODEW` 显示分支成员，调用 `EnumDisplaySettingsExW` 后该分支有效。
    let (x, y) = unsafe {
        (
            dm.Anonymous1.Anonymous2.dmPosition.x,
            dm.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    let hz = u16::try_from(dm.dmDisplayFrequency).unwrap_or(60);
    Some((x, y, dm.dmPelsWidth, dm.dmPelsHeight, hz, dm.dmBitsPerPel))
}

/// 将 Win32 定长 UTF-16 缓冲截取至首个 NUL 终止符并解码为 Rust `String`。
#[cfg(windows)]
pub(crate) fn utf16_null_terminated(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
