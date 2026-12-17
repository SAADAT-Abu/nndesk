//! 自绘标题栏拖动区组件与平台无关拖动状态机：
//! - macOS：`gpui-pre-macos` 在 `app_owns_titlebar_drag: true` 时忽略 `WindowControlArea::Drag`
//!   且不命中窗口控制区拖动，必须由应用侧在左键按下并移动后调用 `window.start_window_move()`；
//! - Windows：完整保留 `WindowControlArea::Drag` 原生 `HTCAPTION` 拖动，不叠加显式拖动或双击回调；
//! - Linux：保持既有行为不变，不引入额外显式拖动路径。
//!
//! 平台策略显式传入纯 Rust 状态机，确保在 Windows 宿主上也能完整回归 macOS 分支；
//! 每窗口、每区域通过 `window.use_keyed_state` 隔离状态，互不串扰。
//!
//! @author kongweiguang

use gpui_kit::base::{GlobalState, InteractiveElementExt as _, StyledExt as _, TextSelection};
use gpui_kit::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement,
    MouseButton as GpuiMouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    RenderOnce, StyleRefinement, Styled, ViewElement, Window, WindowControlArea, div, prelude::*,
};
use nndesk_domain::DeviceOs;

use crate::session::input_bridge::current_local_os;

/// 显式传入的拖动策略平台，避免 macOS 分支被 `#[cfg(target_os = "macos")]` 屏蔽而无法跨平台测试。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowDragPlatform {
    MacOs,
    Windows,
    Linux,
}

impl WindowDragPlatform {
    /// 将领域平台枚举映射为拖动策略平台；未知平台按 Linux 保持既有原生路径。
    pub const fn from_device_os(os: DeviceOs) -> Self {
        match os {
            DeviceOs::MacOs => Self::MacOs,
            DeviceOs::Windows => Self::Windows,
            DeviceOs::Linux | DeviceOs::Unknown => Self::Linux,
        }
    }

    /// 是否启用应用侧显式拖动/双击事件：仅 macOS 需要，Windows/Linux 保持原生命中路径。
    pub const fn uses_explicit_drag(self) -> bool {
        matches!(self, Self::MacOs)
    }
}

/// 返回当前编译目标对应的拖动策略平台，供组件渲染与测试统一读取。
pub fn current_window_drag_platform() -> WindowDragPlatform {
    WindowDragPlatform::from_device_os(current_local_os())
}

/// 平台无关鼠标按键分类：仅需区分左键与非左键，避免污染纯状态机的 GPUI 依赖。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowDragButton {
    Left,
    Right,
    Middle,
    Other,
}

impl WindowDragButton {
    /// 判断是否为主键（左键）；只有左键可建立或消费待拖动资格。
    pub const fn is_left(self) -> bool {
        matches!(self, Self::Left)
    }

    /// 将 GPUI 鼠标按键映射为纯状态机按键；导航键等统一归入 `Other`。
    pub fn from_gpui(button: GpuiMouseButton) -> Self {
        match button {
            GpuiMouseButton::Left => Self::Left,
            GpuiMouseButton::Right => Self::Right,
            GpuiMouseButton::Middle => Self::Middle,
            _ => Self::Other,
        }
    }
}

/// 拖动区需要响应的鼠标事件；所有字段显式携带按下状态与默认阻止标记。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowDragEvent {
    MouseDown {
        button: WindowDragButton,
        default_prevented: bool,
    },
    MouseDownOutside {
        button: WindowDragButton,
    },
    MouseMove {
        pressed_button: Option<WindowDragButton>,
    },
    MouseUp {
        button: WindowDragButton,
    },
    MouseUpOutside {
        button: WindowDragButton,
    },
    DoubleClick {
        button: WindowDragButton,
    },
}

/// 状态机输出的窗口系统动作；单事件最多产生一个动作，杜绝拖动与双击同时触发。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowDragAction {
    #[default]
    None,
    StartMove,
    TitlebarDoubleClick,
}

/// 拖动策略：平台与是否允许双击系统标题栏缩放。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowDragPolicy {
    pub platform: WindowDragPlatform,
    pub allow_double_click: bool,
}

impl WindowDragPolicy {
    /// 构造默认允许双击缩放的策略，普通自绘标题栏窗口可直接复用。
    pub const fn new(platform: WindowDragPlatform) -> Self {
        Self {
            platform,
            allow_double_click: true,
        }
    }

    /// 控制是否允许系统标题栏双击操作；被控提示胶囊等浮窗需要显式禁用。
    pub const fn allow_double_click(mut self, allow: bool) -> Self {
        self.allow_double_click = allow;
        self
    }
}

/// 交互阻断状态：窗口逻辑禁用或存在遮罩/弹层时都不得启动拖动。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowDragInteraction {
    pub disabled: bool,
    pub overlay_blocked: bool,
}

impl WindowDragInteraction {
    /// 交互可用且无阻断浮层的默认状态。
    pub const fn enabled() -> Self {
        Self {
            disabled: false,
            overlay_blocked: false,
        }
    }

