//! 自绘标题栏拖动区与平台门控的显式拖动状态机：
//! - macOS 与 Linux：应用侧在左键按下并越过 `2px` 阈值后调用 `start_window_move()`（Linux Wayland/X11 忽略
//!   `on_hit_test_window_control`，只有显式路径可用）；监听挂在窗口级 `Capture`，快速移出窄拖动区仍只触发一次移动且不泄漏到远端画布；
//! - Windows/未知平台：仅在未阻断（非全屏且无模态遮罩）时保留 `WindowControlArea::Drag` 原生路径，不建状态、不挂载 canvas 或显式监听；
//! - 双击仅在区内完整按下/抬起后消费，拖动、阻断或区外释放都会取消双击资格；每窗口/区域独立 `use_keyed_state`。
//!
//! @author kongweiguang

use crate::session::input_bridge::current_local_os;
use gpui_kit::base::{GlobalState, InteractiveElementExt as _, StyledExt as _, TextSelection};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, DispatchPhase, ElementId, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, RenderOnce, StyleRefinement, Styled, Subscription, ViewElement, Window,
    WindowControlArea, canvas, div, prelude::*,
};
use nndesk_domain::DeviceOs;

/// 触发窗口移动的最小指针位移（逻辑像素），对齐 GPUI 自身 `DRAG_THRESHOLD`。
const DRAG_THRESHOLD_PX: f32 = 2.0;

/// macOS 与 Linux（Wayland/X11 均忽略 `on_hit_test_window_control`）需要应用侧显式窗口拖动；
/// Windows/未知平台继续走平台原生标题栏拖动路径。
pub(crate) const fn uses_explicit_drag(os: DeviceOs) -> bool {
    matches!(os, DeviceOs::MacOs | DeviceOs::Linux)
}

/// 双击标题栏时按平台分派的窗口动作：macOS 走系统标题栏双击，Linux 走客户端缩放，
/// Windows/未知平台由原生 `HTCAPTION` 处理而不挂载应用侧监听。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TitlebarDoubleClickAction {
    None,
    PlatformTitlebarDoubleClick,
    ZoomWindow,
}

/// 返回当前平台双击标题栏应执行的窗口动作，保持分派决策纯函数化以便跨平台单测锁定。
pub(crate) const fn titlebar_double_click_action(os: DeviceOs) -> TitlebarDoubleClickAction {
    match os {
        DeviceOs::MacOs => TitlebarDoubleClickAction::PlatformTitlebarDoubleClick,
        DeviceOs::Linux => TitlebarDoubleClickAction::ZoomWindow,
        DeviceOs::Windows | DeviceOs::Unknown => TitlebarDoubleClickAction::None,
    }
}

/// 将纯平台决策落到当前 `Window`；仅显式拖动平台会调用，未知平台兜底为空操作。
fn apply_titlebar_double_click(action: TitlebarDoubleClickAction, window: &mut Window) {
    match action {
        TitlebarDoubleClickAction::PlatformTitlebarDoubleClick => window.titlebar_double_click(),
        TitlebarDoubleClickAction::ZoomWindow => window.zoom_window(),
        TitlebarDoubleClickAction::None => {}
    }
}

/// 单次按下周期内的拖动阶段；所有事件均围绕该唯一状态迁移。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum DragPhase {
    #[default]
    Idle,
    Pressed {
        origin: Point<Pixels>,
    },
    Moving,
    ReleasedForClick,
}

/// 状态机输出的窗口系统动作；单次事件最多产生一个动作，杜绝拖动与双击叠加。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DragAction {
    #[default]
    None,
    StartMove,
    TitlebarDoubleClick,
}

/// 单个拖动区的纯状态机，无平台类型冗余，由调用方面板统一通过 `use_keyed_state` 按窗口隔离。
pub(crate) struct WindowDragState {
    phase: DragPhase,
    /// 最近一次通过窗口激活观察者确认的激活态；仅用于识别真实失活下降沿，
    /// 避免在非激活浮窗或未激活大窗的首帧渲染/激活上升沿误取消在途拖动。
    last_active: bool,
    _lifecycle: Vec<Subscription>,
}

impl Default for WindowDragState {
    /// 纯状态机测试不注册窗口观察者；生产 keyed state 统一使用 `new` 并注入真实激活态。
    fn default() -> Self {
        Self {
            phase: DragPhase::Idle,
            last_active: false,
            _lifecycle: Vec::new(),
        }
    }
}

impl std::fmt::Debug for WindowDragState {
    /// 订阅句柄不参与状态调试和断言，只暴露实际拖动阶段。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WindowDragState")
            .field("phase", &self.phase)
            .finish()
    }
}

