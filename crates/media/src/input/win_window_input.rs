//! 每个连接只允许一个持键目标；最终身份检查和注入在同一输入线程执行。
//! @author kongweiguang

use super::{
    VirtualDesktopBounds,
    win_sendinput::*,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, query_virtual_desktop_bounds,
        shared_win_sendinput_worker,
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
    Some((pixel, absolute_from_pixel(pixel, desktop)?))
}

/// 将已可信的物理像素转换为虚拟桌面绝对坐标，供几何降级时的配对鼠标释放复用。
fn absolute_from_pixel(pixel: (i32, i32), desktop: VirtualDesktopBounds) -> Option<(i32, i32)> {
    let axis = |screen: i32, origin: i32, size: u32| {
        let offset = i64::from(screen) - i64::from(origin);
        (size > 0 && size <= 65536 && (0..i64::from(size)).contains(&offset))
            .then(|| (((offset * 2 + 1) * 32768) / i64::from(size)) as i32)
    };
    Some((
        axis(pixel.0, desktop.left, desktop.width)?,
        axis(pixel.1, desktop.top, desktop.height)?,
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

/// 释放校验只豁免几何变化，窗口实例、桌面、权限和归属错误仍原样返回。
fn release_validation(
    result: Result<(), WindowInputOutcome>,
    is_release: bool,
) -> Result<(), WindowInputOutcome> {
    match result {
        Err(WindowInputOutcome::GeometryChanged) if is_release => Ok(()),
        other => other,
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

/// 将原生句柄数值转换为 Windows HWND，仅在系统适配层使用。
fn raw_hwnd(handle: u64) -> HWND {
    HWND(handle as usize as *mut std::ffi::c_void)
}

/// 窗口输入的系统查询边界；生产使用 Win32，回归可在同一调用链注入确定性事实。
pub trait WindowInputSystem: Send + Sync {
    fn is_iconic(&self, handle: u64) -> bool;
    fn foreground_window(&self) -> u64;
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect>;
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome>;
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome>;
    fn window_root_at(&self, point: (i32, i32)) -> u64;
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds;
}

/// 默认 Win32 系统实现，保留原有 DWM、前台、UIPI 和命中测试语义。
pub struct Win32InputSystem;

impl WindowInputSystem for Win32InputSystem {
    /// 读取真实最小化状态。
    fn is_iconic(&self, handle: u64) -> bool {
        unsafe { IsIconic(raw_hwnd(handle)) }.as_bool()
    }

    /// 读取当前真实前台窗口。
    fn foreground_window(&self) -> u64 {
        unsafe { GetForegroundWindow() }.0 as u64
    }

    /// 读取已验证实例的最新外框。
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect> {
        bounds(token, extended_frame)
    }

    /// 在前台执行 UIPI 完整性检查。
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_foreground()
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// 在指定像素执行 UIPI 完整性检查。
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_point(point.0, point.1)
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// 返回指定像素的根窗口；空命中返回 0，祖先查询失败时保留原始窗口。
    fn window_root_at(&self, point: (i32, i32)) -> u64 {
        let raw = unsafe {
            WindowFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        };
        if raw.0.is_null() {
            return 0;
        }
        let root = unsafe { GetAncestor(raw, GA_ROOT) };
        if root.0.is_null() {
            raw.0 as u64
        } else {
            root.0 as u64
        }
    }

    /// 读取真实虚拟桌面原点和尺寸，供所有坐标映射共用。
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
        query_virtual_desktop_bounds()
    }
}

#[derive(Clone)]
pub struct InputTarget {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub window: Window,
    pub owned: Vec<WindowInstanceToken>,
    pub desktop: Arc<dyn Fn() -> Result<(), Pause> + Send + Sync>,
    pub system: Arc<dyn WindowInputSystem>,
}

impl InputTarget {
    /// 仅目标自身和实时强归属瞬态可继承输入；模态、弱浮层和无关兄弟窗口一律拒绝。
    pub fn allows(&self, handle: HWND) -> bool {
        let parent = hwnd(&self.window.token);
        if handle == parent {
            return self.discovery.validate(&self.window.token);
        }
        self.owned.iter().any(|token| {
            hwnd(token) == handle && self.discovery.validate_owned(&self.window.token, token)
        })
    }

    /// 先核验安全桌面、实例令牌与最小化等硬屏障，确保安全失败优先于几何重扫。
    fn check_environment(&self) -> Result<(), WindowInputOutcome> {
        (self.desktop)().map_err(outcome_from_pause)?;
        let token = &self.window.token;
        if !self.discovery.validate(token) {
            return Err(WindowInputOutcome::HardPause(Pause::CaptureError));
        }
        if self.system.is_iconic(token.handle.0) {
            return Err(WindowInputOutcome::HardPause(Pause::Minimized));
        }
        Ok(())
    }

    /// 核验目标或其验证归属弹层仍在前台且未被 UIPI 拦截，独立于几何缓存。
    fn check_foreground(&self) -> Result<(), WindowInputOutcome> {
        if !self.allows(raw_hwnd(self.system.foreground_window())) {
            return Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            ));
        }
        self.system.check_foreground_integrity()?;
        Ok(())
    }

    /// 读取最新 DWM 外框判断缓存几何是否已过期，供拖拽巡检只触发重扫而不释放持键。
    fn geometry_changed(&self) -> bool {
        self.system.bounds(&self.window.token, true) != Some(self.window.rect)
    }

    /// 注入前用最新已验证外框刷新映射矩形；刷新失败返回 GeometryChanged 以保留持键状态。
    fn refresh_geometry(&mut self) -> Result<bool, WindowInputOutcome> {
        self.check_environment()?;
        let Some(actual) = self.system.bounds(&self.window.token, true) else {
            return Err(WindowInputOutcome::GeometryChanged);
        };
        if actual == self.window.rect {
            Ok(false)
        } else {
            self.window.rect = actual;
            Ok(true)
        }
    }

    /// 键盘/文本只核验环境、前台归属与前台 UIPI，不因窗口中心被遮挡而拒绝键盘。
    pub(super) fn check_keyboard(&self) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )
    }

    /// 位置类事件按真实目标像素命中测试，仅接受目标根窗及其已验证子控件/受控弹层。
    pub(super) fn check_positional(
        &self,
        pixel: Option<(i32, i32)>,
    ) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        let client = self.window.client_rect;
        let (left, top) = pixel.unwrap_or_else(|| {
            (
                client.x.saturating_add(client.width / 2),
                client.y.saturating_add(client.height / 2),
            )
        });
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )?;
        self.system.check_point_integrity((left, top))?;
        let root = self.system.window_root_at((left, top));
        if root == 0 {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        if !self.allows(raw_hwnd(root)) {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        Ok(())
    }

    /// 巡检持键/拖拽：安全失败优先，几何变化相对上次映射矩形时也只返回重扫而不释放输入。
    fn inspect_held(
        &self,
        point: Option<(i32, i32)>,
        mapped_rect: Option<Rect>,
        keyboard_only: bool,
    ) -> Result<(), WindowInputOutcome> {
        resolve_inspection(
            self.check_environment(),
            self.check_foreground(),
            self.geometry_changed() || mapped_rect.is_some_and(|rect| rect != self.window.rect),
            keyboard_only,
            || self.check_positional(point),
        )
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

/// 最终输入线程上的校验闭包，测试 guard 与生产 worker 共用同一类型。
type WindowGuard = Box<dyn FnOnce() -> Result<(), WindowInputOutcome> + Send + 'static>;

/// 一次窗口输入的完整路由和事件，避免参数列表随身份字段继续膨胀。
pub struct InputDispatch {
    pub target: InputTarget,
    pub slot: u16,
    pub generation: u64,
    pub input_epoch: u64,
    pub event: Event,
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
                let point = map_point(self.window.rect, *pos, self.system.virtual_desktop_bounds())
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

/// 同窗几何/DPI 换代或槽位重绑时传给输入账本的完整改绑描述。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInputRebind {
    /// 保持不变的逻辑窗口编号。
    pub window_id: u64,
    /// 改绑前的流槽位。
    pub old_slot: u16,
    /// 改绑前的目录代次。
    pub old_generation: u64,
    /// 改绑后的新流槽位。
    pub new_slot: u16,
    /// 改绑后的新目录代次。
    pub new_generation: u64,
    /// 必须一致的最新原生 HWND 句柄，身份变化一律拒绝改绑。
    pub handle: u64,
    /// 连续重绑前后必须相同；终止边界不允许通过改绑保留持键。
    pub input_epoch: u64,
}

/// 当前持键/拖拽的完整账本，额外携带原生 HWND 身份防止跨实例重绑偷带旧按下状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldInput {
    window_id: u64,
    stream_slot: u16,
    generation: u64,
    handle: u64,
    input_epoch: u64,
    point: Option<(i32, i32)>,
    mapped_rect: Rect,
}

impl HeldInput {
    /// 返回协议绑定三元组，供宿主与输入归属匹配。
    fn binding(&self) -> (u64, u16, u64) {
        (self.window_id, self.stream_slot, self.generation)
    }
}

/// 判断一次注入结果是否必须立即释放持键；几何重扫与被动忽略不得合成抬起。
pub(super) fn outcome_requires_release(outcome: WindowInputOutcome) -> bool {
    matches!(
        outcome,
        WindowInputOutcome::InputBlocked(_) | WindowInputOutcome::HardPause(_)
    )
}

/// 综合巡检结果：安全/前台失败立即返回释放原因，仅几何变化优先返回重扫而不做命中判定。
fn resolve_inspection(
    environment: Result<(), WindowInputOutcome>,
    foreground: Result<(), WindowInputOutcome>,
    geometry_changed: bool,
    keyboard_only: bool,
    positional: impl FnOnce() -> Result<(), WindowInputOutcome>,
) -> Result<(), WindowInputOutcome> {
    environment?;
    foreground?;
    if geometry_changed {
        return Err(WindowInputOutcome::GeometryChanged);
    }
    if keyboard_only { Ok(()) } else { positional() }
}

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

    /// 仅匹配同一会话内的指定窗口，确保单窗口暂停不会误清同会话其他窗口持键。
    pub fn is_app_window_of_window(&self, session_id: SessionId, window_id: u64) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                window_id: owner_window,
                ..
            } if *owner == session_id && *owner_window == window_id
        )
    }
}

