//! Windows MttVDD `Root\MttVDD` PnP 设备节点控制端口（SetupAPI 严格硬件 ID 匹配 + 真实 devnode 状态 + 属性页启停）。
//!
//! 根因设计：
//! - MttVDD 26.12.3 的旧版管道重载指令是确定的空操作，且 `<count>0</count>` 在设备启用时
//!   会被驱动钳制为 1；真正可靠的重载路径是 `DIF_PROPERTYCHANGE` 对 `Root\MttVDD` 执行
//!   `DICS_DISABLE` / `DICS_ENABLE`，让设备重新走 `FinishInit` 读取 `vdd_settings.xml`；
//! - 设备匹配只接受 `SPDRP_HARDWAREID` 中与 `Root\MttVDD` 大小写不敏感精确相等的项，
//!   绝不按“Virtual Display Driver”友好名称模糊匹配，避免误停其它虚拟显示驱动；
//! - 启用态由 `CM_Get_DevNode_Status` 的 `DN_STARTED`/`DN_HAS_PROBLEM` 与 `CM_PROB_DISABLED` 判定，
//!   不再把未启动或带故障码的设备误判为 Enabled，也绝不对这类设备跳过 `DICS_ENABLE`；
//! - 所有 Win32 失败按权威错误码统一转换为结构化 `ElevationRequired` / `PnpFailed`，无静默忽略。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::platform::win_idd_mtt::MttVddOpError;

/// MttVDD Root 设备节点的 PnP 状态摘要。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum MttVddPnpState {
    /// 宿主机不存在严格匹配硬件 ID 的 MttVDD 设备节点。
    #[default]
    Missing,
    /// 设备节点存在但已被 `DICS_DISABLE` 停用（问题码 `CM_PROB_DISABLED`）。
    Disabled,
    /// 设备节点存在但未启动或带非禁用类问题码，需要执行 `DICS_ENABLE` 修复启动。
    Problem,
    /// 设备节点真实启动且无问题码。
    Enabled,
}

impl MttVddPnpState {
    /// 判断设备节点是否已安装（含停用与故障态），供健康探测与回滚判定使用。
    pub const fn is_installed(self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// 枚举到的单个 MttVDD PnP 设备条目。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MttVddPnpDevice {
    /// 严格的硬件 ID（如 `Root\MttVDD`）。
    pub hardware_id: String,
    pub state: MttVddPnpState,
}

/// MttVDD PnP 设备节点控制端口：可注入测试替身以零副作用验证生命周期。
pub trait MttVddPnpPort: Send + Sync {
    /// 枚举本机严格匹配 MttVDD 硬件 ID 的设备节点及状态。
    fn enumerate_devices(&self) -> Result<Vec<MttVddPnpDevice>, MttVddOpError>;

    /// 查询指定硬件 ID 设备节点的聚合状态（不存在/停用/故障/启用）。
    fn query_state(&self, hardware_id: &str) -> Result<MttVddPnpState, MttVddOpError>;

    /// 通过 `DIF_PROPERTYCHANGE` + `DICS_ENABLE/DICS_DISABLE` 切换设备节点启用状态。
    fn set_enabled(&self, hardware_id: &str, enabled: bool) -> Result<(), MttVddOpError>;
}

/// 默认 MttVDD 硬件 ID（用于枚举时严格匹配）。
pub const MTT_VDD_HARDWARE_ID: &str = r"Root\MttVDD";

/// Win32 devnode 状态位与问题码（与 cfgmgr32.h 保持稳定数值一致，供跨平台纯函数测试）。
const DN_STARTED_BIT: u32 = 0x0000_0008;
const DN_HAS_PROBLEM_BIT: u32 = 0x0000_0400;
const CM_PROB_DISABLED_CODE: u32 = 22;

/// 权威 Win32 提权错误码集合：访问拒绝、要求提权、缺少特权。
const ERROR_ACCESS_DENIED_CODE: u32 = 5;
const ERROR_ELEVATION_REQUIRED_CODE: u32 = 740;
const ERROR_PRIVILEGE_NOT_HELD_CODE: u32 = 1314;

/// 判断 Win32 错误码是否应归类为需要管理员/服务权限的 `ElevationRequired`。
pub fn is_mtt_pnp_elevation_code(code: u32) -> bool {
    matches!(
        code,
        ERROR_ACCESS_DENIED_CODE | ERROR_ELEVATION_REQUIRED_CODE | ERROR_PRIVILEGE_NOT_HELD_CODE
    )
}

/// 依据 `CM_Get_DevNode_Status` 返回的状态位与问题码判定真实设备运行态。
///
/// 只有真实启动（`DN_STARTED`）且无问题码（`DN_HAS_PROBLEM` 清零）才是 `Enabled`；
/// 已停用设备明确带 `CM_PROB_DISABLED` 才是 `Disabled`，其余未启动/故障态均为 `Problem`。
pub fn classify_mtt_devnode_status(status_bits: u32, problem: u32) -> MttVddPnpState {
    let started = status_bits & DN_STARTED_BIT != 0;
    let has_problem = status_bits & DN_HAS_PROBLEM_BIT != 0;
    if started && !has_problem {
        MttVddPnpState::Enabled
    } else if has_problem && problem == CM_PROB_DISABLED_CODE {
        MttVddPnpState::Disabled
    } else {
        MttVddPnpState::Problem
    }
}

#[cfg(windows)]
mod windows_pnp {
    use std::mem::size_of;