impl WindowDragState {
    /// 在 keyed state 创建时记录初始激活态并同步注册激活变化与析构观察者，
    /// 不再等绘制或下一次鼠标事件清理；初始值必须取自窗口而非猜测活跃，否则非激活被控胶囊会永远无法起拖。
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let last_active = window.is_window_active();
        let activation = cx.observe_window_activation(window, |state, window, _| {
            let active = window.is_window_active();
            state.observe_window_activation(active);
        });
        let release = cx.on_release(|state, _| state.cancel());
        Self {
            phase: DragPhase::Idle,
            last_active,
            _lifecycle: vec![activation, release],
        }
    }

    /// 仅在窗口激活态的真实下降沿（`true -> false`）取消在途拖动；
    /// `false -> false`（NonactivatingPanel 被控胶囊）与 `false -> true`（点击/拖动未激活大窗触发激活）
    /// 都必须保留 `Pressed`，否则系统移动尚未启动就被误清空。
    pub(crate) fn observe_window_activation(&mut self, active: bool) {
        let was_active = self.last_active;
        self.last_active = active;
        if was_active && !active {
            self.cancel();
        }
    }

    /// 渲染期兜底：仅在全屏/模态遮罩等真实阻断态幂等复位，不依据窗口激活态取消按压。
    /// 事件派发路径会实时复核阻断态，这里只负责在状态切换后的首帧立即清掉视觉残留。
    pub(crate) fn cancel_if_blocked(&mut self, blocked: bool) {
        if blocked {
            self.cancel();
        }
    }

    /// 原生移动接管后旧 Capture 周期立即失效，后续移动和抬起不得补触发动作。
    pub(crate) fn native_move_taken_over(&mut self) {
        self.cancel();
    }

    /// 处理区域内左键 Bubble 按下：未 `default_prevented` 且未阻断时进入 `Pressed`，返回是否抑制文本选区。
    pub(crate) fn press(
        &mut self,
        origin: Point<Pixels>,
        default_prevented: bool,
        blocked: bool,
    ) -> bool {
        if default_prevented || blocked {
            self.phase = DragPhase::Idle;
            false
        } else {
            self.phase = DragPhase::Pressed { origin };
            true
        }
    }
    /// 窗口级 Capture 按下：任何新按下都先清空上一轮可能丢失 MouseUp 的残留阶段。
    /// 随后左键命中拖动区时由区域 Bubble 的 `press` 建立全新 `Pressed`；若落在被 `.occlude()` 的控件上
    /// 则 Bubble 不会到达区域，状态保持 `Idle`，杜绝下一段移动补触发过期拖动。
    pub(crate) fn capture_press(&mut self, _button: MouseButton, _inside: bool) {
        self.phase = DragPhase::Idle;
    }
    /// 窗口级 Capture 移动：仅 `Pressed` 响应并返回 `(动作, 是否拦截)`；超阈值一次性转入 `Moving` 发起移动，
    /// 阈值内移出边界仍保持 `Pressed` 以保留双击但拦截微抖动泄漏，非左键/阻断/丢失抬起则自恢复 `Idle`。
    pub(crate) fn capture_move(
        &mut self,
        position: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        inside: bool,
        blocked: bool,
    ) -> (DragAction, bool) {
        let DragPhase::Pressed { origin } = self.phase else {
            if self.phase == DragPhase::Moving
                && (blocked || pressed_button != Some(MouseButton::Left))
            {
                self.phase = DragPhase::Idle;
            }
            return (DragAction::None, false);
        };
        if blocked || pressed_button != Some(MouseButton::Left) {
            self.phase = DragPhase::Idle;
            return (DragAction::None, false);
        }
        if (position - origin).magnitude() > f64::from(DRAG_THRESHOLD_PX) {
            self.phase = DragPhase::Moving;
            return (DragAction::StartMove, true);
        }
        (DragAction::None, !inside)
    }
    /// 窗口级 Capture 抬起：仅 `Pressed` 左键在区内且未阻断时转入 `ReleasedForClick`，其余一律回到 `Idle`。
    pub(crate) fn capture_release(&mut self, button: MouseButton, inside: bool, blocked: bool) {
        self.phase = match self.phase {
            DragPhase::Pressed { .. } if button == MouseButton::Left && inside && !blocked => {
                DragPhase::ReleasedForClick
            }
            _ => DragPhase::Idle,
        };
    }
    /// 仅 `ReleasedForClick` 且未阻断时消费双击并立刻回到 `Idle`；阻断时也要清空状态防止过期双击补触发。
    pub(crate) fn double_click(&mut self, blocked: bool) -> DragAction {
        if blocked {
            self.phase = DragPhase::Idle;
            return DragAction::None;
        }
        if self.phase == DragPhase::ReleasedForClick {
            self.phase = DragPhase::Idle;
            DragAction::TitlebarDoubleClick
        } else {
            DragAction::None
        }
    }

    /// 统一幂等复位：窗口真实失活下降沿、系统接管拖动结束或遮罩开启时主动清回 `Idle`，
    /// 杜绝 `Pressed`/`Moving`/`ReleasedForClick` 残留到下一次鼠标事件才清理。
    ///
    /// 设计原因：macOS/Linux 自绘顶栏在 MouseUp 前可能因窗口失焦或系统拖动接管而中断，
    /// 若不显式取消，残留状态会在下一次无关鼠标事件时误触发拖动或双击。
    pub(crate) fn cancel(&mut self) {
        self.phase = DragPhase::Idle;
    }
}

