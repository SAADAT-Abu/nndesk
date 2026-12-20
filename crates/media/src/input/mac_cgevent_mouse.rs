//! macOS `CGEvent` 鼠标生命周期的跨平台纯状态机与事件标志组合策略。
//!
//! 该模块不包含平台 FFI，因而可在 Windows/Linux/macOS 上确定性验证点击、拖拽、
//! 多键 chord 和全释放顺序；平台层只负责把生成的 `MouseEventPlan` 写入 CoreGraphics。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_protocol::MouseButton;

use super::MacClickStateTracker;

/// 相邻鼠标位置的逻辑点容差；比较时使用平方距离，避免高频路径开平方。
pub const MAC_MOUSE_MOVE_EPSILON_PT: f64 = 0.25;
/// `kCGEventFlagMaskNonCoalesced`，要求系统逐条投递鼠标与滚轮事件。
pub const CG_EVENT_FLAG_NON_COALESCED: u64 = 0x0000_0100;
/// 五键的固定遍历顺序，同时也是拖拽事件的确定性优先级。
pub const MOUSE_BUTTON_PRIORITY: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::Back,
    MouseButton::Forward,
];

const MAC_MOUSE_MOVE_EPSILON_SQ: f64 = MAC_MOUSE_MOVE_EPSILON_PT * MAC_MOUSE_MOVE_EPSILON_PT;

/// 纯状态机生成的鼠标事件类型，平台层再映射为对应的 `CGEventType`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseEventKind {
    Moved,
    Dragged,
    Down,
    Up,
}

/// 一条已包含完整 CoreGraphics 字段语义的鼠标事件计划。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseEventPlan {
    pub kind: MouseEventKind,
    pub button: MouseButton,
    pub pos: (f64, f64),
    pub event_number: i64,
    pub click_state: i64,
    pub pressure: f64,
    /// 仅中键/侧键需要显式写入 `kCGMouseEventButtonNumber`。
    pub button_number: Option<i64>,
    pub delta: Option<(i32, i32)>,
    pub flags: u64,
}

/// 单个物理按键的按下生命周期；五个按键互不覆盖，保证 chord 中 Up/Drag 身份正确。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MouseButtonLifecycle {
    pub pressed: bool,
    pub event_number: i64,
    pub click_state: i64,
}

/// 鼠标坐标、五键生命周期、连击计数与事件编号的唯一状态来源。
#[derive(Clone, Debug)]
pub struct MacMouseLifecycle {
    cursor_pos: (f64, f64),
    buttons: [MouseButtonLifecycle; 5],
    click_tracker: MacClickStateTracker,
    next_event_number: i64,
}

impl Default for MacMouseLifecycle {
    /// 以原点作为初始坐标，便于跨平台测试和无显示器上下文构造。
    fn default() -> Self {
        Self::new((0.0, 0.0))
    }
}

impl MacMouseLifecycle {
    /// 以初始逻辑点坐标创建状态机，首个分配的事件编号为 1。
    pub fn new(cursor_pos: (f64, f64)) -> Self {
        Self {
            cursor_pos,
            buttons: [MouseButtonLifecycle::default(); 5],
            click_tracker: MacClickStateTracker::default(),
            next_event_number: 0,
        }
    }

    /// 为确定性测试设置“最近分配编号”；正常输入应使用 `new`。
    pub fn with_event_number_seed(cursor_pos: (f64, f64), seed: i64) -> Self {
        let mut state = Self::new(cursor_pos);
        state.next_event_number = seed;
        state
    }

    /// 返回当前内部逻辑点坐标，供相对移动和 macOS 光标查询失败时的回退使用。
    pub const fn cursor_pos(&self) -> (f64, f64) {
        self.cursor_pos
    }

    /// 返回指定按键的生命周期快照，避免调用方直接修改状态机不变量。
    pub fn button_lifecycle(&self, button: MouseButton) -> MouseButtonLifecycle {
        self.buttons[button_index(button)]
    }

