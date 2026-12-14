//! Windows 绝对定位与按键的共用派发前核验。
//!
//! @author kongweiguang

use super::*;
use crate::input::cached_topology_matches_virtual_desktop;

/// 抬起携带本注入器的按下账本，避免对被拦截的按下补发孤立抬起。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerIntent {
    Move,
    Press,
    Release { held: bool },
}

/// 明确区分允许定位、仅原位释放与整条丢弃，便于无系统输入地验证热插拔竞态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPlan {
    Target(DesktopRect),
    ReleaseOnly,
    Skip,
}

pub(super) struct PointerProbe {
    at: Instant,
    bounds: VirtualDesktopBounds,
    verified: bool,
}

impl WinSendInputInjector {
    /// 按钮在系统派发前再核对实际监视器，防止 DXGI 返回刚拔掉的同尺寸旧屏，仍允许原地释放。
    pub(super) fn checked_pointer(
        &mut self,
        display_id: u16,
        intent: PointerIntent,
    ) -> (PointerPlan, VirtualDesktopBounds) {
        let bounds = query_virtual_desktop_bounds();
        let plan = self.plan_pointer(display_id, bounds, Instant::now(), intent, || {
            let displays = crate::capture::win_dxgi_enum::enumerate_dxgi_displays()?;
            if query_virtual_desktop_bounds() != bounds {
                return Err(AppError::Media("核验输入期间虚拟桌面边界已改变".into()));
            }
            Ok(displays)
        });
        if intent != PointerIntent::Move
            && let PointerPlan::Target(rect) = plan
            && !self
                .topology
                .device_name(display_id)
                .is_some_and(|name| live_target_matches(name, rect))
        {
            self.topology.needs_resync = true;
            self.last_probe = None;
            let rejected = if matches!(intent, PointerIntent::Release { held: true }) {
                PointerPlan::ReleaseOnly
            } else {
                PointerPlan::Skip
            };
            return (rejected, bounds);
        }
        (plan, bounds)
    }

    /// 移动复用快照前仍须逐次核验目标位置上的实际设备，按钮始终走完整枚举。
    pub fn plan_pointer(
        &mut self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
        now: Instant,
        intent: PointerIntent,
        enumerate: impl FnOnce() -> Result<Vec<DisplayInfo>, AppError>,
    ) -> PointerPlan {
        self.plan_pointer_with_probe(
            display_id,
            vdesk,
            now,
            intent,
            live_target_matches,
            enumerate,
        )
    }

    /// 将轻量的单屏检查与全量枚举分别注入，便于无系统输入地重放同边界替换设备的时序。
    pub fn plan_pointer_with_probe(
        &mut self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
        now: Instant,
        intent: PointerIntent,
        verify: impl Fn(&str, DesktopRect) -> bool,
        enumerate: impl FnOnce() -> Result<Vec<DisplayInfo>, AppError>,
    ) -> PointerPlan {
        if matches!(intent, PointerIntent::Release { held: false }) {
            return PointerPlan::Skip;
        }
        let rejected = if matches!(intent, PointerIntent::Release { .. }) {
            PointerPlan::ReleaseOnly
        } else {
            PointerPlan::Skip
        };
        if self.topology.ambiguous(display_id) {
            return rejected;
        }
        if intent == PointerIntent::Move
            && let Some(probe) = &self.last_probe
            && probe.bounds == vdesk
        {
            let fresh = now.saturating_duration_since(probe.at) < Duration::from_millis(250);
            if fresh && !probe.verified {
                return rejected;
            }
            if probe.verified {
                match self.topology.resolve_input_target(display_id, vdesk) {
                    Some(rect)
                        if self
                            .topology
                            .device_name(display_id)
                            .is_some_and(|name| verify(name, rect)) =>
                    {
                        return PointerPlan::Target(rect);
                    }
                    None if fresh => return rejected,
                    _ => {}
                }
            }
        }
        let verified = match enumerate() {
            Ok(displays) => {
                let rects = displays
                    .iter()
                    .map(|display| (display.id, DesktopRect::from_display(display)))
                    .collect();
                if cached_topology_matches_virtual_desktop(&rects, vdesk)
                    && rects.len() == displays.len()
                {
                    self.topology.reconcile_live_displays(&displays);
                    true
                } else {
                    false
                }
            }
            Err(error) => {
                tracing::debug!(%error, "无法核验定位输入目标");
                false
            }
        };
        let target = if verified {
            self.topology.resolve_input_target(display_id, vdesk)
        } else {
            None
        };
        let verified = verified
            && (intent != PointerIntent::Move
                || target.is_none_or(|rect| {
                    self.topology
                        .device_name(display_id)
                        .is_some_and(|name| verify(name, rect))
                }));
        self.topology.needs_resync |= !verified;
        self.last_probe = Some(PointerProbe {
            at: now,
            bounds: vdesk,
            verified,
        });
        if !verified {
            return rejected;
        }
        target.map_or(rejected, PointerPlan::Target)
    }
}

/// 复用同一坐标换算，将点击的定位和按钮交给同一次 SendInput，缩小两者之间的竞态窗口。
pub(super) fn absolute_move(
    rect: DesktopRect,
    bounds: VirtualDesktopBounds,
    x_norm: u16,
    y_norm: u16,
) -> INPUT {
    let (dx, dy) = map_normalized_to_virtual_desktop(rect, bounds, x_norm, y_norm);
    build_mouse_input(
        dx,
        dy,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// 无坐标的按下依赖系统光标位置，无法确认其属于目标屏时禁止点击。
pub(super) fn cursor_inside(rect: DesktopRect) -> bool {
    use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.is_ok()
        && (0..i64::from(rect.width)).contains(&(i64::from(point.x) - i64::from(rect.left)))
        && (0..i64::from(rect.height)).contains(&(i64::from(point.y) - i64::from(rect.top)))
}
