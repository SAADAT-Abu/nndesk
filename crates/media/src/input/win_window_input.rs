//! 每个连接只允许一个持键目标；最终身份检查和注入在同一输入线程执行。
//! @author kongweiguang

use super::{
    VirtualDesktopBounds,
    win_sendinput::*,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, query_virtual_desktop_bounds,
    },
};
use crate::capture::win_wgc_popup::native::{bounds, hwnd};
use nndesk_application::{
    AppError, DiscoveredWindow as Window, DiscoveredWindowRect as Rect, WindowDiscoveryPort,
    WindowInstanceToken, host::standalone_app::WindowSession,
};
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

/// 以物理像素中心反推绝对坐标，禁止夹紧到其他屏幕上的邻接窗口。
pub fn map_point(
    rect: Rect,
    pos: NormalizedCoord,
    desktop: VirtualDesktopBounds,
) -> Option<((i32, i32), (i32, i32))> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let (left, top) = pos.to_pixel(rect.width as u32, rect.height as u32);
    let pixel = (
        rect.x.checked_add(left as i32)?,
        rect.y.checked_add(top as i32)?,
    );
    let axis = |screen: i32, origin: i32, size: u32| {
        let offset = i64::from(screen) - i64::from(origin);
        (size > 0 && size <= 65536 && (0..i64::from(size)).contains(&offset))
            .then(|| (((offset * 2 + 1) * 32768) / i64::from(size)) as i32)
    };
    Some((
        pixel,
        (
            axis(pixel.0, desktop.left, desktop.width)?,
            axis(pixel.1, desktop.top, desktop.height)?,
        ),
    ))
}

/// 仅以最终扫描码判定，不能用伪造的 HID 或空修饰位绕过系统切换限制。
pub fn blocked_key(key: ResolvedWinKey, mods: Mods) -> bool {
    if mods.contains(Mods::META) {
        return true;
    }
    let ResolvedWinKey::Scancode { code, .. } = key else {
        return true;
    };
    matches!(code, 0x5b | 0x5c | 0x5e..=u16::MAX)
        || (mods.contains(Mods::ALT) && matches!(code, 0x0f | 0x01 | 0x3e | 0x53))
        || (mods.contains(Mods::CTRL)
            && matches!(code, 0x01 | 0x53)
            && (code == 1 || mods.contains(Mods::ALT)))
}

/// 未聚焦时只有明确按下能申请激活，当前按下及配对抬起都不投递。
pub fn focus_gate(focused: bool, visible: bool, press: bool) -> Result<(), Pause> {
    if !focused && press {
        Err(Pause::FocusLost)
    } else if !visible {
        Err(Pause::Occluded)
    } else if !focused {
        Err(Pause::FocusLost)
    } else {
        Ok(())
    }
}

