//! MttVDD 可注入显示枚举/CCD 端口与真实 Windows 生产实现。
//!
//! @author kongweiguang

#[cfg(windows)]
use crate::error::InfraError;
use crate::platform::{
    virtual_display::{DisplayAdapterInfo, DisplayModeCandidate},
    win_idd_driver::VirtualDisplayMountMode,
    win_idd_mtt::MttVddOpError,
};

/// MttVDD 主机显示适配器枚举端口（可注入替身）。
pub trait MttVddDisplayEnumeratorPort: Send + Sync {
    /// 枚举当前宿主机全部显示适配器（保持系统枚举顺序，用于稳定的重排映射）。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError>;

    /// 查询指定显示输出支持的显示模式列表。
    fn supported_modes(
        &self,
        device_name: &str,
    ) -> Result<Vec<DisplayModeCandidate>, MttVddOpError>;
}

/// MttVDD 桌面路径激活/分离端口（CCD 操作，可注入替身）。
pub trait MttVddCcdPort: Send + Sync {
    /// 激活指定输出到目标分辨率/刷新率并完成模式回读校验；失败必须返回错误供事务回滚。
    fn activate(
        &self,
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(), MttVddOpError>;

    /// 从当前桌面分离指定虚拟输出路径；仅唯一活跃屏等防黑屏保护场景返回 `WouldBlackout`。
    fn detach(&self, device_name: &str) -> Result<(), MttVddOpError>;
}

/// 系统真实显示适配器枚举端口：只读查询，无显示副作用。
pub struct SystemMttVddDisplayEnumerator;

impl MttVddDisplayEnumeratorPort for SystemMttVddDisplayEnumerator {
    /// 枚举宿主显示适配器并转换为结构化错误。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_win::enumerate_host_display_adapters()
                .map_err(|err| MttVddOpError::IoFailure(format!("枚举宿主显示适配器失败：{err}")))
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    /// 查询指定输出支持模式。
    fn supported_modes(
        &self,
        device_name: &str,
    ) -> Result<Vec<DisplayModeCandidate>, MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_win::enumerate_supported_modes(device_name).map_err(
                |err| MttVddOpError::IoFailure(format!("枚举 {device_name} 支持模式失败：{err}")),
            )
        }
        #[cfg(not(windows))]
        {
            Err(MttVddOpError::IoFailure(format!(
                "非 Windows 平台无法枚举 {device_name} 的显示模式"
            )))
        }
    }
}

/// 真实 Windows CCD 桌面路径激活/分离端口。
pub struct SystemMttVddCcdPort;

/// 将基础设施显示错误映射为 MttVdd 结构化错误，保留类型化防黑屏/提权语义；
/// 仅 Windows 真实 CCD 操作路径调用，避免非 Windows 平台产生未使用死代码。
#[cfg(windows)]
fn map_ccd_infra_error(context: &str, err: InfraError) -> MttVddOpError {
    match err {
        InfraError::PermissionDenied { reason, .. } => MttVddOpError::ElevationRequired(reason),
        InfraError::WouldBlackout { reason } => MttVddOpError::WouldBlackout(reason),
        other => MttVddOpError::IoFailure(format!("{context}失败：{other}")),
    }
}

impl MttVddCcdPort for SystemMttVddCcdPort {
    /// 激活真实 Windows 虚拟输出并回读校验分辨率/刷新率，绝不把模式未生效误报为成功。
    fn activate(
        &self,
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(), MttVddOpError> {
        #[cfg(windows)]
        {
            use crate::platform::virtual_display_ccd::activate_windows_virtual_adapter;
            use crate::platform::virtual_display_win::{
                capture_host_topology_snapshot, enumerate_host_display_adapters,
                read_current_display_mode,
            };
            let adapters = enumerate_host_display_adapters()
                .map_err(|err| map_ccd_infra_error("枚举显示适配器", err))?;
            let adapter = adapters
                .into_iter()
                .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
                .ok_or_else(|| {
                    MttVddOpError::PnpFailed(format!(
                        "激活 MttVDD 输出 {device_name} 失败：实时适配器列表不存在该设备"
                    ))
                })?;
            let snapshot = capture_host_topology_snapshot()
                .map_err(|err| map_ccd_infra_error("采集显示拓扑快照", err))?;
            activate_windows_virtual_adapter(&adapter, &snapshot, width, height, refresh_hz, mode)
                .map_err(|err| map_ccd_infra_error("激活 MttVDD 显示输出", err))?;
            let actual = read_current_display_mode(device_name).ok_or_else(|| {
                MttVddOpError::PnpFailed(format!(
                    "激活 MttVDD 输出 {device_name} 后无法回读当前显示模式"
                ))
            })?;
            let (_, _, actual_w, actual_h, actual_hz, _) = actual;
            if actual_w != width || actual_h != height || actual_hz.abs_diff(refresh_hz) > 1 {
                return Err(MttVddOpError::PnpFailed(format!(
                    "MttVDD 输出 {device_name} 模式校验失败：期望 {width}x{height}@{refresh_hz}Hz，实际 {actual_w}x{actual_h}@{actual_hz}Hz"
                )));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (device_name, width, height, refresh_hz, mode);
            Err(MttVddOpError::PnpFailed(
                "当前非 Windows 平台不支持 CCD 虚拟显示输出激活".to_owned(),
            ))
        }
    }

    /// 分离真实 Windows 虚拟输出路径，类型化传递唯一显示防黑屏拒绝。
    fn detach(&self, device_name: &str) -> Result<(), MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_ccd::detach_windows_virtual_adapter(device_name)
                .map_err(|err| map_ccd_infra_error("分离 MttVDD 显示输出", err))
        }
        #[cfg(not(windows))]
        {
            let _ = device_name;
            Err(MttVddOpError::PnpFailed(
                "当前非 Windows 平台不支持 CCD 虚拟显示输出分离".to_owned(),
            ))
        }
    }
}
