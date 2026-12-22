//! 虚拟显示器与物理屏幕纯函数拓扑还原与无重叠排布规划模块。
//!
//! 核心安全不变式：
//! - 严禁对任何物理显示器生成分离指令（无论基线中它当时是否处于活跃状态）；
//! - 历史过期虚拟屏快照在当前已有健康物理屏在线时直接跳过，零 Win32/CCD 调用；
//! - 支持显式传入 `preserved_virtual_devices`（例如关闭防窥 `PrivacyTakeover` 时保留用户手动创建的扩展虚拟屏）。
//!
//! @author kongweiguang

use crate::platform::{
    virtual_display::{DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot},
    virtual_display_state::classify_virtual_driver,
};

/// 单个活跃显示器在拓扑重排时的目标平移记录 `(device_name, target_x, target_y)`。
pub type DisplayPositionShift = (String, i32, i32);

/// 分离当前主屏时的晋升计划：`(new_primary_device, other_active_display_shifts)`。
pub type PrimaryDetachPromotion = (String, Vec<DisplayPositionShift>);

/// 单条经过安全校验的显示拓扑还原指令。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TopologyRestoreOp {
    /// 恢复基线中原先活跃的显示器（分辨率、刷新率、色深、坐标与可选主屏标记）。
    RestoreActive {
        entry: DisplayTopologyEntry,
        /// 是否属于本次拓扑恢复的必选主屏项。
        required_primary: bool,
    },
    /// 仅平移中途新接入的实时活跃物理屏或受保护扩展虚拟屏坐标以消除重叠。
    ShiftLivePhysical {
        device_name: String,
        position_x: i32,
        position_y: i32,
    },
    /// 仅在实时拓扑中确认为虚拟驱动且不属于基线活跃屏或受保护扩展屏时分离该虚拟显示器。
    DetachVirtual { device_name: String },
}

/// 显示拓扑还原的纯函数规划结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TopologyRestorePlan {
    pub ops: Vec<TopologyRestoreOp>,
    /// 当基线快照已完全过期（例如仅记录已停用的第三方虚拟屏，而当前已有健康物理屏在线）时置为 `true`。
    pub skipped_stale_snapshot: bool,
}

/// 综合字段标记与驱动特征串判定一条拓扑记录是否属于虚拟显示器驱动。
pub fn is_virtual_topology_entry(entry: &DisplayTopologyEntry) -> bool {
    entry.detected_virtual_driver.is_some()
        || classify_virtual_driver(&entry.device_string, &entry.device_id).is_some()
}