    use windows::{
        Win32::{
            Devices::DeviceAndDriverInstallation::{
                CM_DEVNODE_STATUS_FLAGS, CM_Get_DevNode_Status, CM_LOCATE_DEVNODE_NORMAL,
                CM_Locate_DevNodeW, CM_PROB, CONFIGRET, CR_ACCESS_DENIED, CR_SUCCESS, DICS_DISABLE,
                DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE, DIGCF_PRESENT, HDEVINFO,
                SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS, SPDRP_HARDWAREID,
                SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
                SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
                SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
            },
            Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS},
        },
        core::{GUID, PCWSTR},
    };

    use super::{
        MTT_VDD_HARDWARE_ID, MttVddOpError, MttVddPnpDevice, MttVddPnpPort, MttVddPnpState,
        classify_mtt_devnode_status, is_mtt_pnp_elevation_code,
    };

    /// Display 设备类 GUID：`{4D36E968-E325-11CE-BFC1-08002BE10318}`。
    const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_u128(0x4d36_e968_e325_11ce_bfc1_0800_2be1_0318);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum RuntimeDeviceState {
        Enabled,
        Disabled,
        Problem,
    }

    impl RuntimeDeviceState {
        fn aggregate(self) -> MttVddPnpState {
            match self {
                Self::Enabled => MttVddPnpState::Enabled,
                Self::Disabled => MttVddPnpState::Disabled,
                Self::Problem => MttVddPnpState::Problem,
            }
        }
    }