/// 仅显式命令允许一次激活请求；不能绕过系统前台锁。
pub fn activate(token: &WindowInstanceToken, restore: bool) {
    unsafe {
        if restore || IsIconic(hwnd(token)).as_bool() {
            let _ = ShowWindowAsync(hwnd(token), SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd(token));
    }
}

#[derive(Clone)]
pub struct InputTarget {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub window: Window,
    pub owned: Vec<WindowInstanceToken>,
    pub desktop: Arc<dyn Fn() -> Result<(), Pause> + Send + Sync>,
}

impl InputTarget {
    /// 授权只延伸至已校准且当前仍属于目标的菜单和模态框，不接受同进程任意兄弟窗口。
    fn allows(&self, handle: HWND) -> bool {
        let parent = hwnd(&self.window.token);
        handle == parent
            || self.owned.iter().any(|token| {
                hwnd(token) == handle
                    && self.discovery.validate(token)
                    && unsafe { GetWindow(handle, GW_OWNER) }.is_ok_and(|owner| owner == parent)
            })
    }

    /// 不依赖缓存的前台或窗口几何；移动期间宁可丢弃事件也不重定向。
    fn check(&self, pixel: Option<(i32, i32)>, press: bool) -> Result<(), Pause> {
        (self.desktop)()?;
        let token = &self.window.token;
        if !self.discovery.validate(token) {
            return Err(Pause::CaptureError);
        }
        if unsafe { IsIconic(hwnd(token)) }.as_bool() {
            return Err(Pause::Minimized);
        }
        let mut probe = UipiTargetProbe::new();
        let focused = self.allows(unsafe { GetForegroundWindow() });
        if bounds(token, true) != Some(self.window.rect) {
            return Err(Pause::Occluded);
        }
        let client = self.window.client_rect;
        let (left, top) = pixel.unwrap_or_else(|| {
            (
                client.x.saturating_add(client.width / 2),
                client.y.saturating_add(client.height / 2),
            )
        });
        probe
            .check_point(left, top)
            .map_err(|_| Pause::UacOrSecureDesktop)?;
        let visible = self
            .allows(unsafe { GetAncestor(WindowFromPoint(POINT { x: left, y: top }), GA_ROOT) });
        focus_gate(focused, visible, press)
    }
}

type HeldTarget = (u64, u16, u64, Option<(i32, i32)>);

#[derive(Default)]
pub struct WindowInputEngine {
    worker: WinSendInputWorker,
    keys: HashSet<ResolvedWinKey>,
    buttons: HashSet<MouseButton>,
    held: Option<HeldTarget>,
    retry: bool,
    desktop_owners: AtomicUsize,
    pending_desktop: Mutex<Vec<(HashSet<ResolvedWinKey>, HashSet<MouseButton>)>>,
}

static SHARED_INPUT: OnceLock<RwLock<WindowInputEngine>> = OnceLock::new();

/// 按账本逐项补释放，失败时保留未完成项以便下次接手继续重试。
fn release_pending_desktop(
    pending: &mut Vec<(HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    mut release: impl FnMut(
        &mut HashSet<ResolvedWinKey>,
        &mut HashSet<MouseButton>,
    ) -> Result<(), AppError>,
) -> Result<(), AppError> {
    while let Some((keys, buttons)) = pending.last_mut() {
        release(keys, buttons)?;
        pending.pop();
    }
    Ok(())
}

/// 独立应用独占输入代次，旧账本释放失败时不交出新的窗口输入许可。
fn acquire_window(
    shared: &RwLock<WindowInputEngine>,
    release: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
) -> Result<RwLockWriteGuard<'_, WindowInputEngine>, AppError> {
    let mut engine = shared
        .try_write()
        .map_err(|_| AppError::PermissionDenied("输入交接尚未完成，请重试".into()))?;
    if engine.desktop_owners.load(Ordering::Acquire) != 0 {
        return Err(AppError::PermissionDenied(
            "桌面持键尚未释放，请重试".into(),
        ));
    }
    release(&mut engine)?;
    Ok(engine)
}

/// 桌面输入只共享读锁；存在窗口遗留按键时先独占补释放，再允许任何桌面注入。
fn acquire_desktop(
    shared: &RwLock<WindowInputEngine>,
    release: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
) -> Result<RwLockReadGuard<'_, WindowInputEngine>, AppError> {
    let engine = shared
        .try_read()
        .map_err(|_| AppError::PermissionDenied("输入交接尚未完成，请重试".into()))?;
    let pending = !engine
        .pending_desktop
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty();
    if engine.keys.is_empty()
        && engine.buttons.is_empty()
        && (!pending || engine.desktop_owners.load(Ordering::Acquire) != 0)
    {
        return Ok(engine);
    }
    drop(engine);
    Ok(RwLockWriteGuard::downgrade(acquire_window(
        shared, release,
    )?))
}

/// 窗口会话在整个工作期持有写锁，避免旧回调跨入新的输入代次。
pub fn acquire_window_input() -> Result<RwLockWriteGuard<'static, WindowInputEngine>, AppError> {
    acquire_window(SHARED_INPUT.get_or_init(RwLock::default), |engine| {
        engine.recover_desktop_inputs()?;
        engine.release_all_modifiers()
    })
}

/// 仅在实际投递期间持有读锁，不改变多个合法桌面注入器之间的并发。
pub(super) fn acquire_desktop_input()
-> Result<RwLockReadGuard<'static, WindowInputEngine>, AppError> {
    acquire_desktop(SHARED_INPUT.get_or_init(RwLock::default), |engine| {
        engine.recover_desktop_inputs()?;
        engine.release_all_modifiers()
    })
}