/// 判断两个桌面矩形 `(x, y, width, height)` 在二维空间中是否发生面积重叠。
fn rects_overlap(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> bool {
    let a_left = i64::from(a.0);
    let a_top = i64::from(a.1);
    let a_right = a_left + i64::from(a.2);
    let a_bottom = a_top + i64::from(a.3);
    let b_left = i64::from(b.0);
    let b_top = i64::from(b.1);
    let b_right = b_left + i64::from(b.2);
    let b_bottom = b_top + i64::from(b.3);
    a_left < b_right && b_left < a_right && a_top < b_bottom && b_top < a_bottom
}

/// 判断实时显示器拓扑条目与基线条目在主屏标志、坐标、分辨率及刷新率上是否完全一致。
fn entry_matches_live(baseline: &DisplayTopologyEntry, live: &DisplayTopologyEntry) -> bool {
    live.active
        && live.primary == baseline.primary
        && live.position_x == baseline.position_x
        && live.position_y == baseline.position_y
        && live.width == baseline.width
        && live.height == baseline.height
        && live.refresh_hz.max(30) == baseline.refresh_hz.max(30)
}

/// 根据“激活前保存的基线快照”与“此刻实时拓扑快照”生成严格安全、可验证的显示拓扑还原计划。
pub fn plan_topology_restore(
    baseline: &DisplayTopologySnapshot,
    live_snapshot: &DisplayTopologySnapshot,
) -> TopologyRestorePlan {
    plan_topology_restore_preserving_virtuals(baseline, live_snapshot, &[])
}

/// 生成显示拓扑还原计划，同时保留 `preserved_virtual_devices` 中所有用户手动或无头会话仍持有的虚拟显示器不被误拆。
pub fn plan_topology_restore_preserving_virtuals(
    baseline: &DisplayTopologySnapshot,
    live_snapshot: &DisplayTopologySnapshot,
    preserved_virtual_devices: &[String],
) -> TopologyRestorePlan {
    if baseline.entries.is_empty() {
        return TopologyRestorePlan::default();
    }
    let is_preserved_virtual = |dev: &str| {
        preserved_virtual_devices
            .iter()
            .any(|keep| keep.eq_ignore_ascii_case(dev))
    };
    let find_live = |device_name: &str| -> Option<&DisplayTopologyEntry> {
        live_snapshot
            .entries
            .iter()
            .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
    };
    let is_valid_active = |entry: &DisplayTopologyEntry| -> bool {
        entry.active && entry.width > 0 && entry.height > 0 && !entry.device_name.is_empty()
    };

    let baseline_active: Vec<&DisplayTopologyEntry> = baseline
        .entries
        .iter()
        .filter(|entry| is_valid_active(entry))
        .collect();
    let baseline_active_physical: Vec<&DisplayTopologyEntry> = baseline_active
        .iter()
        .copied()
        .filter(|entry| !is_virtual_topology_entry(entry))
        .collect();
    let live_active_physical: Vec<&DisplayTopologyEntry> = live_snapshot
        .entries
        .iter()
        .filter(|entry| is_valid_active(entry) && !is_virtual_topology_entry(entry))
        .collect();

    if baseline_active_physical.is_empty() && !live_active_physical.is_empty() {
        let detach_targets: Vec<&DisplayTopologyEntry> = live_snapshot
            .entries
            .iter()
            .filter(|live| {
                live.active
                    && !live.device_name.is_empty()
                    && is_virtual_topology_entry(live)
                    && !is_preserved_virtual(&live.device_name)
                    && !baseline_active
                        .iter()
                        .any(|b| b.device_name.eq_ignore_ascii_case(&live.device_name))
            })
            .collect();
        if detach_targets.is_empty() {
            return TopologyRestorePlan {
                ops: Vec::new(),
                skipped_stale_snapshot: true,
            };
        }

        let mut ops = Vec::new();
        if let Some(primary_detach) = detach_targets.iter().find(|live| live.primary)
            && let Some((promote_device, other_shifts)) =
                plan_primary_detach_promotion(live_snapshot, &primary_detach.device_name)
            && let Some(promote_live) = find_live(&promote_device)
        {
            let mut promoted = promote_live.clone();
            promoted.primary = true;
            promoted.position_x = 0;
            promoted.position_y = 0;
            ops.push(TopologyRestoreOp::RestoreActive {
                entry: promoted,
                required_primary: true,
            });
            for (other_device, shifted_x, shifted_y) in other_shifts {
                if !detach_targets
                    .iter()
                    .any(|d| d.device_name.eq_ignore_ascii_case(&other_device))
                {
                    ops.push(TopologyRestoreOp::ShiftLivePhysical {
                        device_name: other_device,
                        position_x: shifted_x,
                        position_y: shifted_y,
                    });
                }
            }
        }
        for target in detach_targets {
            ops.push(TopologyRestoreOp::DetachVirtual {
                device_name: target.device_name.clone(),
            });
        }
        return TopologyRestorePlan {
            ops,
            skipped_stale_snapshot: false,
        };
    }

    let mut restore_entries: Vec<&DisplayTopologyEntry> = baseline_active
        .iter()
        .copied()
        .filter(|entry| {
            if !is_virtual_topology_entry(entry) || is_preserved_virtual(&entry.device_name) {
                true
            } else {
                live_active_physical.is_empty() && preserved_virtual_devices.is_empty()
                    || find_live(&entry.device_name).is_some_and(|live| live.active)
                        && is_preserved_virtual(&entry.device_name)
            }
        })
        .collect();
    if restore_entries.is_empty() && !baseline_active.is_empty() && live_active_physical.is_empty()
    {
        restore_entries.extend(baseline_active.iter().copied());
    }
    restore_entries.sort_by(|a, b| {
        (!a.primary)
            .cmp(&(!b.primary))
            .then_with(|| a.position_x.cmp(&b.position_x))
            .then_with(|| a.position_y.cmp(&b.position_y))
            .then_with(|| {
                a.device_name
                    .to_ascii_lowercase()
                    .cmp(&b.device_name.to_ascii_lowercase())
            })
    });

    let mut planned_rects: Vec<(i32, i32, u32, u32)> = restore_entries
        .iter()
        .map(|e| (e.position_x, e.position_y, e.width, e.height))
        .collect();
    let mut max_right: i32 = restore_entries
        .iter()
        .map(|e| {
            e.position_x
                .saturating_add(i32::try_from(e.width).unwrap_or(i32::MAX))
        })
        .max()
        .unwrap_or(0);
    let mut shift_ops = Vec::new();
    let mut extra_live_kept: Vec<&DisplayTopologyEntry> = live_snapshot
        .entries
        .iter()
        .filter(|live| {
            is_valid_active(live)
                && (!is_virtual_topology_entry(live) || is_preserved_virtual(&live.device_name))
                && !restore_entries
                    .iter()
                    .any(|entry| entry.device_name.eq_ignore_ascii_case(&live.device_name))
        })
        .collect();
    extra_live_kept.sort_by(|a, b| {
        a.position_x
            .cmp(&b.position_x)
            .then_with(|| a.position_y.cmp(&b.position_y))
            .then_with(|| {
                a.device_name
                    .to_ascii_lowercase()
                    .cmp(&b.device_name.to_ascii_lowercase())
            })
    });
    for live in extra_live_kept {
        let live_rect = (live.position_x, live.position_y, live.width, live.height);
        if planned_rects
            .iter()
            .any(|&rect| rects_overlap(live_rect, rect))
        {
            let target_x = max_right;
            shift_ops.push(TopologyRestoreOp::ShiftLivePhysical {
                device_name: live.device_name.clone(),
                position_x: target_x,
                position_y: live.position_y,
            });
            planned_rects.push((target_x, live.position_y, live.width, live.height));
            max_right = target_x.saturating_add(i32::try_from(live.width).unwrap_or(i32::MAX));
        } else {
            planned_rects.push(live_rect);
            max_right = max_right.max(
                live.position_x
                    .saturating_add(i32::try_from(live.width).unwrap_or(i32::MAX)),
            );
        }
    }

    let mut detach_targets: Vec<String> = live_snapshot
        .entries
        .iter()
        .filter(|live| {
            live.active
                && !live.device_name.is_empty()
                && is_virtual_topology_entry(live)
                && !is_preserved_virtual(&live.device_name)
                && !baseline_active
                    .iter()
                    .any(|b| b.device_name.eq_ignore_ascii_case(&live.device_name))
        })
        .map(|live| live.device_name.clone())
        .collect();

    let surviving_live_count = live_snapshot
        .entries
        .iter()
        .filter(|live| {
            live.active
                && !detach_targets
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&live.device_name))
        })
        .count();
    if restore_entries.is_empty() && surviving_live_count == 0 {
        detach_targets.clear();
    }

    let all_restore_already_matched = restore_entries.iter().all(|entry| {
        find_live(&entry.device_name).is_some_and(|live| entry_matches_live(entry, live))
    });
    if detach_targets.is_empty() && shift_ops.is_empty() && all_restore_already_matched {
        return TopologyRestorePlan {
            ops: Vec::new(),
            skipped_stale_snapshot: false,
        };
    }

    let mut ops =
        Vec::with_capacity(restore_entries.len() + shift_ops.len() + detach_targets.len());
    for entry in restore_entries {
        ops.push(TopologyRestoreOp::RestoreActive {
            entry: entry.clone(),
            required_primary: entry.primary,
        });
    }
    ops.extend(shift_ops);
    for device_name in detach_targets {
        ops.push(TopologyRestoreOp::DetachVirtual { device_name });
    }
    TopologyRestorePlan {
        ops,
        skipped_stale_snapshot: false,
    }
}