    struct OwnedDevInfoSet(HDEVINFO);
    impl Drop for OwnedDevInfoSet {
        /// 配对释放 SetupAPI 设备信息集句柄，杜绝早退泄漏。
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `SetupDiGetClassDevsW` 创建且仅此处唯一释放。
                let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
            }
        }
    }

    /// 从权威 Win32 错误码分类提权需求或 PnP 失败；绝不读取可能已被覆盖的 `GetLastError`。
    fn pnp_error(context: &str, err: windows::core::Error) -> MttVddOpError {
        let code = err.code().0 as u32 & 0xFFFF;
        let detail = format!("{context} failed (Win32 error code {code}): {err}");
        if is_mtt_pnp_elevation_code(code) {
            MttVddOpError::ElevationRequired(format!(
                "{detail}; run as administrator or start the NNDesk Windows system service"
            ))
        } else {
            MttVddOpError::PnpFailed(detail)
        }
    }

    /// 将 cfgmgr32 `CONFIGRET` 失败转换为结构化错误。
    fn configret_error(context: &str, rc: CONFIGRET) -> MttVddOpError {
        let detail = format!("{context} failed (CONFIGRET {})", rc.0);
        if rc == CR_ACCESS_DENIED {
            MttVddOpError::ElevationRequired(format!(
                "{detail}; run as administrator or start the NNDesk Windows system service"
            ))
        } else {
            MttVddOpError::PnpFailed(detail)
        }
    }

    /// 读取设备 `SPDRP_HARDWAREID` 多字符串属性，严格匹配目标硬件 ID；读取失败显式报错。
    fn device_matches_hwid(
        dev_info: HDEVINFO,
        dev_data: &SP_DEVINFO_DATA,
        target: &str,
    ) -> Result<bool, MttVddOpError> {
        let mut required = 0u32;
        // SAFETY: 先查询属性字节长度；失败时按需要大小分配后读取。
        let first = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                dev_data,
                SPDRP_HARDWAREID,
                None,
                None,
                Some(&mut required),
            )
        };
        if let Err(err) = first {
            let code = err.code().0 as u32 & 0xFFFF;
            if code != ERROR_INSUFFICIENT_BUFFER.0 {
                return Err(pnp_error("Reading the MttVDD hardware ID property", err));
            }
        }
        if required < 2 {
            return Ok(false);
        }
        let mut buf = vec![0u8; required as usize];
        // SAFETY: `buf` 长度严格匹配首次查询的 `required` 字节数。
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                dev_data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                Some(&mut required),
            )
        }
        .map_err(|err| pnp_error("Reading the MttVDD hardware ID property", err))?;
        let units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        Ok(units
            .split(|&ch| ch == 0)
            .filter(|slice| !slice.is_empty())
            .any(|slice| String::from_utf16_lossy(slice).eq_ignore_ascii_case(target)))
    }

    /// 用 `CM_Locate_DevNodeW` + `CM_Get_DevNode_Status` 查询设备真实运行态，任何失败都显式上抛。
    fn device_runtime_state(
        dev_info: HDEVINFO,
        dev_data: &SP_DEVINFO_DATA,
    ) -> Result<RuntimeDeviceState, MttVddOpError> {
        let mut required = 0u32;
        let first =
            unsafe { SetupDiGetDeviceInstanceIdW(dev_info, dev_data, None, Some(&mut required)) };
        if let Err(err) = first {
            let code = err.code().0 as u32 & 0xFFFF;
            if code != ERROR_INSUFFICIENT_BUFFER.0 {
                return Err(pnp_error("Reading the MttVDD device instance ID", err));
            }
        }
        if required < 2 {
            return Err(MttVddOpError::PnpFailed(
                "Reading the MttVDD device instance ID returned an empty buffer".to_owned(),
            ));
        }
        let mut instance = vec![0u16; required as usize];
        unsafe {
            SetupDiGetDeviceInstanceIdW(
                dev_info,
                dev_data,
                Some(&mut instance),
                Some(&mut required),
            )
        }
        .map_err(|err| pnp_error("Reading the MttVDD device instance ID", err))?;
        if let Some(last) = instance.last_mut()
            && *last != 0
        {
            *last = 0;
        }
        let mut devinst = 0u32;
        // SAFETY: `instance` 为 NUL 结尾 UTF-16 设备实例 ID，输出指针有效。
        let locate_rc = unsafe {
            CM_Locate_DevNodeW(
                &mut devinst,
                PCWSTR(instance.as_ptr()),
                CM_LOCATE_DEVNODE_NORMAL,
            )
        };
        if locate_rc != CR_SUCCESS {
            return Err(configret_error(
                "Locating the MttVDD device node",
                locate_rc,
            ));
        }
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        // SAFETY: `devinst` 来自成功定位的设备节点，状态/问题码输出指针有效。
        let status_rc = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) };
        if status_rc != CR_SUCCESS {
            return Err(configret_error(
                "Querying the MttVDD device node status",
                status_rc,
            ));
        }
        let state = classify_mtt_devnode_status(status.0, problem.0);
        Ok(match state {
            MttVddPnpState::Enabled => RuntimeDeviceState::Enabled,
            MttVddPnpState::Disabled => RuntimeDeviceState::Disabled,
            MttVddPnpState::Problem => RuntimeDeviceState::Problem,
            MttVddPnpState::Missing => RuntimeDeviceState::Problem,
        })
    }

    /// 枚举 Display 类中严格匹配目标硬件 ID 的设备节点及真实运行态。
    fn matching_devices(
        target_hwid: &str,
    ) -> Result<(OwnedDevInfoSet, Vec<(SP_DEVINFO_DATA, RuntimeDeviceState)>), MttVddOpError> {
        // SAFETY: 只读枚举当前存在的 Display 设备类（包含已停用节点），不修改系统设备状态。
        let dev_info = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT,
            )
        }
        .map_err(|err| pnp_error("Enumerating the Display device info set", err))?;
        let set = OwnedDevInfoSet(dev_info);
        let mut matches = Vec::new();
        let mut index = 0u32;
        loop {
            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: 按索引遍历设备信息集，遇到 `ERROR_NO_MORE_ITEMS` 结束。
            if let Err(err) = unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut dev_data) } {
                let code = err.code().0 as u32 & 0xFFFF;
                if code != ERROR_NO_MORE_ITEMS.0 {
                    return Err(pnp_error("Iterating the Display device nodes", err));
                }
                break;
            }
            index = index.saturating_add(1);
            if device_matches_hwid(set.0, &dev_data, target_hwid)? {
                let state = device_runtime_state(set.0, &dev_data)?;
                matches.push((dev_data, state));
            }
        }
        Ok((set, matches))
    }

    /// 真实 Windows SetupAPI 实现的 `MttVddPnpPort`。
    #[derive(Default)]
    pub struct WindowsMttVddPnpPort;

    impl MttVddPnpPort for WindowsMttVddPnpPort {
        /// 枚举本机严格匹配 `Root\MttVDD` 的设备节点及真实状态。
        fn enumerate_devices(&self) -> Result<Vec<MttVddPnpDevice>, MttVddOpError> {
            let (_set, matches) = matching_devices(MTT_VDD_HARDWARE_ID)?;
            Ok(matches
                .into_iter()
                .map(|(_, state)| MttVddPnpDevice {
                    hardware_id: MTT_VDD_HARDWARE_ID.to_owned(),
                    state: state.aggregate(),
                })
                .collect())
        }

        /// 查询目标硬件 ID 设备节点聚合状态：无匹配=Missing，全部停用=Disabled，全部启动=Enabled，其余=Problem。
        fn query_state(&self, hardware_id: &str) -> Result<MttVddPnpState, MttVddOpError> {
            let (_set, matches) = matching_devices(hardware_id)?;
            if matches.is_empty() {
                return Ok(MttVddPnpState::Missing);
            }
            if matches
                .iter()
                .all(|(_, state)| *state == RuntimeDeviceState::Disabled)
            {
                Ok(MttVddPnpState::Disabled)
            } else if matches
                .iter()
                .all(|(_, state)| *state == RuntimeDeviceState::Enabled)
            {
                Ok(MttVddPnpState::Enabled)
            } else {
                Ok(MttVddPnpState::Problem)
            }
        }

        /// 对每个严格匹配的 MttVDD 设备节点执行 `DIF_PROPERTYCHANGE` 全局启停；
        /// 仅真实启用态跳过启用、仅真实停用态跳过停用，故障/未启动节点一律执行修复启停。
        fn set_enabled(&self, hardware_id: &str, enabled: bool) -> Result<(), MttVddOpError> {
            let (set, matches) = matching_devices(hardware_id)?;
            if matches.is_empty() {
                return Err(MttVddOpError::PipeUnavailable(format!(
                    "No MttVDD display device node with hardware ID {hardware_id} was found"
                )));
            }
            for (dev_data, state) in matches {
                let already_desired = matches!(
                    (enabled, state),
                    (true, RuntimeDeviceState::Enabled) | (false, RuntimeDeviceState::Disabled)
                );
                if already_desired {
                    continue;
                }
                let params = SP_PROPCHANGE_PARAMS {
                    ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                        cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                        InstallFunction: DIF_PROPERTYCHANGE,
                    },
                    StateChange: if enabled { DICS_ENABLE } else { DICS_DISABLE },
                    Scope: DICS_FLAG_GLOBAL,
                    HwProfile: 0,
                };
                // SAFETY: `params` 大小与类型严格匹配 SetupAPI 约定，作用于匹配的设备节点。
                unsafe {
                    SetupDiSetClassInstallParamsW(
                        set.0,
                        Some(&dev_data),
                        Some(&params.ClassInstallHeader),
                        size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                    )
                }
                .map_err(|err| {
                    pnp_error("Setting the MttVDD PnP property change parameters", err)
                })?;
                // SAFETY: 在已设置属性变更参数后调用类安装器执行 DICS_ENABLE / DICS_DISABLE。
                unsafe { SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(&dev_data)) }
                    .map_err(|err| {
                        let action = if enabled { "Enabling" } else { "Disabling" };
                        pnp_error(&format!("{action} the MttVDD display device node"), err)
                    })?;
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_pnp::WindowsMttVddPnpPort;

/// 非 Windows 平台的占位端口：显式报告 PnP 不可用，避免静默假成功。
#[cfg(not(windows))]
#[derive(Default)]
pub struct WindowsMttVddPnpPort;

#[cfg(not(windows))]
impl MttVddPnpPort for WindowsMttVddPnpPort {
    fn enumerate_devices(&self) -> Result<Vec<MttVddPnpDevice>, MttVddOpError> {
        Err(MttVddOpError::PnpFailed(
            "MttVDD PnP device control is not supported on non-Windows platforms".to_owned(),
        ))
    }

    fn query_state(&self, _hardware_id: &str) -> Result<MttVddPnpState, MttVddOpError> {
        Err(MttVddOpError::PnpFailed(
            "MttVDD PnP device control is not supported on non-Windows platforms".to_owned(),
        ))
    }

    fn set_enabled(&self, _hardware_id: &str, _enabled: bool) -> Result<(), MttVddOpError> {
        Err(MttVddOpError::PnpFailed(
            "MttVDD PnP device control is not supported on non-Windows platforms".to_owned(),
        ))
    }
}