/// 注入器销毁前转移未释放账本，避免失败导致永久占用或遗漏后续重试。
pub(super) fn retain_desktop_inputs(keys: HashSet<ResolvedWinKey>, buttons: HashSet<MouseButton>) {
    let shared = SHARED_INPUT.get_or_init(RwLock::default);
    let engine = shared.read().unwrap_or_else(|error| error.into_inner());
    engine
        .pending_desktop
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((keys, buttons));
    engine.update_desktop_ownership(true, false);
}

impl WindowInputEngine {
    /// 接手前重试销毁注入器留下的账本；失败时保留当前和后续账本。
    fn recover_desktop_inputs(&mut self) -> Result<(), AppError> {
        let pending = self
            .pending_desktop
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        release_pending_desktop(pending, |keys, buttons| {
            super::win_sendinput::held::release(keys, buttons, |batch| {
                self.worker.dispatch_inputs(batch)?;
                UipiTargetProbe::new().check_foreground()
            })
        })
    }
    /// 桌面账本在读锁保护下改变所有权，确保窗口接手不会抢在旧桌面释放之前。
    pub(super) fn update_desktop_ownership(&self, had_inputs: bool, has_inputs: bool) {
        match (had_inputs, has_inputs) {
            (false, true) => {
                self.desktop_owners.fetch_add(1, Ordering::AcqRel);
            }
            (true, false) => {
                self.desktop_owners.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }
    /// 即使没有后续输入，也必须对拖动和长按进行失焦巡检。
    pub fn held_target(&self) -> Option<(u64, u16, u64)> {
        self.held
            .map(|(id, slot, generation, _)| (id, slot, generation))
    }

    /// 先核验绑定，再检测桌面和遮挡；失败立即释放，不等待下一次键盘消息。
    pub fn inspect(&mut self, target: Option<&InputTarget>) -> Result<(), Pause> {
        let Some((_, _, _, point)) = self.held else {
            return Ok(());
        };
        let status = target
            .ok_or(Pause::FocusLost)
            .and_then(|target| target.check(point, false));
        self.recover(status, |worker, batch| worker.guarded(batch, || true))
    }

    /// 失败保留原集合并锁住后续注入，限定重试次数避免关停卡死。
    pub fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.release_with(|worker, batch| worker.guarded(batch, || true))
    }

    /// 巡检错误与释放错误分开处理，只有真实释放成功才解除重试锁。
    fn recover(
        &mut self,
        status: Result<(), Pause>,
        send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), Pause> {
        if self.retry || status.is_err() {
            self.release_with(send)
                .map_err(|_| Pause::UacOrSecureDesktop)?;
        }
        status
    }

    /// 允许测试替换系统调用，生产与回归共用同一份原子持键记账。
    fn release_with(
        &mut self,
        mut send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if self.keys.is_empty() && self.buttons.is_empty() {
            return Ok(());
        }
        self.retry = true;
        for attempt in 1..=3 {
            match held::release(&mut self.keys, &mut self.buttons, |batch| {
                send(&self.worker, batch)
            }) {
                Ok(()) => {
                    self.retry = false;
                    self.held = None;
                    return Ok(());
                }
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error,"重试释放窗口输入"),
            }
        }
        unreachable!()
    }

    /// 绑定不符直接丢弃，不能借旧事件释放新窗口的持键。
    pub fn inject(
        &mut self,
        session: &WindowSession,
        target: InputTarget,
        slot: u16,
        generation: u64,
        event: Event,
    ) -> Result<(), Pause> {
        let id = target.window.window_id;
        if session.bound(id, slot, generation) != Some(&target.window) {
            return Ok(());
        }
        if self.retry
            || self
                .held_target()
                .is_some_and(|old| old != (id, slot, generation))
            || event == Event::ReleaseAll
        {
            self.release_all_modifiers()
                .map_err(|_| Pause::UacOrSecureDesktop)?;
            if event == Event::ReleaseAll {
                return Ok(());
            }
        }
        let result = self.send(target, slot, generation, event);
        if result.is_err() {
            self.release_all_modifiers()
                .map_err(|_| Pause::UacOrSecureDesktop)?;
        }
        result
    }