/// 计算将 `new_primary_device` 设为主屏（原点 `(0, 0)`）时其余活跃显示器所需的无重叠右移列表。
pub fn compute_primary_switch_shifts(
    snapshot: &DisplayTopologySnapshot,
    new_primary_device: &str,
    new_primary_width: u32,
) -> Vec<DisplayPositionShift> {
    let others: Vec<_> = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(new_primary_device)
        })
        .collect();
    if others.is_empty() {
        return Vec::new();
    }

    let min_other_x = others
        .iter()
        .map(|entry| entry.position_x)
        .min()
        .unwrap_or(0);
    let primary_right = i32::try_from(new_primary_width).unwrap_or(i32::MAX);
    if min_other_x >= primary_right {
        return Vec::new();
    }

    let shift_x = primary_right.saturating_sub(min_other_x);
    others
        .into_iter()
        .map(|entry| {
            (
                entry.device_name.clone(),
                entry.position_x.saturating_add(shift_x),
                entry.position_y,
            )
        })
        .collect()
}

/// 判断指定设备名在当前实时枚举出的显示适配器列表中是否正附着于桌面（`active == true`）。
pub fn is_device_currently_attached(
    device_name: &str,
    live_adapters: &[DisplayAdapterInfo],
) -> bool {
    if device_name.is_empty() {
        return false;
    }
    live_adapters
        .iter()
        .any(|adapter| adapter.active && adapter.device_name.eq_ignore_ascii_case(device_name))
}

