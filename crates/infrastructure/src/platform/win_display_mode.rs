//! Windows 物理显示器分辨率精准匹配、系统 DPI 缩放换算、按分辨率最适 DPI 持久化记忆与恢复注册表。
//!
//! 根因治本说明：
//! - 修复过去 `select_closest_physical_mode` 在物理屏 EDID 不含目标尺寸（如任意窗口尺寸或笔记本单模式 eDP 内屏）时
//!   无条件吸附回原分辨率并返回“假成功”的缺陷：不匹配时返回 `None` 并明确告知上层需走虚拟屏/超级屏适配；
//! - 支持按每档分辨率持久化记忆最适 DPI（例如 `3840x2160` 默认匹配/记忆 `150%`，切回 `2560x1440` 恢复 `100%`）。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::ports::system::DisplayModeDescriptor;
use serde::{Deserialize, Serialize};

pub use crate::platform::{
    virtual_display_state::{DeviceSettingEntry, DisplayRestoreSnapshot, DisplayRestoreTracker},
    win_display_dpi_state::{
        PHYSICAL_DPI_STATE_FILENAME, PHYSICAL_DPI_STATE_SCHEMA_VERSION, PersistedPhysicalDpiEntry,
        PersistedPhysicalDpiState, PhysicalDpiRecoveryStore, PhysicalDpiRestoreReport,
        physical_display_dpi_state_path, resolve_default_physical_dpi_state_path,
    },
};
use crate::{
    error::InfraError,
    platform::virtual_display::DisplayModeCandidate,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 最小对外展示分辨率宽/高阈值，过滤陈旧 640x480 等不可用桌面档位。
const MIN_EXPOSED_DISPLAY_WIDTH: u32 = 800;
const MIN_EXPOSED_DISPLAY_HEIGHT: u32 = 600;

/// 物理显示器模式不匹配时的专用 `InfraError::Unsupported.feature` 标识，明确通知上层启用虚拟屏/超级屏适配。
pub const PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE: &str = "physical_display_mode_mismatch";

/// 按每档分辨率持久化记忆最适 DPI 的文件名。
pub const DISPLAY_DPI_MEMORY_FILENAME: &str = "display_dpi_memory.json";

/// Windows 系统标准 DPI 缩放百分比阶梯表（与 CCD 相对缩放索引一一对应）。
pub const WINDOWS_DPI_SCALE_TABLE: [u16; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 面向远控控制中心主推的 5 档常用 DPI 缩放比例（`100%..=200%`）。
pub const COMMON_WINDOWS_DPI_SCALES: [u16; 5] = [100, 125, 150, 175, 200];

/// 判断错误是否表示物理屏 EDID 不支持目标尺寸、需要上层自动回退至虚拟屏/超级屏适配。
pub fn requires_virtual_display_fallback(err: &InfraError) -> bool {
    matches!(
        err,
        InfraError::Unsupported { feature, .. } if *feature == PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE
    )
}

/// 按目标分辨率像素密度计算默认推荐的系统 DPI 缩放比例（按长短边对称判断，横屏 `3840x2160` 与竖屏 `2160x3840` 均推荐 `150%`，竖屏 2K `1440x2560` 保持 `100%`）。
pub const fn recommended_dpi_for_resolution(width: u32, height: u32) -> u16 {
    let (long_edge, short_edge) = if width >= height {
        (width, height)
    } else {
        (height, width)
    };
    if long_edge >= 5120 && short_edge >= 2880 {
        200
    } else if long_edge >= 3840 && short_edge >= 2160 {
        150
    } else if long_edge >= 2880 && short_edge >= 1800 {
        125
    } else {
        100
    }
}

/// 按每档分辨率（`"<width>x<height>"`）记忆最适系统 DPI 缩放百分比的纯状态结构，支持原子 JSON 持久化。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResolutionDpiMemory {
    pub schema_version: u32,
    pub per_resolution_scale: BTreeMap<String, u16>,
}

impl ResolutionDpiMemory {
    /// 构造空的按分辨率 DPI 记忆表。
    pub fn new() -> Self {
        Self {
            schema_version: 1,
            per_resolution_scale: BTreeMap::new(),
        }
    }

    /// 从磁盘文件加载分辨率 DPI 记忆表；文件不存在时返回空表。
    pub fn load_from_path(path: &Path) -> Result<Self, InfraError> {
        ensure_regular_or_missing(path)?;
        let raw = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::new()),
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Reading the resolution DPI memory table",
                    err,
                ));
            }
        };
        serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
            path: path.display().to_string(),
            reason: format!("Failed to parse the resolution DPI memory table: {err}"),
        })
    }

    /// 将当前分辨率 DPI 记忆表原子落盘至指定路径。
    pub fn save_to_path(&self, path: &Path) -> Result<(), InfraError> {
        let mut normalized = self.clone();
        normalized.schema_version = 1;
        let bytes =
            serde_json::to_vec_pretty(&normalized).map_err(|err| InfraError::SystemControl {
                action: "save_dpi_memory",
                reason: format!("Failed to serialize the resolution DPI memory table: {err}"),
            })?;
        atomic_write_file(path, &bytes)
    }

    /// 记录用户在 `(width, height)` 分辨率下偏好的系统 DPI 缩放比例。
    pub fn remember(
        &mut self,
        width: u32,
        height: u32,
        scale_percent: u16,
    ) -> Result<(), InfraError> {
        if width == 0 || height == 0 {
            return Err(InfraError::invalid_input(
                "resolution",
                "Resolution width and height cannot be 0",
            ));
        }
        if !WINDOWS_DPI_SCALE_TABLE.contains(&scale_percent) {
            return Err(InfraError::invalid_input(
                "scale_percent",
                format!("Unsupported system DPI scaling {scale_percent}%"),
            ));
        }
        self.per_resolution_scale
            .insert(Self::key(width, height), scale_percent);
        Ok(())
    }

    /// 查询切换到 `(width, height)` 分辨率时应联动的系统 DPI：优先读取用户历史记忆，未记忆则使用智能默认档位。
    pub fn resolve_scale_for(&self, width: u32, height: u32) -> u16 {
        self.per_resolution_scale
            .get(&Self::key(width, height))
            .copied()
            .filter(|pct| WINDOWS_DPI_SCALE_TABLE.contains(pct))
            .unwrap_or_else(|| recommended_dpi_for_resolution(width, height))
    }

    fn key(width: u32, height: u32) -> String {
        format!("{width}x{height}")
    }
}