    /// 单批次原子提交移动与点击，绝不构造相对输入。
    fn send(
        &mut self,
        target: InputTarget,
        slot: u16,
        generation: u64,
        event: Event,
    ) -> Result<(), Pause> {
        let id = target.window.window_id;
        let mut batch = Vec::new();
        let point = match &event {
            Event::Pointer { pos } | Event::Button { pos, .. } | Event::Wheel { pos, .. } => {
                let (pixel, (left, top)) =
                    map_point(target.window.rect, *pos, query_virtual_desktop_bounds())
                        .ok_or(Pause::Occluded)?;
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                Some(pixel)
            }
            _ => None,
        };
        let press = matches!(
            event,
            Event::Button {
                state: KeyState::Pressed,
                ..
            }
        );
        if let Err(reason) = target.check(point, press) {
            if reason == Pause::FocusLost
                && press
                && self.held.is_none()
                && (target.desktop)().is_ok()
                && target.discovery.validate(&target.window.token)
            {
                unsafe {
                    let _ = SetForegroundWindow(hwnd(&target.window.token));
                }
            }
            return Err(reason);
        }
        let mut key_change = None;
        let mut button_change = None;
        match event {
            Event::Key {
                scancode,
                hid_usage,
                state,
                mut modifiers,
            } => {
                let key = resolve_win_key(scancode, hid_usage).ok_or(Pause::FocusLost)?;
                let pressed = state == KeyState::Pressed;
                if !pressed && !self.keys.contains(&key) {
                    return Ok(());
                }
                for (code, flag, vk) in [
                    (0x38, Mods::ALT, VK_MENU),
                    (0x1d, Mods::CTRL, VK_CONTROL),
                    (0x5b, Mods::META, VK_LWIN),
                    (0x5c, Mods::META, VK_RWIN),
                ] {
                    if self.keys.iter().any(
                        |held| matches!(held,ResolvedWinKey::Scancode{code:scan,..} if *scan==code),
                    ) || unsafe { GetAsyncKeyState(vk.0 as i32) } < 0
                    {
                        modifiers = modifiers.with(flag);
                    }
                }
                if pressed && blocked_key(key, modifiers) {
                    return Err(Pause::FocusLost);
                }
                batch.push(win_key_action_to_input(WinKeyAction { key, pressed }));
                key_change = Some((key, pressed));
            }
            Event::Button { button, .. } => {
                if !press && !self.buttons.contains(&button) {
                    return Ok(());
                }
                let (flags, data) = encode_mouse_button_flags(button, press);
                batch.push(build_mouse_input(0, 0, data, flags));
                button_change = Some((button, press));
            }
            Event::Wheel {
                delta_x,
                delta_y,
                high_resolution,
                ..
            } => {
                for (delta, flags) in [(delta_x, MOUSEEVENTF_HWHEEL), (delta_y, MOUSEEVENTF_WHEEL)]
                {
                    if delta != 0 {
                        batch.push(build_mouse_input(
                            0,
                            0,
                            compute_wheel_mouse_data(delta, high_resolution) as u32,
                            flags,
                        ));
                    }
                }
            }
            Event::Text { text } => {
                batch = build_unicode_input_batch(&plan_unicode_text_inputs(&text))
            }
            Event::Pointer { .. } => {}
            Event::ReleaseAll => unreachable!(),
        }
        self.worker
            .guarded(batch, move || target.check(point, false).is_ok())
            .map_err(|_| Pause::FocusLost)?;
        if let Some((key, pressed)) = key_change {
            held::commit(&mut self.keys, key, pressed, Ok(())).map_err(|_| Pause::FocusLost)?;
        }
        if let Some((button, pressed)) = button_change {
            held::commit(&mut self.buttons, button, pressed, Ok(()))
                .map_err(|_| Pause::FocusLost)?;
        }
        let drag = if self.buttons.is_empty() {
            None
        } else {
            point.or(self.held.and_then(|old| old.3))
        };
        self.held = (!self.keys.is_empty() || !self.buttons.is_empty())
            .then_some((id, slot, generation, drag));
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/window_input_release.rs"]
mod tests;
