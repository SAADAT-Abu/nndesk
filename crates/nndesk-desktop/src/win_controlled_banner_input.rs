//! Windows 被控悬浮胶囊的输入来源隔离、一次性本地手势授权与同线程 Win32 subclass 输入保护：
//! - 通过 `GetMessageExtraInfo()` 严格区分 NNDesk 注入的 `NndeskTagged` 与本地 `Untagged` 输入；
//! - 消费全部注入鼠标/键盘消息，仅对匹配的本地左键按下/抬起授予一次性本地动作资格；
//! - 本地 `HTCAPTION` 按下由 subclass 自行捕获并仅以本地未标记移动经 `SetWindowPos` 拖动窗口，
//!   不进入 GPUI/DefWindowProc 原生模态移动循环。
//!
//! @author kongweiguang

use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;

/// Win32 `HTCAPTION` 命中码，供纯状态机与消息解码共用。
pub(crate) const HT_CAPTION: u32 = 2;
/// `WM_MOUSEACTIVATE` 本地输入返回码：不激活但允许后续鼠标消息。
pub(crate) const MA_NOACTIVATE: isize = 3;
/// `WM_MOUSEACTIVATE` 注入输入返回码：不激活且吞掉触发消息。
pub(crate) const MA_NOACTIVATEANDEAT: isize = 4;

/// 单条指针/键盘消息的来源分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InputOrigin {
    /// NNDesk 远程注入产生的输入，必须全部消费且不得授予本地动作资格。
    NndeskTagged,
    /// 本地物理输入或未携带注入标识的输入，可形成本地手势。
    Untagged,
}

/// 按 `GetMessageExtraInfo()` 返回值判定输入来源；只有精确匹配注入魔数才视为远程注入。
pub(crate) fn classify_pointer_origin(extra_info: usize) -> InputOrigin {
    if extra_info == NNDESK_INJECTED_EXTRA_INFO {
        InputOrigin::NndeskTagged
    } else {
        InputOrigin::Untagged
    }
}

/// 胶囊窗关心的鼠标按键种类。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum BannerMouseButton {
    Left,
    Right,
    Middle,
    X(u16),
}

impl BannerMouseButton {
    /// 判断是否为需要按 Win32 契约返回 `TRUE(1)` 的 X 键。
    pub(crate) fn is_xbutton(self) -> bool {
        matches!(self, Self::X(_))
    }
}

/// 胶囊窗需要处理的输入/模式消息，与具体 Win32 常量解耦便于纯状态机回归。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BannerInputEvent {
    ClientDown {
        button: BannerMouseButton,
    },
    ClientDoubleClick {
        button: BannerMouseButton,
    },
    ClientUp {
        button: BannerMouseButton,
    },
    ClientMove,
    ClientWheelVertical,
    ClientWheelHorizontal,
    NonClientDown {
        button: BannerMouseButton,
        hit_test: u32,
    },
    NonClientDoubleClick {
        button: BannerMouseButton,
        hit_test: u32,
    },
    NonClientUp {
        button: BannerMouseButton,
    },
    NonClientMove,
    Keyboard,
    MouseActivate,
    CancelMode,
    CaptureChanged,
    Activate {
        active: bool,
    },
    KillFocus,
}

impl BannerInputEvent {
    /// 判定消费后的返回值是否遵循 `WM_XBUTTON*` / `WM_NCXBUTTON*` 的 `TRUE(1)` 契约。
    pub(crate) fn is_xbutton(self) -> bool {
        match self {
            Self::ClientDown { button }
            | Self::ClientDoubleClick { button }
            | Self::ClientUp { button }
            | Self::NonClientDown { button, .. }
            | Self::NonClientDoubleClick { button, .. }
            | Self::NonClientUp { button } => button.is_xbutton(),
            _ => false,
        }
    }
}

/// 状态缺失或代次过期时的纯返回映射：`Some` 表示直接消费并返回该值，`None` 表示普通本地消息仍转发。
/// MouseActivate 必须优先处理，避免缺失状态下本地点击激活窗口；其他注入事件保留 XButton 的 TRUE 契约。
pub(crate) fn fallback_outcome_for_missing_state(
    origin: InputOrigin,
    event: BannerInputEvent,
) -> Option<isize> {
    if event == BannerInputEvent::MouseActivate {
        return Some(match origin {
            InputOrigin::NndeskTagged => MA_NOACTIVATEANDEAT,
            InputOrigin::Untagged => MA_NOACTIVATE,
        });
    }
    (origin == InputOrigin::NndeskTagged).then(|| isize::from(event.is_xbutton()))
}

