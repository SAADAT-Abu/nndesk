//! Shared pre-dispatch verification of Windows absolute positioning and buttons.
//!
//! @author kongweiguang

use super::*;
use crate::input::cached_topology_matches_virtual_desktop;

/// Release carries this injector's press ledger, so no orphan release is sent for an intercepted
/// press.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerIntent {
    Move,
    Press,
    Release { held: bool },
}

/// Clearly distinguishes allowing positioning, release in place only and dropping the whole event,
/// so hot-plug races can be verified without system input.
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
    /// Buttons recheck the actual monitor before system dispatch, so DXGI cannot return a
    /// just-unplugged old screen of the same size, while release in place is still allowed.
    pub(super) fn checked_pointer(
        &mut self,
        display_id: u16,
        intent: PointerIntent,
    ) -> (PointerPlan, VirtualDesktopBounds) {
        let bounds = query_virtual_desktop_bounds();
        let plan = self.plan_pointer(display_id, bounds, Instant::now(), intent, || {
            let displays = crate::capture::win_dxgi_enum::enumerate_dxgi_displays()?;
            if query_virtual_desktop_bounds() != bounds {
                return Err(AppError::Media(
                    "The virtual desktop bounds changed while verifying input".into(),
                ));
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

    /// Before reusing the snapshot, moves must still verify the actual device at the target
    /// position each time, while buttons always run the full enumeration.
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

    /// The lightweight single-display check and full enumeration are injected separately, so the
    /// timing of a replacement device at the same bounds can be replayed without system input.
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

/// Reuses the same coordinate conversion, handing a click's positioning and button to the same
/// SendInput, narrowing the race window between them.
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

/// A press without coordinates relies on the system cursor position, so clicking is forbidden when
/// it cannot be confirmed to belong to the target display.
pub(super) fn cursor_inside(rect: DesktopRect) -> bool {
    use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.is_ok()
        && (0..i64::from(rect.width)).contains(&(i64::from(point.x) - i64::from(rect.left)))
        && (0..i64::from(rect.height)).contains(&(i64::from(point.y) - i64::from(rect.top)))
}