    /// 清除跨显示器拓扑变更的连击历史，但保留坐标、按键生命周期和编号以完成进行中的 Drag/Up。
    pub fn reset_click_tracking(&mut self) {
        self.click_tracker.reset();
    }

    /// 分配正数事件编号；有符号回绕或异常种子都回到 1，绝不把 0 发给 Down/Drag/Up。
    pub fn allocate_event_number(&mut self) -> i64 {
        let next = self.next_event_number.wrapping_add(1);
        self.next_event_number = if next <= 0 { 1 } else { next };
        self.next_event_number
    }

    /// 规划一次按下：目标位置与真实光标相差超过容差时先补 Motion/Drag，再生成 Down。
    ///
    /// `observed_cursor_pos` 由 macOS 在按下时实时采样；纯测试可直接传入确定性坐标。
    /// 无目标坐标时直接采用真实光标，避免点击陈旧的内部位置；容差内的漂移也不产生额外事件。
    /// 重复 Pressed 视为可靠重传，沿用原身份重发 Down，不推进连击计数或事件编号。
    pub fn plan_mouse_press(
        &mut self,
        button: MouseButton,
        target_pos: Option<(f64, f64)>,
        observed_cursor_pos: (f64, f64),
        flags: u64,
        now: Instant,
    ) -> Vec<MouseEventPlan> {
        let index = button_index(button);
        let existing = self.buttons[index];
        let mut plans = Vec::with_capacity(2);
        match target_pos {
            Some(pos) => {
                if squared_distance(observed_cursor_pos, pos) > MAC_MOUSE_MOVE_EPSILON_SQ {
                    plans.push(self.plan_mouse_motion(pos, None, flags));
                } else {
                    self.cursor_pos = pos;
                }
            }
            None => self.cursor_pos = observed_cursor_pos,
        }

        let pos = self.cursor_pos;
        if existing.pressed {
            plans.push(make_plan(
                MouseEventKind::Down,
                button,
                pos,
                existing,
                1.0,
                None,
                flags,
            ));
            return plans;
        }

        let click_state = self.click_tracker.on_mouse_down(button, pos, now);
        let event_number = self.allocate_event_number();
        let lifecycle = MouseButtonLifecycle {
            pressed: true,
            event_number,
            click_state,
        };
        self.buttons[index] = lifecycle;
        plans.push(make_plan(
            MouseEventKind::Down,
            button,
            pos,
            lifecycle,
            1.0,
            None,
            flags,
        ));
        plans
    }

    /// 规划一次绝对或相对运动；有按键时使用优先级最高的按键保存的 Drag 身份。
    /// 无按键的 Moved 固定使用 Left、编号 0、连击 0 和压力 0，避免继承陈旧点击状态。
    pub fn plan_mouse_motion(
        &mut self,
        pos: (f64, f64),
        delta: Option<(i32, i32)>,
        flags: u64,
    ) -> MouseEventPlan {
        self.cursor_pos = pos;
        if let Some((button, lifecycle)) = self.held_button() {
            make_plan(
                MouseEventKind::Dragged,
                button,
                pos,
                lifecycle,
                1.0,
                delta,
                flags,
            )
        } else {
            make_plan(
                MouseEventKind::Moved,
                MouseButton::Left,
                pos,
                MouseButtonLifecycle::default(),
                0.0,
                delta,
                flags,
            )
        }
    }