/// 带标记输入的只读分类快照：区分 MouseActivate、鼠标按键、键盘与其他消息，避免总计数掩盖未命中路径。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TaggedConsumptionSnapshot {
    pub mouse_activate: u64,
    pub mouse_button: u64,
    pub keyboard: u64,
    pub other: u64,
}

impl TaggedConsumptionSnapshot {
    /// 返回四类消息的合计数，保留给既有总计数观测接口。
    pub fn total(&self) -> u64 {
        self.mouse_activate
            .saturating_add(self.mouse_button)
            .saturating_add(self.keyboard)
            .saturating_add(self.other)
    }

    /// 按纯事件类型累计；只在来源已经判定为 NndeskTagged 时调用。
    fn record(&mut self, event: BannerInputEvent) {
        let counter = match event {
            BannerInputEvent::MouseActivate => &mut self.mouse_activate,
            BannerInputEvent::Keyboard => &mut self.keyboard,
            BannerInputEvent::ClientDown { .. }
            | BannerInputEvent::ClientDoubleClick { .. }
            | BannerInputEvent::ClientUp { .. }
            | BannerInputEvent::NonClientDown { .. }
            | BannerInputEvent::NonClientDoubleClick { .. }
            | BannerInputEvent::NonClientUp { .. } => &mut self.mouse_button,
            _ => &mut self.other,
        };
        *counter = counter.saturating_add(1);
    }
}

/// 纯输入上下文：拖动坐标使用物理屏幕像素，并携带当前左键与 HWND 捕获状态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BannerInputContext {
    pub cursor_screen: (i32, i32),
    pub window_origin: (i32, i32),
    pub left_button_down: bool,
    pub has_capture: bool,
}

/// 纯状态机输出：包装层在释放锁后按这些效果调用 Win32 API，杜绝跨可重入 API 持锁。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BannerOutcome {
    pub consume: bool,
    pub return_value: isize,
    pub set_capture: bool,
    pub release_capture: bool,
    pub move_window_to: Option<(i32, i32)>,
    pub clear_up_dispatch_state_after_forward: bool,
}

/// 本地按下候选周期：必须与同代次、同按键的本地抬起严格配对。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LocalPressCycle {
    button: BannerMouseButton,
    gesture_gen: u64,
}

/// 已提交的一次性本地动作授权：记录来源窗口与手势代次，防止跨窗口/跨周期复用。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LocalActionGrant {
    window_id: isize,
    gesture_gen: u64,
}

/// 本地捕获拖动会话：仅记录抓取偏移，每次移动由当时屏幕坐标计算目标左上角。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BannerDragSession {
    grab_offset_x: i32,
    grab_offset_y: i32,
}

/// 单个被控胶囊窗口的输入保护状态机（每 HWND 独立实例，无全局最近来源）。
#[derive(Debug)]
pub(crate) struct BannerInputState {
    window_id: isize,
    gesture_gen: u64,
    active_press: Option<LocalPressCycle>,
    action_authorization: Option<LocalActionGrant>,
    drag: Option<BannerDragSession>,
    /// 正向观测计数：按消息类别记录本窗口实际被 subclass 消费的 NndeskTagged 消息。
    tagged_consumption: TaggedConsumptionSnapshot,
    /// 正常抬起提交后在释放捕获/转发期间置位，吸收 ReleaseCapture 同步投递的 WM_CAPTURECHANGED。
    committed_capture_release_guard: bool,
}

impl BannerInputState {
    /// 为指定窗口创建全新输入状态；新建/重建时所有候选、授权与拖动都必须为空。
    pub(crate) fn new(window_id: isize) -> Self {
        Self {
            window_id,
            gesture_gen: 0,
            active_press: None,
            action_authorization: None,
            drag: None,
            tagged_consumption: TaggedConsumptionSnapshot::default(),
            committed_capture_release_guard: false,
        }
    }

    /// 读取本窗口已消费的 NndeskTagged 消息数（只读观测，供既有总计数断言）。
    pub(crate) fn tagged_consumed_count(&self) -> u64 {
        self.tagged_consumption.total()
    }

    /// 读取分类快照，供真实 SendInput 验收区分 MouseActivate、按键与键盘消费。
    pub(crate) fn tagged_consumption_snapshot(&self) -> TaggedConsumptionSnapshot {
        self.tagged_consumption
    }