pub struct WindowInputEngine {
    worker: Arc<WinSendInputWorker>,
    keys: HashSet<ResolvedWinKey>,
    buttons: HashSet<MouseButton>,
    held: Option<HeldInput>,
    retry: bool,
    /// 同窗改绑后尚未收到新指针移动或按键事件前抑制旧 `mapped_rect` 比较，避免 83 Hz 假几何重扫风暴。
    rebound_pending_pointer: bool,
}

impl Default for WindowInputEngine {
    /// 单应用窗口输入引擎默认绑定进程共享输入线程，与桌面注入及物理输入锁保持同线程契约。
    fn default() -> Self {
        Self::with_worker(shared_win_sendinput_worker())
    }
}

impl WindowInputEngine {
    /// 返回绑定的共享输入线程工作器引用（供契约测试核对与桌面注入/BlockInput 同线程）。
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// 显式绑定输入线程工作器，供隔离测试验证持键释放逻辑而不触发真实系统输入。
    pub fn with_worker(worker: Arc<WinSendInputWorker>) -> Self {
        Self {
            worker,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            held: None,
            retry: false,
            rebound_pending_pointer: false,
        }
    }
}

/// 全局串行输入归属与注入协调器；锁只跨越单次同步状态转换/注入，绝不跨 `.await` 或会话寿命持有。
pub struct InputCoordinator {
    owner: InputOwner,
    app: WindowInputEngine,
    desktop_held: Option<(InputOwner, HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    epoch: u64,
}

impl Default for InputCoordinator {
    /// 创建独立隔离的输入归属协调器实例，供测试或隔离上下文验证状态转换。
    fn default() -> Self {
        Self {
            owner: InputOwner::None,
            app: WindowInputEngine::with_worker(Arc::new(WinSendInputWorker::new())),
            desktop_held: None,
            epoch: 0,
        }
    }
}

static SHARED_INPUT: OnceLock<Mutex<InputCoordinator>> = OnceLock::new();

/// 取得全局输入归属协调器锁，锁只覆盖单次同步状态转换或注入，不跨异步边界。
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