/// 计算在分离当前主屏 `detaching_device` 前应晋升为新主屏 `(0, 0)` 的备用活跃显示器及其余显示器平移计划。
pub fn plan_primary_detach_promotion(
    snapshot: &DisplayTopologySnapshot,
    detaching_device: &str,
) -> Option<PrimaryDetachPromotion> {
    let is_detaching_primary = snapshot.entries.iter().any(|entry| {
        entry.active && entry.primary && entry.device_name.eq_ignore_ascii_case(detaching_device)
    });
    if !is_detaching_primary {
        return None;
    }

    let promote = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(detaching_device)
        })
        .min_by(|a, b| {
            a.detected_virtual_driver
                .is_some()
                .cmp(&b.detected_virtual_driver.is_some())
                .then_with(|| a.position_x.cmp(&b.position_x))
                .then_with(|| a.position_y.cmp(&b.position_y))
                .then_with(|| {
                    a.device_name
                        .to_ascii_lowercase()
                        .cmp(&b.device_name.to_ascii_lowercase())
                })
        })?;

    let origin_x = promote.position_x;
    let origin_y = promote.position_y;
    let other_shifts = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(detaching_device)
                && !entry.device_name.eq_ignore_ascii_case(&promote.device_name)
        })
        .map(|entry| {
            (
                entry.device_name.clone(),
                entry.position_x.saturating_sub(origin_x),
                entry.position_y.saturating_sub(origin_y),
            )
        })
        .collect();

    Some((promote.device_name.clone(), other_shifts))
}

const MIN_VIRTUAL_WIDTH: u32 = 640;
const MAX_VIRTUAL_WIDTH: u32 = 7680;
const MIN_VIRTUAL_HEIGHT: u32 = 480;
const MAX_VIRTUAL_HEIGHT: u32 = 4320;
const MIN_VIRTUAL_REFRESH_HZ: u16 = 30;
const MAX_VIRTUAL_REFRESH_HZ: u16 = 240;

/// 校验虚拟显示器请求规格的分辨率与刷新率范围，防非法参数透传至驱动层。
pub(crate) fn validate_virtual_display_spec(
    spec: nndesk_application::ports::media::VirtualDisplaySpec,
) -> Result<(), crate::error::InfraError> {
    if !(MIN_VIRTUAL_WIDTH..=MAX_VIRTUAL_WIDTH).contains(&spec.width)
        || !(MIN_VIRTUAL_HEIGHT..=MAX_VIRTUAL_HEIGHT).contains(&spec.height)
    {
        return Err(crate::error::InfraError::invalid_input(
            "virtual_display.resolution",
            format!(
                "Virtual display resolution {}x{} is out of the supported range",
                spec.width, spec.height
            ),
        ));
    }
    if !(MIN_VIRTUAL_REFRESH_HZ..=MAX_VIRTUAL_REFRESH_HZ).contains(&spec.refresh_hz) {
        return Err(crate::error::InfraError::invalid_input(
            "virtual_display.refresh_hz",
            format!(
                "Virtual display refresh rate {}Hz is out of the supported range",
                spec.refresh_hz
            ),
        ));
    }
    Ok(())
}