    /// 窗口交互被禁用（例如模态状态）时使用。
    pub const fn disabled() -> Self {
        Self {
            disabled: true,
            overlay_blocked: false,
        }
    }

    /// 阻断浮层（如顶栏弹层遮罩）打开时使用，避免点击遮罩穿透触发拖动。
    pub const fn overlay_blocked() -> Self {
        Self {
            disabled: false,
            overlay_blocked: true,
        }
    }

    /// 判断当前是否禁止显式拖动与双击；只要任一阻断条件成立即视为阻断。
    pub const fn blocks_drag(self) -> bool {
        self.disabled || self.overlay_blocked
    }
}

/// 单个窗口拖动区的白盒状态机：状态仅在单次按下周期内有效。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowDragState {
    pending_drag: bool,
    move_started_for_press: bool,
    double_click_consumed: bool,
}

impl WindowDragState {
    /// 构造无挂起拖动的初始状态；每个窗口/区域独立持有，避免跨窗口串状态。
    pub const fn new() -> Self {
        Self {
            pending_drag: false,
            move_started_for_press: false,
            double_click_consumed: false,
        }
    }

    /// 返回当前是否持有待拖动资格，供回归测试做白盒断言。
    pub const fn is_drag_armed(&self) -> bool {
        self.pending_drag
    }

    /// 返回本次按下是否已消费并启动过一次窗口移动，用于阻止同一按下周期重复触发。
    pub const fn has_started_move_for_press(&self) -> bool {
        self.move_started_for_press
    }

    /// 重置单次按下周期内的全部状态，避免平台切换或阻断后残留旧资格。
    fn reset_press_cycle(&mut self) {
        self.pending_drag = false;
        self.move_started_for_press = false;
        self.double_click_consumed = false;
    }

    /// 推进一次鼠标事件并返回至多一个窗口动作：
    /// - 仅 macOS 产生显式 `StartMove` / `TitlebarDoubleClick`；Windows/Linux 始终无动作；
    /// - 左键按下且未被 `default_prevented` 阻止时记录资格，移动时一次性 `take` 并最多启动一次拖动；
    /// - 区外按下、任意抬起、非左键或移动时左键已松开都会清除资格；
    /// - 双击仅在允许、未阻断且本次按下未触发移动时消费一次，同一周期不重复触发。
    pub fn handle_event(
        &mut self,
        policy: WindowDragPolicy,
        interaction: WindowDragInteraction,
        event: WindowDragEvent,
    ) -> WindowDragAction {
        if policy.platform != WindowDragPlatform::MacOs {
            self.reset_press_cycle();
            return WindowDragAction::None;
        }

        if interaction.blocks_drag() {
            match event {
                WindowDragEvent::MouseDown { .. } | WindowDragEvent::MouseDownOutside { .. } => {
                    self.reset_press_cycle()
                }
                _ => self.pending_drag = false,
            }
            return WindowDragAction::None;
        }

        match event {
            WindowDragEvent::MouseDown {
                button,
                default_prevented,
            } => {
                self.move_started_for_press = false;
                self.double_click_consumed = false;
                self.pending_drag = button.is_left() && !default_prevented;
                WindowDragAction::None
            }
            WindowDragEvent::MouseDownOutside { .. } => {
                self.reset_press_cycle();
                WindowDragAction::None
            }
            WindowDragEvent::MouseMove { pressed_button } => {
                if pressed_button != Some(WindowDragButton::Left) {
                    self.pending_drag = false;
                    return WindowDragAction::None;
                }
                if self.pending_drag {
                    self.pending_drag = false;
                    self.move_started_for_press = true;
                    return WindowDragAction::StartMove;
                }
                WindowDragAction::None
            }
            WindowDragEvent::MouseUp { .. } | WindowDragEvent::MouseUpOutside { .. } => {
                self.pending_drag = false;
                WindowDragAction::None
            }
            WindowDragEvent::DoubleClick { button } => {
                if !button.is_left() || !policy.allow_double_click {
                    self.pending_drag = false;
                    return WindowDragAction::None;
                }
                if self.move_started_for_press || self.double_click_consumed {
                    self.pending_drag = false;
                    return WindowDragAction::None;
                }
                self.pending_drag = false;
                self.double_click_consumed = true;
                WindowDragAction::TitlebarDoubleClick
            }
        }
    }
}

/// 纯函数入口：将单次事件转发给状态机，便于外置测试直接驱动白盒状态迁移。
pub fn reduce_window_drag_event(
    state: &mut WindowDragState,
    policy: WindowDragPolicy,
    interaction: WindowDragInteraction,
    event: WindowDragEvent,
) -> WindowDragAction {
    state.handle_event(policy, interaction, event)
}

/// 自绘窗口拖动区容器：始终保留 `WindowControlArea::Drag` 以覆盖 Windows 原生 `HTCAPTION` 命中，
/// 仅在 macOS 绑定显式拖动与双击回调；支持样式透传与任意非交互子元素。
pub struct WindowDragRegion {
    id: ElementId,
    style: StyleRefinement,
    children: Vec<AnyElement>,
    allow_double_click: bool,
    disabled: bool,
    overlay_blocked: bool,
}