/// 拖动区按下回调的具名类型，避免字段签名直接堆叠闭包类型触发类型复杂度告警。
type DragPressHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

/// 标题栏交互控件的命中遮挡扩展：
/// 外层整条标题栏接入 `WindowDragRegion` 后，任何可点击控件的精确命中框必须标记 `BlockMouse`，
/// 既防止 Windows 插入顺序靠前的原生 `Drag` 命中区抢走按钮的 `HTCAPTION`，
/// 也防止 macOS/Linux 的外层 `on_mouse_down` 在按钮上建立拖动周期；
/// 仅在控件自身边界上调用，绝不包裹按钮组或页签行，避免把间隙重新变成拖动死区。
pub(crate) trait TitlebarInteractiveExt: Sized {
    /// 仅添加 `BlockMouse` 命中遮挡，适用于已自行阻断左键冒泡的控件或原生窗口控制键。
    fn titlebar_occlude(self) -> Self;
    /// 添加命中遮挡并阻断左键 MouseDown 继续冒泡，适用于需要自建点击但原先未阻断冒泡的控件。
    fn titlebar_interactive(self) -> Self;
}

impl<E> TitlebarInteractiveExt for E
where
    E: InteractiveElement + Sized,
{
    /// 在控件自身命中框上设置 `BlockMouse`，使外层拖动区 hitbox 与拖动状态机不再收到该点事件。
    fn titlebar_occlude(mut self) -> Self {
        self.interactivity().occlude_mouse();
        self
    }

    /// 在命中遮挡之外额外阻断左键 MouseDown 冒泡，保留控件自身点击/焦点而不启动窗口拖动。
    fn titlebar_interactive(mut self) -> Self {
        self.interactivity().occlude_mouse();
        self.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }
}

/// 处理显式拖动路径的区域左键按下：先在 `!default_prevented && !overlay_blocked` 时执行轻量
/// `on_press`（全屏下也可收起 Shell 菜单/顶栏弹层），随后重新读取 `window.default_prevented()`
/// 与实时阻断态决定是否进入 `Pressed`，确保回调调用 `window.prevent_default()` 能可靠取消拖动。
fn handle_explicit_drag_press(
    state: &mut WindowDragState,
    origin: Point<Pixels>,
    event: &MouseDownEvent,
    overlay_blocked: bool,
    window: &mut Window,
    cx: &mut App,
    on_press: Option<&DragPressHandler>,
) {
    if !window.default_prevented()
        && !overlay_blocked
        && let Some(on_press) = on_press
    {
        on_press(event, window, cx);
    }
    let default_prevented = window.default_prevented();
    let blocked = overlay_blocked || window.is_fullscreen();
    if state.press(origin, default_prevented, blocked) {
        GlobalState::suppress_text_selection(cx);
    }
}

/// 自绘窗口拖动区容器：未阻断时保留 `WindowControlArea::Drag` 以覆盖 Windows 原生 `HTCAPTION` 命中，
/// macOS/Linux 额外绑定窗口级 Capture 状态机与可选双击回调；Windows 仅在未阻断时应用原生拖动区。
pub struct WindowDragRegion {
    id: ElementId,
    style: StyleRefinement,
    children: Vec<AnyElement>,
    allow_double_click: bool,
    overlay_blocked: bool,
    on_press: Option<DragPressHandler>,
}

impl WindowDragRegion {
    /// 以稳定元素 ID 构造拖动区；同一窗口中不同区域必须使用不同 ID 隔离 `use_keyed_state`。
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            style: StyleRefinement::default(),
            children: Vec::new(),
            allow_double_click: true,
            overlay_blocked: false,
            on_press: None,
        }
    }

    /// 设置是否允许 macOS 双击标题栏触发系统缩放；被控提示胶囊需显式传入 `false`。
    pub fn allow_double_click(mut self, allow: bool) -> Self {
        self.allow_double_click = allow;
        self
    }
    /// 标记顶部阻断浮层（如控制中心或模态弹框）是否打开，阻断时不得启动拖动或双击。
    pub fn overlay_blocked(mut self, blocked: bool) -> Self {
        self.overlay_blocked = blocked;
        self
    }
    /// 绑定轻量按下回调（如收起非模态顶栏弹层或 Shell 菜单），在进入拖动按压前优先执行。
    pub fn on_press(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }
}

