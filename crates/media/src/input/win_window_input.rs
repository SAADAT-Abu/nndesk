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
use nndesk_domain::SessionId;
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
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

/// 窗口输入被阻止的软原因，不解除视频流也不销毁解码器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBlockReason {
    FocusLost,
    Occluded,
    IntegrityDenied,
}

/// 单次窗口输入校验/注入的结构化结果；区分可恢复软阻塞与必须停流的硬屏障。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInputOutcome {
    Injected,
    Ignored,
    GeometryChanged,
    InputBlocked(InputBlockReason),
    HardPause(Pause),
}

impl WindowInputOutcome {
    /// 按线缆协议语义映射软阻塞（UIPI 仍归为遮挡，避免误报安全桌面）。
    pub fn wire_pause(self) -> Option<Pause> {
        match self {
            Self::InputBlocked(InputBlockReason::FocusLost) => Some(Pause::FocusLost),
            Self::InputBlocked(InputBlockReason::Occluded | InputBlockReason::IntegrityDenied) => {
                Some(Pause::Occluded)
            }
            Self::HardPause(reason) => Some(reason),
            Self::Injected | Self::Ignored | Self::GeometryChanged => None,
        }
    }

    /// 是否已经真正写入系统输入队列。
    pub const fn injected(self) -> bool {
        matches!(self, Self::Injected)
    }
}

/// 将旧暂停枚举归类为软输入阻塞或硬视频屏障。
fn outcome_from_pause(reason: Pause) -> WindowInputOutcome {
    match reason {
        Pause::FocusLost => WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost),
        Pause::Occluded => WindowInputOutcome::InputBlocked(InputBlockReason::Occluded),
        Pause::Minimized
        | Pause::UacOrSecureDesktop
        | Pause::Locked
        | Pause::BudgetSuspended
        | Pause::CaptureError => WindowInputOutcome::HardPause(reason),
    }
}

/// 判断事件是否可能申请输入归属：被动悬停、抬起、空滚轮与强制释放永不抢归属。
pub fn claims_input_ownership(event: &Event) -> bool {
    match event {
        Event::Pointer { .. } | Event::ReleaseAll => false,
        Event::Key { state, .. } | Event::Button { state, .. } => *state == KeyState::Pressed,
        Event::Text { text } => !text.is_empty(),
        Event::Wheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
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
    pub(super) fn allows(&self, handle: HWND) -> bool {
        let parent = hwnd(&self.window.token);
        handle == parent
            || self.owned.iter().any(|token| {
                hwnd(token) == handle
                    && self.discovery.validate(token)
                    && unsafe { GetWindow(handle, GW_OWNER) }.is_ok_and(|owner| owner == parent)
            })
    }

    /// 核验桌面安全、令牌仍有效、未最小化与几何仍一致；几何变动单独分类以便重新发现。
    fn check_base(&self) -> Result<(), WindowInputOutcome> {
        (self.desktop)().map_err(outcome_from_pause)?;
        let token = &self.window.token;
        if !self.discovery.validate(token) {
            return Err(WindowInputOutcome::HardPause(Pause::CaptureError));
        }
        if unsafe { IsIconic(hwnd(token)) }.as_bool() {
            return Err(WindowInputOutcome::HardPause(Pause::Minimized));
        }
        classify_geometry(bounds(token, true), self.window.rect)
    }

    /// 键盘/文本只核验前台归属与前台 UIPI，不因窗口中心被遮挡而拒绝键盘。
    pub(super) fn check_keyboard(&self) -> Result<(), WindowInputOutcome> {
        self.check_base()?;
        if !self.allows(unsafe { GetForegroundWindow() }) {
            return Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            ));
        }
        let mut probe = UipiTargetProbe::new();
        probe
            .check_foreground()
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// 位置类事件按真实目标像素命中测试，仅接受目标根窗及其已验证子控件/受控弹层。
    pub(super) fn check_positional(
        &self,
        pixel: Option<(i32, i32)>,
    ) -> Result<(), WindowInputOutcome> {
        self.check_base()?;
        let client = self.window.client_rect;
        let (left, top) = pixel.unwrap_or_else(|| {
            (
                client.x.saturating_add(client.width / 2),
                client.y.saturating_add(client.height / 2),
            )
        });
        let mut probe = UipiTargetProbe::new();
        probe
            .check_point(left, top)
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))?;
        let raw = unsafe { WindowFromPoint(POINT { x: left, y: top }) };
        if raw.0.is_null() {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        let root = unsafe { GetAncestor(raw, GA_ROOT) };
        let root = if root.0.is_null() { raw } else { root };
        if !self.allows(root) {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        if !self.allows(unsafe { GetForegroundWindow() }) {
            return Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            ));
        }
        Ok(())
    }
}