impl WindowDragRegion {
    /// 以稳定元素 ID 构造拖动区；同一窗口中不同区域必须使用不同 ID 隔离 `use_keyed_state`。
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            style: StyleRefinement::default(),
            children: Vec::new(),
            allow_double_click: true,
            disabled: false,
            overlay_blocked: false,
        }
    }

    /// 设置是否允许 macOS 双击标题栏触发系统缩放；被控胶囊需显式传入 `false`。
    pub fn allow_double_click(mut self, allow: bool) -> Self {
        self.allow_double_click = allow;
        self
    }

    /// 设置整个拖动区是否禁用；禁用时清除挂起拖动资格且不响应双击。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 标记顶部阻断浮层（如弹层遮罩）是否打开，防止遮罩点击穿透触发拖动。
    pub fn overlay_blocked(mut self, blocked: bool) -> Self {
        self.overlay_blocked = blocked;
        self
    }
}

impl Styled for WindowDragRegion {
    /// 将布局与视觉样式透传给内部状态化容器，便于调用方复用既有顶栏布局写法。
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
    /// 渲染带原生拖动区标记的容器：Windows/Linux 仅保留 `WindowControlArea::Drag`；
    /// macOS 额外挂载事件监听，按官方 `TitleBar` 顺序抑制文本选区、结束选区与活动拖拽后启动窗口移动，
    /// 并在允许时通过 `on_double_click` 调用 `titlebar_double_click()`。
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            style,
            children,
            allow_double_click,
            disabled,
            overlay_blocked,
        } = self;
        let platform = current_window_drag_platform();
        let policy = WindowDragPolicy::new(platform).allow_double_click(allow_double_click);
        // macOS 原生全屏时窗口不应再响应应用侧窗口移动或双击缩放，统一并入 disabled 阻断条件。
        let interaction = WindowDragInteraction {
            disabled: disabled || window.is_fullscreen(),
            overlay_blocked,
        };
        let state = window.use_keyed_state(id.clone(), cx, |_window, _cx| WindowDragState::new());
        let is_macos = platform.uses_explicit_drag();

        div()
            .id(id)
            .window_control_area(WindowControlArea::Drag)
            .children(children)
            .refine_style(&style)
            .when(is_macos, |region| {
                region
                    .on_mouse_down_out(window.listener_for(
                        &state,
                        move |state, event: &MouseDownEvent, _window, _cx| {
                            let _ = state.handle_event(
                                policy,
                                interaction,
                                WindowDragEvent::MouseDownOutside {
                                    button: WindowDragButton::from_gpui(event.button),
                                },
                            );
                        },
                    ))
                    .on_any_mouse_down(window.listener_for(
                        &state,
                        move |state, event: &MouseDownEvent, window, cx| {
                            let button = WindowDragButton::from_gpui(event.button);
                            let _ = state.handle_event(
                                policy,
                                interaction,
                                WindowDragEvent::MouseDown {
                                    button,
                                    default_prevented: window.default_prevented(),
                                },
                            );
                            // 仅当本次按下确实建立了待拖动资格时才抑制文本选区，
                            // 避免 `default_prevented` 等被阻止的按下误伤子控件选区行为。
                            if state.is_drag_armed() {
                                GlobalState::suppress_text_selection(cx);
                            }
                        },
                    ))
                    .on_mouse_up(
                        GpuiMouseButton::Left,
                        window.listener_for(
                            &state,
                            move |state, _event: &MouseUpEvent, _window, _cx| {
                                let _ = state.handle_event(
                                    policy,
                                    interaction,
                                    WindowDragEvent::MouseUp {
                                        button: WindowDragButton::Left,
                                    },
                                );
                            },
                        ),
                    )
                    .on_mouse_up_out(
                        GpuiMouseButton::Left,
                        window.listener_for(
                            &state,
                            move |state, _event: &MouseUpEvent, _window, _cx| {
                                let _ = state.handle_event(
                                    policy,
                                    interaction,
                                    WindowDragEvent::MouseUpOutside {
                                        button: WindowDragButton::Left,
                                    },
                                );
                            },
                        ),
                    )
                    .on_mouse_move(window.listener_for(
                        &state,
                        move |state, event: &MouseMoveEvent, window, cx| {
                            let action = state.handle_event(
                                policy,
                                interaction,
                                WindowDragEvent::MouseMove {
                                    pressed_button: event
                                        .pressed_button
                                        .map(WindowDragButton::from_gpui),
                                },
                            );
                            if action == WindowDragAction::StartMove {
                                TextSelection::end(window, cx);
                                cx.stop_active_drag(window);
                                window.start_window_move();
                            }
                        },
                    ))
                    .when(allow_double_click, |region| {
                        region.on_double_click(window.listener_for(
                            &state,
                            move |state, _event: &ClickEvent, window, _cx| {
                                let action = state.handle_event(
                                    policy,
                                    interaction,
                                    WindowDragEvent::DoubleClick {
                                        button: WindowDragButton::Left,
                                    },
                                );
                                if action == WindowDragAction::TitlebarDoubleClick {
                                    window.titlebar_double_click();
                                }
                            },
                        ))
                    })
            })
    }
}