    /// 推进手势代次；调用方负责在需要时清空旧授权，测试可借此构造跨代次的旧授权。
    pub(crate) fn advance_gesture_gen(&mut self) {
        self.gesture_gen = self.gesture_gen.wrapping_add(1).max(1);
    }

    /// 清除当前拖动会话；由生命周期表在窗口身份与代次验证后调用。
    pub(crate) fn clear_drag(&mut self) {
        self.drag = None;
    }

    /// 当前仍有效的本地左键按下代次；窗口身份不匹配时失败关闭。
    pub(crate) fn active_local_press_generation(&self, hwnd: isize) -> Option<u64> {
        (self.window_id == hwnd)
            .then(|| self.active_press.map(|press| press.gesture_gen))
            .flatten()
    }

    /// 按当前本地按下代次消费一次性授权；请求总会清空授权，避免错代次残留。
    pub(crate) fn take_action_authorization_for_generation(
        &mut self,
        hwnd: isize,
        expected_generation: u64,
    ) -> bool {
        matches!(
            self.action_authorization.take(),
            Some(grant)
                if grant.window_id == hwnd
                    && grant.gesture_gen == self.gesture_gen
                    && grant.gesture_gen == expected_generation
        )
    }

    /// 消费一次性本地动作授权：仅匹配来源窗口的有效授权返回 `true` 并立即清空。
    pub(crate) fn take_action_authorization(&mut self, hwnd: isize) -> bool {
        match self.action_authorization.take() {
            Some(grant) if grant.window_id == hwnd && grant.gesture_gen == self.gesture_gen => true,
            Some(_) | None => false,
        }
    }

    /// 普通鼠标抬起转发完成后清理当次状态：保护位与未消费的一次性授权必须同步清空，
    /// 避免空白点击残留授权泄漏到后续任意时刻。
    pub(crate) fn finish_forwarded_mouse_up(&mut self) {
        self.committed_capture_release_guard = false;
        self.action_authorization = None;
    }

    /// 清理全部手势/拖动/授权状态；销毁或撤销路径必须调用，防止旧周期泄漏到新窗口。
    pub(crate) fn clear_all(&mut self) {
        self.active_press = None;
        self.action_authorization = None;
        self.drag = None;
        self.committed_capture_release_guard = false;
    }

    /// 开始新的本地客户区按下候选：任何旧授权立即失效并递增代次，双击也作为独立新周期。
    fn begin_local_press(&mut self, button: BannerMouseButton) {
        self.action_authorization = None;
        self.committed_capture_release_guard = false;
        if button == BannerMouseButton::Left {
            self.advance_gesture_gen();
            self.active_press = Some(LocalPressCycle {
                button,
                gesture_gen: self.gesture_gen,
            });
        } else {
            self.active_press = None;
        }
    }