/// 对枚举出的原始显示模式去重、过滤低于 `800x600` 的陈旧档位，并按人类直觉降序排列。
///
/// 设计原因与排序取舍：
/// - 废弃过去按像素面积 `width * height` 排序的策略（面积排序会导致 `2240x1400 -> 2560x1080 -> 1856x1392 -> 2048x1152`
///   宽度上下乱跳，违背用户扫视习惯）；
/// - 统一对标 UU远程与 Windows 系统显示设置，严格按 `width` 降序、同宽按 `height` 降序、同分辨率按 `refresh_hz` 降序排列。
pub fn filter_and_sort_display_modes(
    candidates: &[DisplayModeCandidate],
) -> Vec<DisplayModeDescriptor> {
    let mut seen = BTreeSet::new();
    let mut modes = Vec::new();
    for item in candidates {
        let (long_edge, short_edge) = (item.width.max(item.height), item.width.min(item.height));
        if long_edge < MIN_EXPOSED_DISPLAY_WIDTH || short_edge < MIN_EXPOSED_DISPLAY_HEIGHT {
            continue;
        }
        let key = (item.width, item.height, item.refresh_hz);
        if seen.insert(key) {
            modes.push(DisplayModeDescriptor {
                width: item.width,
                height: item.height,
                refresh_hz: item.refresh_hz,
            });
        }
    }
    modes.sort_by(|a, b| {
        b.width
            .cmp(&a.width)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    modes
}

/// 在物理显示器支持的模式列表中挑选与目标 `(target_width, target_height, target_hz)` 真正匹配的档位。
///
/// 根因修复规则（杜绝静默吸附回原分辨率返回“假成功”）：
/// - 当显式指定刷新率（`target_hz > 0`）时，必须命中精确分辨率 `mode.width == target_width && mode.height == target_height`；
/// - 当窗口自适应（`target_hz == 0`）时：
///   1) 若物理屏仅上报单一固定分辨率（如笔记本单模式内屏 `2560x1600`）且与请求尺寸不同，直接返回 `None` 触发虚拟屏适配；
///   2) 仅允许宽高比误差 `<= 150 bps`（1.5%）且宽/高相对偏差均 `<= 8.3%`（`target / 12`）的紧邻桌面档位贴合，
///      超出阈值的任意窗口尺寸或超宽屏比例一律返回 `None` 交由虚拟屏/超级屏承载。
pub fn select_closest_physical_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    if candidates.is_empty() || target_width == 0 || target_height == 0 {
        return None;
    }

    if target_hz > 0 {
        return candidates
            .iter()
            .copied()
            .filter(|m| m.width == target_width && m.height == target_height)
            .min_by_key(|m| {
                (
                    u8::from(m.bits_per_pel < 32),
                    m.refresh_hz.abs_diff(target_hz),
                )
            });
    }

    let unique_resolutions: BTreeSet<(u32, u32)> = candidates
        .iter()
        .filter(|m| m.width >= MIN_EXPOSED_DISPLAY_WIDTH && m.height >= MIN_EXPOSED_DISPLAY_HEIGHT)
        .map(|m| (m.width, m.height))
        .collect();
    let is_single_mode_panel = unique_resolutions.len() <= 1;

    candidates
        .iter()
        .copied()
        .filter(|mode| {
            if mode.width == target_width && mode.height == target_height {
                return true;
            }
            if is_single_mode_panel {
                return false;
            }
            let lhs = u128::from(mode.width).saturating_mul(u128::from(target_height));
            let rhs = u128::from(target_width).saturating_mul(u128::from(mode.height));
            let denom = lhs.saturating_add(rhs).max(1);
            let aspect_diff_bps = lhs.abs_diff(rhs).saturating_mul(10_000) / denom;
            let max_w_delta = (target_width / 12).max(1);
            let max_h_delta = (target_height / 12).max(1);
            aspect_diff_bps <= 150
                && mode.width.abs_diff(target_width) <= max_w_delta
                && mode.height.abs_diff(target_height) <= max_h_delta
        })
        .min_by_key(|mode| {
            let bpp_penalty = u8::from(mode.bits_per_pel < 32);
            let exact_res_penalty =
                u8::from(mode.width != target_width || mode.height != target_height);
            let manhattan = u64::from(mode.width.abs_diff(target_width))
                .saturating_add(u64::from(mode.height.abs_diff(target_height)));
            let hz_cost = u32::from(u16::MAX.saturating_sub(mode.refresh_hz));
            (bpp_penalty, exact_res_penalty, manhattan, hz_cost)
        })
}

/// 将目标 DPI 缩放百分比（如 100/125/150/175/200/225/250）映射为 Windows CCD 相对缩放索引。
pub fn compute_relative_dpi_scale(
    scale_percent: u16,
    min_scale_rel: i32,
    max_scale_rel: i32,
) -> Result<i32, InfraError> {
    let Some(target_idx) = WINDOWS_DPI_SCALE_TABLE
        .iter()
        .position(|&pct| pct == scale_percent)
    else {
        return Err(InfraError::invalid_input(
            "scale_percent",
            format!(
                "Unsupported system scaling {scale_percent}% (options include 100/125/150/175/200/225/250)"
            ),
        ));
    };
    if min_scale_rel > 0 || max_scale_rel < min_scale_rel {
        return Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!(
                "Windows CCD returned an abnormal DPI scaling range (min={min_scale_rel}, max={max_scale_rel})"
            ),
        });
    }

    let recommended_idx = min_scale_rel.unsigned_abs() as i32;
    let target_rel = (target_idx as i32) - recommended_idx;
    if target_rel < min_scale_rel || target_rel > max_scale_rel {
        let max_abs_idx = (recommended_idx + max_scale_rel)
            .clamp(0, (WINDOWS_DPI_SCALE_TABLE.len() - 1) as i32)
            as usize;
        let max_pct = WINDOWS_DPI_SCALE_TABLE[max_abs_idx];
        return Err(InfraError::invalid_input(
            "scale_percent",
            format!(
                "The target display does not support {scale_percent}% scaling (this screen allows 100%..={max_pct}%)"
            ),
        ));
    }
    Ok(target_rel)
}