/// 几何与缓存外框不一致只归类为需要重新发现，不能误报遮挡或暂停视频。
fn classify_geometry(actual: Option<Rect>, expected: Rect) -> Result<(), WindowInputOutcome> {
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(WindowInputOutcome::GeometryChanged)
    }
}

/// 需要执行的目标校验类型。
#[derive(Clone, Copy)]
enum CheckKind {
    Keyboard,
    Positional(Option<(i32, i32)>),
}

impl InputTarget {
    /// 按事件类型运行对应校验并返回实际目标像素。
    fn check_event(
        &self,
        event: &Event,
    ) -> Result<(CheckKind, Option<(i32, i32)>), WindowInputOutcome> {
        match event {
            Event::Key { .. } | Event::Text { .. } => {
                self.check_keyboard()?;
                Ok((CheckKind::Keyboard, None))
            }
            Event::Pointer { pos } | Event::Button { pos, .. } | Event::Wheel { pos, .. } => {
                let point = map_point(self.window.rect, *pos, query_virtual_desktop_bounds())
                    .map(|(pixel, _)| pixel);
                if point.is_none() {
                    return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
                }
                self.check_positional(point)?;
                Ok((CheckKind::Positional(point), point))
            }
            Event::ReleaseAll => Ok((CheckKind::Keyboard, None)),
        }
    }

    /// 供最终注入线程复核的闭包使用，保持同类校验与真实目标像素一致。
    fn verify_kind(&self, kind: CheckKind) -> Result<(), WindowInputOutcome> {
        match kind {
            CheckKind::Keyboard => self.check_keyboard(),
            CheckKind::Positional(point) => self.check_positional(point),
        }
    }
}

type HeldTarget = (u64, u16, u64, Option<(i32, i32)>);

/// 当前唯一的前台输入归属；同一时刻只有该归属允许注入并持有按键/鼠标按下账本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputOwner {
    None,
    Desktop {
        session_id: SessionId,
        generation: u64,
    },
    AppWindow {
        session_id: SessionId,
        window_id: u64,
        generation: u64,
    },
}

impl InputOwner {
    /// 单应用会话回收与巡检只影响属于该连接的窗口归属，不扰动并存桌面。
    pub fn is_app_window_of(&self, session_id: SessionId) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                ..
            } if *owner == session_id
        )
    }
}

#[derive(Default)]
pub struct WindowInputEngine {
    worker: WinSendInputWorker,
    keys: HashSet<ResolvedWinKey>,
    buttons: HashSet<MouseButton>,
    held: Option<HeldTarget>,
    retry: bool,
}