    /// 仅释放属于指定应用会话且指定窗口的当前归属，同会话兄弟窗口与桌面持键均不受影响。
    fn release_app_window_with(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of_window(session_id, window_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 返回当前属于该应用会话的持键绑定三元组，用于多窗口隔离与重绑验证。
    pub fn held_window_input(&self, session_id: SessionId) -> Option<(u64, u16, u64)> {
        self.owner
            .is_app_window_of(session_id)
            .then(|| self.app.held_target())
            .flatten()
    }

    /// 返回当前活跃输入归属引用，供多窗口及跨会话隔离测试核验。
    pub fn owner(&self) -> &InputOwner {
        &self.owner
    }

    /// 隔离上下文注入入口：沿完整生产路由校验与账本更新，仅将最终系统批注入替换为回调。
    pub fn inject_app_with_sink(
        &mut self,
        owner: InputOwner,
        session: &WindowSession,
        dispatch: InputDispatch,
        dispatch_batch: impl FnMut(usize) -> Result<(), WindowInputOutcome>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        if self.owner != owner
            && let Err(outcome) =
                precheck_takeover_target(session, &target, slot, generation, &event)
        {
            return outcome;
        }
        let inject_event = event.clone();
        let dispatch_cell = std::cell::RefCell::new(dispatch_batch);
        self.dispatch_app_event_with(
            &owner,
            &event,
            true,
            |app| {
                app.release_with(|_, batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app, keys, buttons| {
                app.release_snapshot_with(keys, buttons, |batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app| {
                app.inject_with_hooks(
                    session,
                    InputDispatch {
                        target,
                        slot,
                        generation,
                        input_epoch,
                        event: inject_event,
                    },
                    |batch, verify| {
                        verify()?;
                        (dispatch_cell.borrow_mut())(batch.len())
                    },
                    |_, batch| {
                        (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                    },
                )
            },
        )
    }

    /// 隔离上下文按 `(session_id, window_id)` 定向释放持键，回调返回实际释放的 `INPUT` 条数。
    pub fn release_app_window_with_sink(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_window_with(session_id, window_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// 隔离上下文按 `session_id` 会话级释放持键，用于锁屏/安全桌面与会话关闭校验。
    pub fn release_app_session_with_sink(
        &mut self,
        session_id: SessionId,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_session_with(session_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// 同一原生窗因尺寸/DPI 世代或槽位重绑时在归属内改绑持键账本，不触发任何合成释放。
    pub fn rebind_app_window(&mut self, session_id: SessionId, rebind: WindowInputRebind) -> bool {
        let InputOwner::AppWindow {
            session_id: owner_session,
            window_id: owner_window,
            generation: owner_generation,
        } = &mut self.owner
        else {
            return false;
        };
        if *owner_session != session_id
            || *owner_window != rebind.window_id
            || *owner_generation != rebind.old_generation
        {
            return false;
        }
        if !self.app.rebind_binding(rebind) {
            return false;
        }
        *owner_generation = rebind.new_generation;
        self.epoch = self.epoch.wrapping_add(1);
        true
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

/// 跨归属接管前按绑定、夺权事件语义与实时几何预检目标，避免移动后旧外框在预检阶段误报 `GeometryChanged`，
/// 同时保留未改写的原始 `target` 供后续 `session.bound` 精确绑定核验。
fn precheck_takeover_target(
    session: &WindowSession,
    target: &InputTarget,
    slot: u16,
    generation: u64,
    event: &Event,
) -> Result<(), WindowInputOutcome> {
    let window_id = target.window.window_id;
    if session.bound(window_id, slot, generation) != Some(&target.window) {
        return Err(WindowInputOutcome::Ignored);
    }
    if !claims_input_ownership(event) {
        return Err(WindowInputOutcome::Ignored);
    }
    let mut refreshed = target.clone();
    refreshed.refresh_geometry()?;
    refreshed.check_event(event)?;
    Ok(())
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
    input_epoch: u64,
    event: Event,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if inner.owner != owner
        && let Err(outcome) = precheck_takeover_target(session, &target, slot, generation, &event)
    {
        return outcome;
    }
    let inject_event = event.clone();
    inner.dispatch_app_event_with(
        &owner,
        &event,
        true,
        |app| app.release_all_modifiers(),
        |app, keys, buttons| app.release_snapshot(keys, buttons),
        |app| app.inject(session, target, slot, generation, input_epoch, inject_event),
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

/// 同窗几何/DPI 换代或槽位重绑时改绑持键绑定，HWND 身份变化或非当前归属时返回否由宿主释放。
pub fn rebind_window_input(session_id: SessionId, rebind: WindowInputRebind) -> bool {
    let mut inner = coordinator();
    inner.rebind_app_window(session_id, rebind)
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

/// 单窗口暂停或旧协议换代失败时，原子校验 `(session_id, window_id)` 后仅释放该窗口持键，
/// 绝不误清同会话其他活跃窗口或并存桌面的持键。
pub fn release_window_input_for_window(session_id: SessionId, window_id: u64) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_window_with(session_id, window_id, |app| app.release_all_modifiers())
    {
        tracing::error!(
            %error,
            %session_id,
            window_id,
            "单窗口持键释放失败，保留归属等待下次切换重试"
        );
    }
}

impl WindowInputEngine {
    /// 从独立快照批次释放旧归属持键，部分投递后仍可幂等重试。
    fn release_snapshot(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
    ) -> Result<(), AppError> {
        let worker = self.worker.clone();
        self.release_snapshot_with(keys, buttons, |batch| worker.dispatch_inputs(batch))
    }

    /// 可注入发送闭包的快照释放内核，供协调器与隔离测试共用同一重试逻辑。
    fn release_snapshot_with(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
        mut send: impl FnMut(Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if keys.is_empty() && buttons.is_empty() {
            return Ok(());
        }
        for attempt in 1..=3 {
            match held::release(keys, buttons, &mut send) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error, "重试释放交接前输入"),
            }
        }
        unreachable!()
    }
    /// 同一原生窗口换代/重槽时只改绑内部账本；旧协议零 epoch（`input_epoch == 0`）、
    /// HWND 身份变化或旧绑定不匹配均拒绝改绑，防止释放包无法路由导致远端永久卡键。
    pub fn rebind_binding(&mut self, rebind: WindowInputRebind) -> bool {
        let Some(held) = self.held.as_mut() else {
            return false;
        };
        if rebind.input_epoch == 0
            || held.input_epoch == 0
            || held.window_id != rebind.window_id
            || held.stream_slot != rebind.old_slot
            || held.generation != rebind.old_generation
            || held.handle != rebind.handle
            || held.input_epoch != rebind.input_epoch
        {
            return false;
        }
        held.stream_slot = rebind.new_slot;
        held.generation = rebind.new_generation;
        self.rebound_pending_pointer = true;
        true
    }

    /// 即使没有后续输入，也必须对拖动和长按进行失焦巡检。
    pub fn held_target(&self) -> Option<(u64, u16, u64)> {
        self.held.map(|held| held.binding())
    }

    /// 先核验绑定，再检测桌面和遮挡；几何变化仅保留持键待重扫，安全失败立即释放。
    pub fn inspect(&mut self, target: Option<&InputTarget>) -> WindowInputOutcome {
        let Some(held) = self.held else {
            return WindowInputOutcome::Ignored;
        };
        let status = match target {
            None => Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            )),
            Some(target) => target.inspect_held(
                held.point,
                (!self.buttons.is_empty() && !self.rebound_pending_pointer)
                    .then_some(held.mapped_rect),
                self.buttons.is_empty(),
            ),
        };
        if status == Err(WindowInputOutcome::GeometryChanged) {
            return WindowInputOutcome::GeometryChanged;
        }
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
            self.held = None;
            self.retry = false;
            self.rebound_pending_pointer = false;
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
                    self.rebound_pending_pointer = false;
                    return Ok(());
                }
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error,"重试释放窗口输入"),
            }
        }
        unreachable!()
    }

    /// worker 最终失败后确定性补偿；失败保留待释放账本，成功才清零并报告释放完成。
    fn compensate_release_with(
        &mut self,
        outcome: WindowInputOutcome,
        send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        match self.release_with(send) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(error) => {
                tracing::warn!(%error, "窗口释放补偿失败，保留账本等待确定性重试");
                if outcome_requires_release(outcome) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// 绑定不符直接丢弃，不能借旧事件释放新窗口的持键。
    ///
    /// 只有精确绑定或同一 input_epoch 的连续别名才能释放；跨连接、暂停和撤权旧事件一律拒绝。
    pub fn inject(
        &mut self,
        session: &WindowSession,
        target: InputTarget,
        slot: u16,
        generation: u64,
        input_epoch: u64,
        event: Event,
    ) -> WindowInputOutcome {
        let worker = self.worker.clone();
        let release_worker = self.worker.clone();
        self.inject_with_hooks(
            session,
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            move |batch, guard| worker.guarded(batch, guard),
            move |_, batch| {
                release_worker
                    .guarded(batch, || Ok(()))
                    .map_err(outcome_to_app_error)
            },
        )
    }

    /// 共用注入校验与账本内核，允许隔离测试替换最终 `SendInput` 派发与释放补偿。
    fn inject_with_hooks(
        &mut self,
        session: &WindowSession,
        dispatch: InputDispatch,
        guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        mut compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let exact_bound = session.bound(id, slot, generation) == Some(&target.window);
        let release_route = (is_release && input_epoch != 0)
            .then(|| session.resolve_input_route(id, slot, generation, input_epoch, &target.window))
            .flatten();
        let epoch_valid = input_epoch == 0 || session.input_epoch(id) == Some(input_epoch);
        if !epoch_valid || (!exact_bound && release_route.is_none()) {
            return WindowInputOutcome::Ignored;
        }
        if is_release
            && self.held.is_some_and(|held| {
                held.window_id != id || held.handle != handle || held.input_epoch != input_epoch
            })
        {
            return WindowInputOutcome::Ignored;
        }
        let (slot, generation, input_epoch) = release_route
            .map_or((slot, generation, input_epoch), |route| {
                (route.stream_slot, route.generation, route.input_epoch)
            });
        // 合法连续重绑只改写账本绑定，配对抬键仍走专用释放路径而非全释放。
        if is_release
            && let Some(held) = &mut self.held
            && held.window_id == id
            && held.handle == handle
            && held.input_epoch == input_epoch
        {
            held.stream_slot = slot;
            held.generation = generation;
        }
        if event == Event::ReleaseAll {
            // ReleaseAll 不读取几何，但仍执行实例、桌面、权限与归属校验，并保证账本归零。
            let validation = target
                .check_environment()
                .and_then(|()| target.check_foreground());
            return match (
                validation,
                self.release_with(|worker, batch| compensate(worker, batch)),
            ) {
                (Ok(()), Ok(())) => WindowInputOutcome::Injected,
                (Err(outcome), Ok(())) => outcome,
                (_, Err(error)) => release_error_outcome(error),
            };
        }
        let held_epoch_changed = self
            .held
            .is_some_and(|held| held.input_epoch != input_epoch);
        if self.retry
            || held_epoch_changed
            || self
                .held_target()
                .is_some_and(|old| old != (id, slot, generation))
        {
            if let Err(error) = self.release_with(|worker, batch| compensate(worker, batch)) {
                return release_error_outcome(error);
            }
            if is_release && self.keys.is_empty() && self.buttons.is_empty() {
                return WindowInputOutcome::Injected;
            }
        }
        let outcome = self.send_with_hooks(
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            guard,
            |worker, batch| compensate(worker, batch),
        );
        if outcome_requires_release(outcome)
            && let Err(error) = self.release_with(|worker, batch| compensate(worker, batch))
        {
            tracing::warn!(%error, "窗口输入受阻后释放持键失败");
        }
        outcome
    }

    /// 鼠标释放优先使用最新外框；几何不可信时回退到持键账本点，绝不因刚变化就拒绝。
    fn mapped_release_point(
        &self,
        target: &InputTarget,
        pos: NormalizedCoord,
        geometry_degraded: bool,
    ) -> Option<((i32, i32), (i32, i32))> {
        let desktop = target.system.virtual_desktop_bounds();
        if geometry_degraded && let Some(held) = self.held {
            if let Some(point) = held.point {
                return absolute_from_pixel(point, desktop).map(|absolute| (point, absolute));
            }
            return map_point(held.mapped_rect, pos, desktop);
        }
        map_point(target.window.rect, pos, desktop)
    }

    /// 同一注入主体允许替换系统 guard 和补偿发送，生产包装不改变任何校验顺序。
    fn send_with_hooks(
        &mut self,
        dispatch: InputDispatch,
        mut guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            mut target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        // P0-01：释放事件在几何变化时不因 refresh_geometry 失败而丢弃。
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let mut geometry_degraded = false;
        match target.refresh_geometry() {
            Ok(_) => {}
            Err(WindowInputOutcome::GeometryChanged) if is_release => {
                geometry_degraded = true;
                // 几何刷新失败但事件是释放类：键盘直接放行，鼠标使用持键账本降级位置。
                if matches!(event, Event::Button { .. }) {
                    if let Some(held) = self.held {
                        target.window.rect = held.mapped_rect;
                    } else {
                        // 无持键记录的鼠标抬起本就无需处理。
                        return WindowInputOutcome::Ignored;
                    }
                }
            }
            Err(outcome) => return outcome,
        }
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
                if let Err(outcome) = release_validation(target.check_keyboard(), is_release) {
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
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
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
                let mapped = if is_release {
                    self.mapped_release_point(&target, *pos, geometry_degraded)
                } else {
                    map_point(
                        target.window.rect,
                        *pos,
                        target.system.virtual_desktop_bounds(),
                    )
                };
                let Some((mut pixel, (mut left, mut top))) = mapped else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                match target.check_positional(Some(pixel)) {
                    Err(WindowInputOutcome::GeometryChanged) if is_release => {
                        let Some((fallback_pixel, (fallback_left, fallback_top))) =
                            self.mapped_release_point(&target, *pos, true)
                        else {
                            return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                        };
                        pixel = fallback_pixel;
                        left = fallback_left;
                        top = fallback_top;
                    }
                    other => {
                        if let Err(outcome) = release_validation(other, is_release) {
                            return outcome;
                        }
                    }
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
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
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

        let mapped_rect = target.window.rect;
        let guard_target = target;
        let outcome = match guard(
            batch,
            Box::new(move || release_validation(guard_target.verify_kind(kind), is_release)),
        ) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(outcome) => outcome,
        };
        if outcome != WindowInputOutcome::Injected {
            return if is_release {
                self.compensate_release_with(outcome, compensate)
            } else {
                outcome
            };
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
            point.or(self.held.and_then(|old| old.point))
        };
        self.rebound_pending_pointer = false;
        self.held = (!self.keys.is_empty() || !self.buttons.is_empty()).then_some(HeldInput {
            window_id: id,
            stream_slot: slot,
            generation,
            handle,
            input_epoch,
            point: drag,
            mapped_rect,
        });
        WindowInputOutcome::Injected
    }
}

#[cfg(test)]
#[path = "../../tests/unit/window_input_release.rs"]
mod tests;