impl Styled for WindowDragRegion {
    /// 将布局与视觉样式透传给内部容器，便于调用方沿用既有顶栏布局写法。
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for WindowDragRegion {
    /// 收集图标、标题文本或空白区等任意子元素，不改变外层命中边界。
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl IntoElement for WindowDragRegion {
    type Element = ViewElement<Self>;

    /// 将 `RenderOnce` 组件包装为 GPUI 视图元素。
    fn into_element(self) -> Self::Element {
        ViewElement::new(self)
    }
}

impl RenderOnce for WindowDragRegion {
    /// 渲染带原生拖动区标记的容器：Windows/未知平台仅在未阻断时保留 `WindowControlArea::Drag`，
    /// 并在派发时再次校验阻断态后才运行 `on_press`；macOS/Linux 额外挂载零布局占位 `canvas`
    /// 注册窗口级 Capture 监听，快速移出窄区仍一次性启动移动且不泄漏事件；
    /// 事件回调内部实时重查 `overlay_blocked || window.is_fullscreen()`，覆盖两次渲染之间的全屏切换。
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            style,
            children,
            allow_double_click,
            overlay_blocked,
            on_press,
        } = self;
        let os = current_local_os();
        if !uses_explicit_drag(os) {
            let render_blocked = overlay_blocked || window.is_fullscreen();
            return div()
                .id(id)
                .when(!render_blocked, |region| {
                    region.window_control_area(WindowControlArea::Drag)
                })
                .children(children)
                .refine_style(&style)
                .when_some(on_press, |region, on_press| {
                    region.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                        // 仅模态遮罩阻断轻量 on_press；全屏下仍允许收起 Shell 菜单等顶栏弹层。
                        if !window.default_prevented() && !overlay_blocked {
                            on_press(event, window, cx);
                        }
                    })
                });
        }

        let state = window.use_keyed_state(id.clone(), cx, WindowDragState::new);
        let render_blocked = overlay_blocked || window.is_fullscreen();
        state.update(cx, |state, _| state.cancel_if_blocked(render_blocked));
        let down_state = state.clone();
        let move_state = state.clone();
        let up_state = state.clone();

        div()
            .id(id)
            .when(!render_blocked, |region| {
                region.window_control_area(WindowControlArea::Drag)
            })
            .children(children)
            .relative()
            .refine_style(&style)
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(&state, move |state, event: &MouseDownEvent, window, cx| {
                    handle_explicit_drag_press(
                        state,
                        event.position,
                        event,
                        overlay_blocked,
                        window,
                        cx,
                        on_press.as_ref(),
                    );
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _cx| {
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, _window, cx| {
                            if phase == DispatchPhase::Capture {
                                down_state.update(cx, |state, _| {
                                    state.capture_press(
                                        event.button,
                                        bounds.contains(&event.position),
                                    );
                                });
                            }
                        });
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let blocked = overlay_blocked || window.is_fullscreen();
                            let (action, consume) = move_state.update(cx, |state, _| {
                                state.capture_move(
                                    event.position,
                                    event.pressed_button,
                                    bounds.contains(&event.position),
                                    blocked,
                                )
                            });
                            if consume {
                                cx.stop_propagation();
                            }
                            if action == DragAction::StartMove {
                                TextSelection::end(window, cx);
                                cx.stop_active_drag(window);
                                window.start_window_move();
                                move_state.update(cx, |state, _| state.native_move_taken_over());
                            }
                        });
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture {
                                let blocked = overlay_blocked || window.is_fullscreen();
                                up_state.update(cx, |state, _| {
                                    state.capture_release(
                                        event.button,
                                        bounds.contains(&event.position),
                                        blocked,
                                    );
                                });
                            }
                        });
                    },
                )
                .absolute()
                .inset_0()
                .size_full(),
            )
            .when(allow_double_click, |region| {
                region.on_double_click(window.listener_for(
                    &state,
                    move |state, _event: &ClickEvent, window, _cx| {
                        let blocked = overlay_blocked || window.is_fullscreen();
                        if state.double_click(blocked) == DragAction::TitlebarDoubleClick {
                            apply_titlebar_double_click(titlebar_double_click_action(os), window);
                        }
                    },
                ))
            })
    }
}

#[cfg(test)]
#[path = "../tests/suites/window_drag_dispatch.rs"]
mod dispatch_tests;
#[cfg(test)]
#[path = "../tests/suites/window_drag_lifecycle.rs"]
mod lifecycle_tests;
#[cfg(test)]
#[path = "../tests/suites/window_drag.rs"]
mod tests;