/// 全局串行输入归属与注入协调器；锁只跨越单次同步状态转换/注入，绝不跨 `.await` 或会话寿命持有。
struct InputCoordinator {
    owner: InputOwner,
    app: WindowInputEngine,
    desktop_held: Option<(InputOwner, HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    epoch: u64,
}

static SHARED_INPUT: OnceLock<Mutex<InputCoordinator>> = OnceLock::new();

fn coordinator() -> MutexGuard<'static, InputCoordinator> {
    SHARED_INPUT
        .get_or_init(|| {
            Mutex::new(InputCoordinator {
                owner: InputOwner::None,
                app: WindowInputEngine::default(),
                desktop_held: None,
                epoch: 0,
            })
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 为桌面注入器分配唯一会话归属；同一进程内多个桌面连接互不冒领。
pub(super) fn desktop_input_owner() -> InputOwner {
    InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    }
}

impl InputCoordinator {
    /// 切换归属前完整释放前任持键/按钮，失败则保持原归属阻塞新注入，防止残留按键跨会话卡住。
    fn transition_locked(&mut self, next: &InputOwner) -> Result<bool, AppError> {
        self.transition_with(
            next,
            |app| app.release_all_modifiers(),
            |app, keys, buttons| app.release_snapshot(keys, buttons),
        )
    }

    /// 可注入释放操作的归属切换内核，供回归测试验证失败保留与释放顺序而不触碰真实系统输入。
    fn transition_with(
        &mut self,
        next: &InputOwner,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if self.owner == *next {
            return Ok(false);
        }
        match &self.owner {
            InputOwner::None => {}
            InputOwner::AppWindow { .. } => release_app(&mut self.app)?,
            InputOwner::Desktop { .. } => {
                if let Some((held_owner, mut keys, mut buttons)) = self.desktop_held.take()
                    && held_owner == self.owner
                    && let Err(error) = release_desktop(&mut self.app, &mut keys, &mut buttons)
                {
                    self.desktop_held = Some((held_owner, keys, buttons));
                    return Err(error);
                }
            }
        }
        self.owner = next.clone();
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 应用窗口事件的归属决策与注入内核（可注入释放与注入闭包，供回归测试复现迟到事件）。
    ///
    /// 决策顺序是根因修复点：先看事件是否允许接管（释放类一律不允许），再看目标是否通过前台预检，
    /// 最后才驱逐现有归属。
    fn dispatch_app_event_with(
        &mut self,
        owner: &InputOwner,
        event: &Event,
        eligible: bool,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
        inject: impl FnOnce(&mut WindowInputEngine) -> WindowInputOutcome,
    ) -> WindowInputOutcome {
        if self.owner != *owner {
            if *event == Event::ReleaseAll || !eligible {
                return WindowInputOutcome::Ignored;
            }
            if self
                .transition_with(owner, &mut release_app, &mut release_desktop)
                .is_err()
            {
                return WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied);
            }
        }
        inject(&mut self.app)
    }

    /// 仅释放属于指定应用会话的当前归属；可注入释放操作便于测试确认桌面归属不受影响。
    fn release_app_session_with(
        &mut self,
        session_id: SessionId,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of(session_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 仅在当前归属仍为调用方时同步桌面持键快照，供下次切换释放。
    fn sync_desktop_held(
        &mut self,
        owner: &InputOwner,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        if self.owner != *owner {
            return;
        }
        if keys.is_empty() && buttons.is_empty() {
            self.desktop_held = None;
        } else {
            self.desktop_held = Some((owner.clone(), keys.clone(), buttons.clone()));
        }
    }
}

/// 桌面注入守卫：进入时确保当前归属并返回是否需要清理本地陈旧账本。
pub(super) struct DesktopInputGuard {
    inner: MutexGuard<'static, InputCoordinator>,
    reset: bool,
}

impl DesktopInputGuard {
    /// 当另一归属曾介入并释放旧持键后，注入器必须清空本地陈旧按下集再处理新事件。
    pub(super) fn reset_local(&self) -> bool {
        self.reset
    }

    /// 单次同步注入结束后提交当前持键快照，供归属切换时释放。
    pub(super) fn sync_held(
        &mut self,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        let owner = self.inner.owner.clone();
        self.inner.sync_desktop_held(&owner, keys, buttons);
    }
}

/// 桌面注入操作进入当前归属；释放失败时拒绝注入并保留原归属等待重试。
pub(super) fn enter_desktop_input(owner: &InputOwner) -> Result<DesktopInputGuard, AppError> {
    let mut inner = coordinator();
    let reset = inner.transition_locked(owner)?;
    Ok(DesktopInputGuard { inner, reset })
}

/// 仅在调用方已是当前归属时取得释放守卫，避免非前台桌面断开时抢走 RemoteApp 输入。
pub(super) fn enter_desktop_input_if_owner(owner: &InputOwner) -> Option<DesktopInputGuard> {
    let inner = coordinator();
    (inner.owner == *owner).then_some(DesktopInputGuard {
        inner,
        reset: false,
    })
}

/// 桌面注入器销毁时仅释放自己持有的归属，绝不影响正在使用的 RemoteApp 归属。
pub(super) fn release_desktop_input(
    owner: &InputOwner,
    keys: &HashSet<ResolvedWinKey>,
    buttons: &HashSet<MouseButton>,
) {
    let mut inner = coordinator();
    if inner.owner != *owner {
        return;
    }
    if !keys.is_empty() || !buttons.is_empty() {
        let mut keys = keys.clone();
        let mut buttons = buttons.clone();
        if let Err(error) = inner.app.release_snapshot(&mut keys, &mut buttons) {
            tracing::warn!(%error, "释放桌面持键失败，保留归属等待下次交接重试");
            inner.desktop_held = Some((owner.clone(), keys, buttons));
            return;
        }
    }
    inner.desktop_held = None;
    inner.owner = InputOwner::None;
    inner.epoch = inner.epoch.wrapping_add(1);
}

/// 应用窗口输入按当前事件窗口原子进入归属；迟到释放绝不得抢走当前前台归属。
///
/// 设计约束（根因）：早期实现在尚未校验事件语义与目标前台状态前就调用 `transition_locked`，
/// 于是旧的 RemoteApp 会话失焦后延迟到达的 `ReleaseAll` / 抬键 / 鼠标抬起，会把自己重新变成
/// 输入归属并释放当前桌面会话按住的 Ctrl，导致后续 `Ctrl+V` 退化为普通 `V`。这里把“取得归属”
/// 与“处理事件”彻底分开。
pub fn inject_window_input(
    owner: InputOwner,
    session: &WindowSession,
    target: InputTarget,
    slot: u16,
    generation: u64,
    event: Event,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if inner.owner != owner {
        let window_id = target.window.window_id;
        if session.bound(window_id, slot, generation) != Some(&target.window) {
            return WindowInputOutcome::Ignored;
        }
        if !claims_input_ownership(&event) {
            return WindowInputOutcome::Ignored;
        }
        // 只有可能驱逐其他归属时才按事件类型核验真实目标；绝不把悬停/抬起变成暂停。
        if let Err(outcome) = target.check_event(&event) {
            return outcome;
        }
    }
    let inject_event = event.clone();
    inner.dispatch_app_event_with(
        &owner,
        &event,
        true,
        |app| app.release_all_modifiers(),
        |app, keys, buttons| app.release_snapshot(keys, buttons),
        |app| app.inject(session, target, slot, generation, inject_event),
    )
}

/// 仅当当前归属属于该单应用会话时巡检其持键；桌面控制期间不干扰远程桌面。
pub fn inspect_window_input(
    session_id: SessionId,
    target: Option<&InputTarget>,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if !inner.owner.is_app_window_of(session_id) {
        return WindowInputOutcome::Ignored;
    }
    inner.app.inspect(target)
}

/// 将 worker 屏障错误转回普通 AppError，保持释放重试路径兼容。
fn outcome_to_app_error(outcome: WindowInputOutcome) -> AppError {
    match outcome {
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied) => {
            AppError::PermissionDenied("窗口输入被系统完整性隔离拦截".into())
        }
        other => AppError::Media(format!("窗口输入未完成：{other:?}")),
    }
}

/// 释放失败只在无法归还旧归属时升级为硬屏障，绝不误报安全桌面。
fn release_error_outcome(error: AppError) -> WindowInputOutcome {
    match error {
        AppError::PermissionDenied(_) => {
            WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
        }
        _ => WindowInputOutcome::HardPause(Pause::CaptureError),
    }
}

/// 返回当前属于该单应用会话的持键绑定三元组，其他归属持键不会泄漏给本会话。
pub fn held_window_input(session_id: SessionId) -> Option<(u64, u16, u64)> {
    let inner = coordinator();
    inner
        .owner
        .is_app_window_of(session_id)
        .then(|| inner.app.held_target())
        .flatten()
}

/// 关闭单应用仅撤销并释放自己的持键归属；若当前正由桌面持有则保持不动。
pub fn release_window_input(session_id: SessionId) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_session_with(session_id, |app| app.release_all_modifiers())
    {
        tracing::error!(%error, %session_id, "窗口持键释放失败，保留归属等待下次切换重试");
    }
}

impl WindowInputEngine {
    /// 从独立快照批次释放旧归属持键，部分投递后仍可幂等重试。
    fn release_snapshot(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
    ) -> Result<(), AppError> {
        if keys.is_empty() && buttons.is_empty() {
            return Ok(());
        }
        for attempt in 1..=3 {
            match held::release(keys, buttons, |batch| self.worker.dispatch_inputs(batch)) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error, "重试释放交接前输入"),
            }
        }
        unreachable!()
    }
    /// 即使没有后续输入，也必须对拖动和长按进行失焦巡检。
    pub fn held_target(&self) -> Option<(u64, u16, u64)> {
        self.held
            .map(|(id, slot, generation, _)| (id, slot, generation))
    }