    /// 规划一次抬起：位移仅在原按键确实按下时补一条该按键自己的 Drag，静止点击不产生 Drag。
    /// 保存的编号和连击态在清除 pressed 前读取，确保 Down/Drag/Up 三者严格对称。
    pub fn plan_mouse_release(
        &mut self,
        button: MouseButton,
        target_pos: Option<(f64, f64)>,
        flags: u64,
    ) -> Vec<MouseEventPlan> {
        let index = button_index(button);
        let lifecycle = self.buttons[index];
        let was_pressed = lifecycle.pressed;
        let (event_number, click_state) = if was_pressed {
            (lifecycle.event_number, lifecycle.click_state)
        } else {
            (0, self.click_tracker.current_click_state(button))
        };
        let lifecycle = MouseButtonLifecycle {
            event_number,
            click_state,
            ..lifecycle
        };
        let mut plans = Vec::with_capacity(2);

        if let Some(pos) = target_pos {
            if was_pressed && squared_distance(self.cursor_pos, pos) > MAC_MOUSE_MOVE_EPSILON_SQ {
                plans.push(make_plan(
                    MouseEventKind::Dragged,
                    button,
                    pos,
                    lifecycle,
                    1.0,
                    None,
                    flags,
                ));
            }
            self.cursor_pos = pos;
        }

        self.buttons[index].pressed = false;
        plans.push(make_plan(
            MouseEventKind::Up,
            button,
            self.cursor_pos,
            lifecycle,
            0.0,
            None,
            flags,
        ));
        plans
    }

    /// 按固定五键顺序生成全部 Up，随后才清空生命周期和连击追踪器。
    /// 事件编号种子故意保留，断连恢复后的新点击仍保持全局单调性。
    pub fn plan_release_all_buttons(&mut self, flags: u64) -> Vec<MouseEventPlan> {
        let mut plans = Vec::with_capacity(MOUSE_BUTTON_PRIORITY.len());
        for button in MOUSE_BUTTON_PRIORITY {
            let lifecycle = self.buttons[button_index(button)];
            if lifecycle.pressed {
                plans.push(make_plan(
                    MouseEventKind::Up,
                    button,
                    self.cursor_pos,
                    lifecycle,
                    0.0,
                    None,
                    flags,
                ));
            }
        }
        self.buttons = [MouseButtonLifecycle::default(); 5];
        self.click_tracker.reset();
        plans
    }

    /// 按 Left > Right > Middle > Back > Forward 返回当前按住的按键及其保存状态。
    fn held_button(&self) -> Option<(MouseButton, MouseButtonLifecycle)> {
        MOUSE_BUTTON_PRIORITY.into_iter().find_map(|button| {
            let lifecycle = self.buttons[button_index(button)];
            lifecycle.pressed.then_some((button, lifecycle))
        })
    }
}

/// 只保留既有事件的 NonCoalesced 位，再叠加远端权威标志，防止本机修饰键污染远控输入。
pub const fn compose_cg_flags(
    authoritative_flags: u64,
    existing_flags: u64,
    ensure_non_coalesced: bool,
) -> u64 {
    let mut flags = authoritative_flags | (existing_flags & CG_EVENT_FLAG_NON_COALESCED);
    if ensure_non_coalesced {
        flags |= CG_EVENT_FLAG_NON_COALESCED;
    }
    flags
}

/// 返回需要显式写入 `kCGMouseEventButtonNumber` 的中键/侧键编号。
pub const fn mouse_button_number(button: MouseButton) -> Option<i64> {
    match button {
        MouseButton::Left | MouseButton::Right => None,
        MouseButton::Middle => Some(2),
        MouseButton::Back => Some(3),
        MouseButton::Forward => Some(4),
    }
}

/// 统一构造计划，确保按钮编号与事件身份不会在各个状态转换中分别漂移。
fn make_plan(
    kind: MouseEventKind,
    button: MouseButton,
    pos: (f64, f64),
    lifecycle: MouseButtonLifecycle,
    pressure: f64,
    delta: Option<(i32, i32)>,
    flags: u64,
) -> MouseEventPlan {
    MouseEventPlan {
        kind,
        button,
        pos,
        event_number: lifecycle.event_number,
        click_state: lifecycle.click_state,
        pressure,
        button_number: mouse_button_number(button),
        delta,
        flags,
    }
}

/// 计算逻辑点平方距离，供所有按下/抬起容差判断共用同一阈值。
fn squared_distance(from: (f64, f64), to: (f64, f64)) -> f64 {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    dx * dx + dy * dy
}

/// 将协议按键映射到固定生命周期槽位，五键之外的枚举扩展会在编译期暴露遗漏。
const fn button_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}