/// 将 Windows CCD 读取到的 `(min_scale_rel, cur_scale_rel)` 还原为百分比（如 `100` / `150` / `200`）。
pub fn ccd_relative_to_dpi_percent(min_scale_rel: i32, cur_scale_rel: i32) -> u16 {
    let recommended_idx = min_scale_rel.unsigned_abs() as i32;
    let abs_idx = (recommended_idx + cur_scale_rel)
        .clamp(0, (WINDOWS_DPI_SCALE_TABLE.len() - 1) as i32) as usize;
    WINDOWS_DPI_SCALE_TABLE[abs_idx]
}

#[cfg(not(windows))]
fn unsupported_win_display(feature: &'static str, reason: &str) -> InfraError {
    InfraError::Unsupported {
        feature,
        reason: reason.to_owned(),
    }
}

/// 列出指定 Windows 活跃显示器支持的可选分辨率与刷新率档位列表。
pub fn list_windows_display_modes(
    display_id: u16,
) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::list_modes_entry(display_id)
    }
    #[cfg(not(windows))]
    {
        let _ = display_id;
        Err(unsupported_win_display(
            "display_mode_switch",
            "This is not Windows, so querying Windows display resolution options is not supported",
        ))
    }
}

/// 调整指定活跃显示器的临时分辨率与刷新率（`dwFlags = 0`），自动联动该分辨率记忆的最适 DPI；
/// 若物理 EDID 不支持目标分辨率，明确返回 `PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE` 提示上层走虚拟屏/超级屏。
pub fn set_windows_display_mode(
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::set_mode_entry(display_id, width, height, refresh_hz)
    }
    #[cfg(not(windows))]
    {
        let _ = (display_id, width, height, refresh_hz);
        Err(unsupported_win_display(
            "display_mode_switch",
            "This is not Windows, so switching Windows display resolution is not supported",
        ))
    }
}