    /// 先核验绑定，再检测桌面和遮挡；失败立即释放但不误将软失焦升级为硬停流。
    pub fn inspect(&mut self, target: Option<&InputTarget>) -> WindowInputOutcome {
        let Some((_, _, _, point)) = self.held else {
            return WindowInputOutcome::Ignored;
        };
        let status = match target {
            None => Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            )),
            Some(target) => {
                if self.buttons.is_empty() {
                    target.check_keyboard()
                } else {
                    target.check_positional(point)
                }
            }
        };
        if status.is_ok() && !self.retry {
            return WindowInputOutcome::Ignored;
        }
        let released = self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        });
        match (status, released) {
            (Ok(()), Ok(())) => WindowInputOutcome::Ignored,
            (Ok(()), Err(error)) => release_error_outcome(error),
            (Err(outcome), Ok(())) => outcome,
            (Err(outcome), Err(error)) => {
                if matches!(outcome, WindowInputOutcome::HardPause(_)) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// 失败保留原集合并锁住后续注入，限定重试次数避免关停卡死。
    pub fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        })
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
    ) -> WindowInputOutcome {
        let id = target.window.window_id;
        if session.bound(id, slot, generation) != Some(&target.window) {
            return WindowInputOutcome::Ignored;
        }
        if self.retry
            || self
                .held_target()
                .is_some_and(|old| old != (id, slot, generation))
            || event == Event::ReleaseAll
        {
            if let Err(error) = self.release_all_modifiers() {
                return release_error_outcome(error);
            }
            if event == Event::ReleaseAll {
                return WindowInputOutcome::Injected;
            }
        }
        let outcome = self.send(target, slot, generation, event);
        if !matches!(
            outcome,
            WindowInputOutcome::Injected | WindowInputOutcome::Ignored
        ) && let Err(error) = self.release_all_modifiers()
        {
            tracing::warn!(%error, "窗口输入受阻后释放持键失败");
        }
        outcome
    }

    /// 单批次原子提交移动与点击，绝不构造相对输入；最终屏障结果原样向上传递。
    fn send(
        &mut self,
        target: InputTarget,
        slot: u16,
        generation: u64,
        event: Event,
    ) -> WindowInputOutcome {
        let id = target.window.window_id;
        let mut batch = Vec::new();
        let mut point = None;
        let kind;
        let mut key_change = None;
        let mut button_change = None;

        match &event {
            Event::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            } => {
                let Some(key) = resolve_win_key(*scancode, *hid_usage) else {
                    return WindowInputOutcome::Ignored;
                };
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.keys.contains(&key) {
                    return WindowInputOutcome::Ignored;
                }
                let mut modifiers = *modifiers;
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
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = target.check_keyboard() {
                    return outcome;
                }
                batch.push(win_key_action_to_input(WinKeyAction { key, pressed }));
                key_change = Some((key, pressed));
                kind = CheckKind::Keyboard;
            }
            Event::Text { text } => {
                if text.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = target.check_keyboard() {
                    return outcome;
                }
                batch = build_unicode_input_batch(&plan_unicode_text_inputs(text));
                if batch.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                kind = CheckKind::Keyboard;
            }
            Event::Pointer { pos } => {
                let passive_pointer = self.buttons.is_empty();
                let Some((pixel, (left, top))) =
                    map_point(target.window.rect, *pos, query_virtual_desktop_bounds())
                else {
                    return if passive_pointer {
                        WindowInputOutcome::Ignored
                    } else {
                        WindowInputOutcome::InputBlocked(InputBlockReason::Occluded)
                    };
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return if passive_pointer {
                        match outcome {
                            WindowInputOutcome::InputBlocked(_) => WindowInputOutcome::Ignored,
                            other => other,
                        }
                    } else {
                        outcome
                    };
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Button { pos, button, state } => {
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.buttons.contains(button) {
                    return WindowInputOutcome::Ignored;
                }
                let Some((pixel, (left, top))) =
                    map_point(target.window.rect, *pos, query_virtual_desktop_bounds())
                else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return outcome;
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                let (flags, data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, data, flags));
                button_change = Some((*button, pressed));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Wheel {
                pos,
                delta_x,
                delta_y,
                high_resolution,
            } => {
                if *delta_x == 0 && *delta_y == 0 {
                    return WindowInputOutcome::Ignored;
                }
                let Some((pixel, (left, top))) =
                    map_point(target.window.rect, *pos, query_virtual_desktop_bounds())
                else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return outcome;
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                for (delta, flags) in [
                    (*delta_x, MOUSEEVENTF_HWHEEL),
                    (*delta_y, MOUSEEVENTF_WHEEL),
                ] {
                    if delta != 0 {
                        batch.push(build_mouse_input(
                            0,
                            0,
                            compute_wheel_mouse_data(delta, *high_resolution) as u32,
                            flags,
                        ));
                    }
                }
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::ReleaseAll => unreachable!("ReleaseAll 已在 inject 中处理"),
        }

        let guard_target = target;
        let outcome = match self
            .worker
            .guarded(batch, move || guard_target.verify_kind(kind))
        {
            Ok(()) => WindowInputOutcome::Injected,
            Err(outcome) => outcome,
        };
        if outcome != WindowInputOutcome::Injected {
            return outcome;
        }
        if let Some((key, pressed)) = key_change
            && let Err(error) = held::commit(&mut self.keys, key, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口按键记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        if let Some((button, pressed)) = button_change
            && let Err(error) = held::commit(&mut self.buttons, button, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口鼠标记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        let drag = if self.buttons.is_empty() {
            None
        } else {
            point.or(self.held.and_then(|old| old.3))
        };
        self.held = (!self.keys.is_empty() || !self.buttons.is_empty())
            .then_some((id, slot, generation, drag));
        WindowInputOutcome::Injected
    }
}

#[cfg(test)]
#[path = "../../tests/unit/window_input_release.rs"]
mod tests;