    /// 按来源与消息类型推进状态并生成消费/捕获/移动效果；拖动移动必须确认左键与本窗口捕获均有效，失配即放行并清拖动。
    pub(crate) fn process(
        &mut self,
        origin: InputOrigin,
        event: BannerInputEvent,
        ctx: BannerInputContext,
    ) -> BannerOutcome {
        let mut outcome = BannerOutcome::default();
        let tagged = origin == InputOrigin::NndeskTagged;
        if tagged {
            // 当前所有带标记的鼠标/键盘/WM_MOUSEACTIVATE 事件均按策略消费；
            // 分类计数用于正向观测 subclass 确实收到并处理了具体注入事件。
            self.tagged_consumption.record(event);
        }
        match event {
            BannerInputEvent::Keyboard => outcome.consume = tagged,
            BannerInputEvent::MouseActivate => {
                outcome.consume = true;
                outcome.return_value = if tagged {
                    MA_NOACTIVATEANDEAT
                } else {
                    MA_NOACTIVATE
                };
            }
            BannerInputEvent::ClientDown { button }
            | BannerInputEvent::ClientDoubleClick { button } => {
                if tagged {
                    outcome.consume = true;
                    outcome.return_value = isize::from(event.is_xbutton());
                    // 注入按键事件中断本地手势配对并撤销任何未消费授权，绝不完成本地点击。
                    self.active_press = None;
                    self.action_authorization = None;
                } else {
                    // 新的本地按下代表旧拖动已经失配，先解除拖动状态再进入正常按压流程。
                    self.drag = None;
                    self.begin_local_press(button);
                }
            }
            BannerInputEvent::ClientUp { button } => {
                if tagged {
                    outcome.consume = true;
                    outcome.return_value = isize::from(event.is_xbutton());
                    self.active_press = None;
                    self.action_authorization = None;
                } else if self.drag.is_some() {
                    if button == BannerMouseButton::Left {
                        self.drag = None;
                        outcome.consume = true;
                        outcome.release_capture = true;
                    }
                } else if button == BannerMouseButton::Left
                    && let Some(press) = self.active_press.take()
                    && press.button == BannerMouseButton::Left
                {
                    // 仅匹配当前有效本地左键按下的抬起可授予一次性资格；孤立/交叉抬起只放行不授权。
                    self.action_authorization = Some(LocalActionGrant {
                        window_id: self.window_id,
                        gesture_gen: press.gesture_gen,
                    });
                    self.committed_capture_release_guard = true;
                    // 非拖动客户区抬起由 GPUI 自身 ReleaseCapture；subclass 不提前释放，
                    // 仅设置保护位吸收 GPUI 释放捕获时同步触发的 WM_CAPTURECHANGED。
                    outcome.clear_up_dispatch_state_after_forward = true;
                }
            }
            BannerInputEvent::ClientMove | BannerInputEvent::NonClientMove => {
                if tagged {
                    outcome.consume = true;
                } else if self.drag.is_some() && (!ctx.left_button_down || !ctx.has_capture) {
                    // 非激活窗口可能丢失 LeftUp；按钮态或捕获一旦失配就终止拖动并放行移动。
                    self.drag = None;
                    outcome.release_capture = ctx.has_capture;
                } else if let Some(drag) = self.drag {
                    outcome.consume = true;
                    outcome.move_window_to = Some((
                        ctx.cursor_screen.0 - drag.grab_offset_x,
                        ctx.cursor_screen.1 - drag.grab_offset_y,
                    ));
                }
            }
            BannerInputEvent::ClientWheelVertical | BannerInputEvent::ClientWheelHorizontal => {
                outcome.consume = tagged;
            }
            BannerInputEvent::NonClientDown { button, hit_test }
            | BannerInputEvent::NonClientDoubleClick { button, hit_test } => {
                if tagged {
                    outcome.consume = true;
                    outcome.return_value = isize::from(event.is_xbutton());
                    self.active_press = None;
                    self.action_authorization = None;
                } else {
                    // 新本地非客户区按下使旧拖动失效；HTCAPTION 随后建立全新的抓取偏移。
                    self.drag = None;
                    if button == BannerMouseButton::Left && hit_test == HT_CAPTION {
                        // 本地标题区按下由 subclass 接管，直接 SetCapture 自定义拖动，不进入原生模态移动循环。
                        self.action_authorization = None;
                        self.active_press = None;
                        self.committed_capture_release_guard = false;
                        self.drag = Some(BannerDragSession {
                            grab_offset_x: ctx.cursor_screen.0 - ctx.window_origin.0,
                            grab_offset_y: ctx.cursor_screen.1 - ctx.window_origin.1,
                        });
                        outcome.consume = true;
                        outcome.set_capture = true;
                    }
                }
            }
            BannerInputEvent::NonClientUp { button } => {
                if tagged {
                    outcome.consume = true;
                    outcome.return_value = isize::from(event.is_xbutton());
                    self.active_press = None;
                    self.action_authorization = None;
                } else if self.drag.is_some() && button == BannerMouseButton::Left {
                    self.drag = None;
                    outcome.consume = true;
                    outcome.release_capture = true;
                }
            }
            BannerInputEvent::CancelMode | BannerInputEvent::KillFocus => {
                let had_custom_drag = self.drag.is_some();
                self.clear_all();
                // 仅释放 subclass 自己为 HTCAPTION 拖动建立的捕获，不插手 GPUI 的客户区捕获。
                outcome.release_capture = had_custom_drag;
            }
            BannerInputEvent::CaptureChanged => {
                if self.committed_capture_release_guard {
                    // 正常抬起的 ReleaseCapture 同步触发：保留已提交的一次性授权，仅消费保护标记。
                    self.committed_capture_release_guard = false;
                } else {
                    self.clear_all();
                }
            }
            BannerInputEvent::Activate { active } => {
                if !active {
                    let had_custom_drag = self.drag.is_some();
                    self.clear_all();
                    outcome.release_capture = had_custom_drag;
                }
            }
        }
        outcome
    }
}