/// 实时查询指定 Windows 活跃显示器当前的系统 DPI 缩放百分比（如 `100` / `125` / `150` / `175` / `200`）。
pub fn get_windows_display_scale(display_id: u16) -> Result<u16, InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::get_scale_entry(display_id)
    }
    #[cfg(not(windows))]
    {
        let _ = display_id;
        Err(unsupported_win_display(
            "display_scale_switch",
            "This is not Windows, so reading the Windows system DPI scaling is not supported",
        ))
    }
}

/// 实时调整指定显示器的系统 DPI 缩放比例（100%~200%），同步持久化记忆到当前分辨率档位并在断开时自动还原。
pub fn set_windows_display_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::set_scale_entry(display_id, scale_percent)
    }
    #[cfg(not(windows))]
    {
        let _ = (display_id, scale_percent);
        Err(unsupported_win_display(
            "display_scale_switch",
            "This is not Windows, so changing the Windows system DPI scaling is not supported",
        ))
    }
}

/// 恢复本次会话期间修改过的所有物理显示器原始分辨率与系统 DPI 缩放设置（幂等）。
pub fn restore_windows_display_settings() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::restore_all_entry()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// 进程冷启动自检入口：检查并自动还原硬崩溃遗留在 `config_root/physical_display_dpi_state.json`
/// 中的 Windows 物理屏原始系统 DPI 缩放；状态文件不存在时零副作用返回空报告。
pub fn recover_physical_display_dpi_on_startup(
    config_root: &Path,
) -> Result<PhysicalDpiRestoreReport, InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_display_ccd_dpi::recover_physical_dpi_entry(config_root)
    }
    #[cfg(not(windows))]
    {
        let _ = config_root;
        Ok(PhysicalDpiRestoreReport::default())
    }
}

/// 返回配置根目录下分辨率 DPI 记忆表文件路径。
pub fn display_dpi_memory_path(config_root: &Path) -> PathBuf {
    config_root.join(DISPLAY_DPI_MEMORY_FILENAME)
}
