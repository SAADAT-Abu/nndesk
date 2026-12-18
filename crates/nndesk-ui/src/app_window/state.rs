//! 独立窗口快照和呈现门禁，不依赖平台事件循环。
//! @author kongweiguang

use std::{cell::Cell, rc::Rc, sync::Arc};

use super::{AppWindowInputEvent, StandaloneAppWindowBridge};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppWindowCandidate {
    pub window_id: u64,
    pub title: String,
}

/// 软输入阻塞原因，独立于视频流状态，用于保留实时画面并显示紧凑恢复入口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowInputBlock {
    #[default]
    FocusLost,
    Occluded,
    ObstructionPersistent,
}

/// 独立窗口当前的控制资格；Background 为后台预览，Ready 才允许转发输入。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowControlState {
    #[default]
    Background,
    Activating,
    Ready,
    Blocked(AppWindowInputBlock),
}

/// 独立应用捕获观察者策略：区分正常捕获、同 epoch 重绑仅配对释放与彻底失活。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StandaloneCapturePolicy {
    /// `accepts_input() == true`：捕获新按键/快捷键与配对释放。
    Active,
    /// 同 `input_epoch` 重绑等待首帧期间：暂停新捕获，保留 `owned_down` 供物理松开配对。
    ReleaseOnly,
    /// 失焦、菜单打开、软/硬暂停、撤权、断连、epoch 变更或关闭：立即释放全部持键。
    #[default]
    Inactive,
}

/// 画布按下手势的处理结果：正常发送按下、触发一次激活并吞掉整次点击，或静默吞掉。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasPressOutcome {
    Sent,
    Activate,
    Consumed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowQualityPreset {
    #[default]
    Auto,
    Smooth,
    Balanced,
    High,
}

/// 独立窗口本地动作（由底层钩子或 GPUI 回退路径统一派发，不干扰远端应用进程）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandaloneAppLocalAction {
    /// 打开/关闭本地应用菜单（`Ctrl+Alt+M`）。
    ToggleMenu,
    /// 本地解绑并关闭窗口，保留远端应用（`Alt+F4`）。
    DetachWindow,
    /// 切换本地窗口全屏（`Ctrl+Alt+F` / `F11`）。
    ToggleFullscreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppWindowPauseReason {
    Minimized,
    Occluded,
    FocusLost,
    UacOrSecureDesktop,
    Locked,
    BudgetSuspended,
    CaptureError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandaloneAppWindowStatus {
    Connecting {
        stage: String,
    },
    Launching {
        app_name: String,
        can_cancel: bool,
    },
    SelectCandidate {
        app_name: String,
        candidates: Vec<AppWindowCandidate>,
    },
    Streaming,
    Paused {
        reason: AppWindowPauseReason,
        can_restore: bool,
    },
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
    },
    RemoteClosed {
        app_name: String,
    },
    Conflict {
        message: String,
    },
    UpgradeRequired {
        message: String,
    },
    SessionEnded {
        message: String,
    },
    LaunchFailed {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl Default for StandaloneAppWindowStatus {
    /// 初始状态没有窗口绑定和呈现许可，不能提前投递输入。
    fn default() -> Self {
        Self::Connecting {
            stage: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StandaloneAppWindowSnapshot {
    pub status: StandaloneAppWindowStatus,
    pub window_id: u64,
    pub stream_slot: Option<u16>,
    pub generation: u64,
    /// 输入所有权连续代次；与视频 `(stream_slot, generation)` 正交，终止边界必须改变。
    pub input_epoch: u64,
    pub app_name: String,
    pub window_title: String,
    pub device_name: String,
    pub icon_png: Option<Arc<[u8]>>,
    pub quality_preset: AppWindowQualityPreset,
    pub clipboard_enabled: bool,
    pub rtt_ms: Option<u32>,
    pub fps: Option<u32>,
    pub path_label: String,
    pub remote_width: u32,
    pub remote_height: u32,
    pub dpi_scale_percent: u16,
    pub can_restore_original_bounds: bool,
    pub control_state: AppWindowControlState,
}

impl StandaloneAppWindowSnapshot {
    /// 槽位会被复用，帧和输入必须同时匹配窗口、槽位与代次。
    pub fn binding(&self) -> (u64, Option<u16>, u64) {
        (self.window_id, self.stream_slot, self.generation)
    }

    /// 只依据查看端显式分配的 `input_epoch` 判断连续重绑，不再从两次状态差异猜测所有权。
    /// 视频绑定变化仍然独立强制重新呈现首帧。
    pub fn is_same_window_rebind(&self, next: &Self) -> bool {
        let rebindable = |status: &StandaloneAppWindowStatus| {
            matches!(
                status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            )
        };
        self.input_epoch != 0
            && self.input_epoch == next.input_epoch
            && self.window_id != 0
            && self.window_id == next.window_id
            && self.binding() != next.binding()
            && rebindable(&self.status)
            && rebindable(&next.status)
    }
}

#[derive(Clone, Default)]
pub struct Presentation(Rc<Cell<bool>>);

impl Presentation {
    /// 只有成功完成画布绘制才置位；旧绘制闭包持有的是旧代次的独立标志。
    pub fn mark_painted(&self) {
        self.0.set(true);
    }

    /// 首帧状态独立于本地焦点，避免未激活窗口一直显示等待遮罩。
    pub fn is_painted(&self) -> bool {
        self.0.get()
    }

    /// 延迟绘制回调只允许影响它所属的代次。
    pub fn same_generation(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// 一次原子快照提交的正交副作用；调用方不得把输入连续性当成首帧许可。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotTransition {
    pub presentation_reset: bool,
    pub input_reset: bool,
    /// 视图层已安装新首帧计时器后才可执行的自动激活，避免同步桥回调抢先请求。
    pub auto_activation: bool,
}

pub struct WindowInteraction {
    pub(super) bridge: Arc<dyn StandaloneAppWindowBridge>,
    pub(super) snapshot: StandaloneAppWindowSnapshot,
    pub(super) menu_open: bool,
    focused: bool,
    presentation: Presentation,
    closed: bool,
    capture_observer: Option<Rc<dyn Fn(StandaloneCapturePolicy)>>,
    /// 已建立激活捕获的连续输入代次，用于在同 epoch 重绑等待首帧期间保持 `ReleaseOnly`。
    capture_epoch: Cell<Option<u64>>,
    auto_activate_on_stream: bool,
    /// 标记本地刚发起且尚未被主导端快照确认的乐观激活，仅用于挡住同焦点的在途旧 Background。
    optimistic_activating: bool,
}

impl WindowInteraction {
    /// 旧候选行可能在新请求后才收到点击；必须同时校验桥和当前候选集合。
    pub fn select_candidate_from(
        &self,
        bridge: &Arc<dyn StandaloneAppWindowBridge>,
        window_id: u64,
    ) -> bool {
        if self.closed || !Arc::ptr_eq(&self.bridge, bridge) {
            return false;
        }
        if let StandaloneAppWindowStatus::SelectCandidate { candidates, .. } = &self.snapshot.status
            && candidates
                .iter()
                .any(|candidate| candidate.window_id == window_id)
        {
            bridge.select_candidate(window_id);
            return true;
        }
        false
    }

    /// 计算快照副作用：输入 epoch 负责持键连续性，视频 binding/status 负责首帧许可。
    fn plan_snapshot(
        &self,
        next: &StandaloneAppWindowSnapshot,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        let binding_changed = self.snapshot.binding() != next.binding();
        let status_changed = self.snapshot.status != next.status;
        let rebindable = |status: &StandaloneAppWindowStatus| {
            matches!(
                status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            )
        };
        let preserve_input = self.snapshot.input_epoch != 0
            && self.snapshot.input_epoch == next.input_epoch
            && self.snapshot.window_id == next.window_id
            && rebindable(&self.snapshot.status)
            && rebindable(&next.status);
        let continuity_changed = binding_changed
            || status_changed
            || self.snapshot.input_epoch != next.input_epoch
            || self.snapshot.window_id != next.window_id;
        let leaving_ready = self.snapshot.control_state == AppWindowControlState::Ready
            && next.control_state != AppWindowControlState::Ready;
        SnapshotTransition {
            presentation_reset: force_presentation_reset || binding_changed || status_changed,
            input_reset: force_input_reset
                || leaving_ready
                || (continuity_changed && !preserve_input),
            auto_activation: false,
        }
    }

    /// 原子提交桥接与快照：先在旧桥完成必要的释放，再安装新桥并触发自动激活。
    /// 同一连续 epoch 可以保留持键，但任何新视频绑定都获得全新 presentation。
    pub fn apply_binding(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        self.apply_binding_impl(
            next,
            bridge,
            force_input_reset,
            force_presentation_reset,
            false,
        )
    }

    /// 视图专用入口：保留自动激活标记，由调用方安装首帧计时后再消费。
    pub(super) fn apply_binding_deferred(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        self.apply_binding_impl(
            next,
            bridge,
            force_input_reset,
            force_presentation_reset,
            true,
        )
    }

    /// 原子安装桥和快照；是否立即消费自动激活由调用方按计时器顺序显式选择。
    fn apply_binding_impl(
        &mut self,
        mut next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
        defer_auto_activation: bool,
    ) -> SnapshotTransition {
        let mut transition = self.plan_snapshot(&next, force_input_reset, force_presentation_reset);
        if self.optimistic_activating && !transition.presentation_reset && !transition.input_reset {
            if self.focused
                && next.status == StandaloneAppWindowStatus::Streaming
                && next.control_state == AppWindowControlState::Background
            {
                next.control_state = AppWindowControlState::Activating;
            } else {
                self.optimistic_activating = false;
            }
        }
        let was_streaming = self.streaming();
        let was_accepting = self.accepts_input();
        if !self.closed && was_streaming && transition.input_reset {
            self.bridge
                .send_input(AppWindowInputEvent::ReleaseAllModifiers);
        }
        if transition.input_reset {
            self.capture_epoch.set(None);
        } else if was_accepting && self.snapshot.input_epoch != 0 {
            self.capture_epoch.set(Some(self.snapshot.input_epoch));
        }
        if transition.input_reset || transition.presentation_reset {
            self.optimistic_activating = false;
        }
        if transition.presentation_reset {
            self.presentation = Presentation::default();
            self.menu_open = false;
        }
        self.bridge = bridge;
        self.snapshot = next;
        if transition.input_reset && self.accepts_input() {
            // 极少数 `input_reset` 但 `accepts_input` 仍为真的过渡，先显式发出 Inactive 释放旧 owner 持键。
            if let Some(observer) = &self.capture_observer {
                observer(StandaloneCapturePolicy::Inactive);
            }
        }
        self.notify_capture_observer();
        transition.auto_activation =
            defer_auto_activation && self.auto_activate_on_stream && self.streaming();
        if !defer_auto_activation {
            let _ = self.consume_auto_activation();
        }
        transition
    }

    /// 兼容现有调用方，返回是否重置呈现；需要完整副作用时使用 `apply_snapshot_transition`。
    pub fn apply_snapshot(&mut self, next: StandaloneAppWindowSnapshot) -> bool {
        self.apply_snapshot_transition(next).presentation_reset
    }

    /// 以当前桥原子更新快照，并把输入与呈现副作用显式返回给视图层。
    pub fn apply_snapshot_transition(
        &mut self,
        next: StandaloneAppWindowSnapshot,
    ) -> SnapshotTransition {
        let bridge = self.bridge.clone();
        self.apply_binding(next, bridge, false, false)
    }

    /// 显式换桥表示旧绑定终止；连续重绑应改用携带同一 epoch 的 `apply_binding`。
    pub fn replace_bridge(&mut self, bridge: Arc<dyn StandaloneAppWindowBridge>) -> bool {
        if Arc::ptr_eq(&self.bridge, &bridge) {
            return false;
        }
        let snapshot = self.snapshot.clone();
        self.apply_binding(snapshot, bridge, true, true);
        true
    }

    /// 保留旧入口供兼容调用；`preserve_input` 只影响持键，绝不继承旧首帧许可。
    pub fn replace_bridge_with_flag(
        &mut self,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        preserve_input: bool,
    ) -> bool {
        if Arc::ptr_eq(&self.bridge, &bridge) {
            return false;
        }
        let snapshot = self.snapshot.clone();
        self.apply_binding(snapshot, bridge, !preserve_input, true);
        true
    }

    /// 即使初始快照已经推流，仍需等待当前窗口的首次实际呈现。
    pub fn new(
        snapshot: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
    ) -> Self {
        Self {
            snapshot,
            bridge,
            menu_open: false,
            focused: false,
            presentation: Presentation::default(),
            closed: false,
            capture_observer: None,
            capture_epoch: Cell::new(None),
            auto_activate_on_stream: true,
            optimistic_activating: false,
        }
    }

    /// 计算当前原生键盘钩子应执行的捕获策略，避免同 epoch 重绑期间误触发 `release_owner`。
    pub fn capture_policy(&self) -> StandaloneCapturePolicy {
        if self.accepts_input() {
            if self.snapshot.input_epoch != 0 {
                self.capture_epoch.set(Some(self.snapshot.input_epoch));
            }
            return StandaloneCapturePolicy::Active;
        }
        let same_epoch_rebind = !self.closed
            && self.focused
            && !self.menu_open
            && self.snapshot.input_epoch != 0
            && self.capture_epoch.get() == Some(self.snapshot.input_epoch)
            && self.snapshot.control_state == AppWindowControlState::Ready
            && matches!(
                self.snapshot.status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            );
        if same_epoch_rebind {
            StandaloneCapturePolicy::ReleaseOnly
        } else {
            StandaloneCapturePolicy::Inactive
        }
    }

    /// 注册三态捕获策略观察者并立即同步当前策略；组合根据此区分重绑空档与真实失活。
    pub fn set_capture_policy_observer(&mut self, observer: Rc<dyn Fn(StandaloneCapturePolicy)>) {
        let policy = self.capture_policy();
        observer(policy);
        self.capture_observer = Some(observer);
    }

    /// 向后兼容布尔观察者：仅在 `Active` 时报告允许新捕获，重绑期与失活均报告 `false`。
    pub fn set_capture_observer(&mut self, observer: Rc<dyn Fn(bool)>) {
        self.set_capture_policy_observer(Rc::new(move |policy| {
            observer(policy == StandaloneCapturePolicy::Active);
        }));
    }

    /// 在任何可能改变 `accepts_input` 的状态迁移后同步观察者，避免钩子目标过期。
    pub fn sync_capture_observer(&self) {
        self.notify_capture_observer();
    }

    /// 将当前三态捕获策略同步给已注册的原生键盘钩子观察者。
    fn notify_capture_observer(&self) {
        let policy = self.capture_policy();
        if let Some(observer) = &self.capture_observer {
            observer(policy);
        }
    }

    /// 仅新壳或显式恢复动作重新武装一次首流自动激活，常规换代/DPI 重绑不得抢回焦点。
    pub fn arm_auto_activation(&mut self) {
        self.auto_activate_on_stream = true;
    }

    /// 当前壳到达首次可推流状态时消费一次性自动激活标记，且只在本地活跃后台态真正请求焦点。
    pub fn consume_auto_activation(&mut self) -> bool {
        if !self.auto_activate_on_stream || !self.streaming() {
            return false;
        }
        self.auto_activate_on_stream = false;
        self.focused
            && self.snapshot.control_state == AppWindowControlState::Background
            && self.begin_activation()
    }

    /// 本地活跃且已呈现画面时的软恢复胶囊状态；后台非活跃窗口保持纯实时预览无提示。
    pub fn soft_recovery_block(
        &self,
        waiting_for_frame: bool,
        activation_hint_visible: bool,
    ) -> Option<Option<AppWindowInputBlock>> {
        if !self.streaming() || waiting_for_frame || !self.focused {
            return None;
        }
        match self.snapshot.control_state {
            AppWindowControlState::Activating if activation_hint_visible => Some(None),
            AppWindowControlState::Background => Some(Some(AppWindowInputBlock::FocusLost)),
            AppWindowControlState::Blocked(block) => Some(Some(block)),
            _ => None,
        }
    }

    /// 当前控制态是否允许自动激活或恢复（后台或软阻塞）。
    pub fn can_request_activation(&self) -> bool {
        self.streaming()
            && matches!(
                self.snapshot.control_state,
                AppWindowControlState::Background | AppWindowControlState::Blocked(_)
            )
    }

    /// 本地显式激活只发一次意图并立即置为激活态，避免连续点击重复请求。
    pub fn begin_activation(&mut self) -> bool {
        if !self.can_request_activation() {
            return false;
        }
        self.snapshot.control_state = AppWindowControlState::Activating;
        self.optimistic_activating = true;
        self.capture_epoch.set(None);
        self.bridge.request_focus();
        self.notify_capture_observer();
        true
    }

    /// 是否处于本地激活进行态，供 UI 消费点击手势而不重复请求。
    pub fn activating(&self) -> bool {
        self.snapshot.control_state == AppWindowControlState::Activating
    }

    /// 当前控制资格快照，供状态测试与渲染门禁读取。
    pub fn control_state(&self) -> AppWindowControlState {
        self.snapshot.control_state
    }

    /// 画布按下统一决策：仅远端画面内的点击才可发送按下或触发激活；留白/黑边始终静默消费。
    pub fn canvas_press(
        &mut self,
        pos: Option<nndesk_application::NormalizedCoord>,
        button: nndesk_application::MouseButton,
        painted: bool,
        local_active: bool,
    ) -> CanvasPressOutcome {
        let Some(pos) = pos else {
            return CanvasPressOutcome::Consumed;
        };
        if self.accepts_input() {
            if self.press_button(pos, button) {
                return CanvasPressOutcome::Sent;
            }
            return CanvasPressOutcome::Consumed;
        }
        if self.streaming() && painted && local_active && self.focused && self.begin_activation() {
            return CanvasPressOutcome::Activate;
        }
        CanvasPressOutcome::Consumed
    }

    /// 本地系统窗口是否已激活并拥有输入资格观察者。
    pub fn focused(&self) -> bool {
        self.focused
    }

    /// 只为活跃推流提供当前绘制许可，暂停期的迟到帧不能开启输入。
    pub fn presentation(&self) -> Option<Presentation> {
        self.streaming().then(|| self.presentation.clone())
    }

    /// 关闭后拒绝所有滞留的异步任务。
    pub fn streaming(&self) -> bool {
        !self.closed && self.snapshot.status == StandaloneAppWindowStatus::Streaming
    }

    /// 焦点、遮罩、首帧与控制就绪缺一不可，窗口激活本身不等于画面就绪。
    pub fn accepts_input(&self) -> bool {
        self.streaming()
            && self.focused
            && !self.menu_open
            && self.presentation.0.get()
            && self.snapshot.control_state == AppWindowControlState::Ready
    }

    /// 普通按下只投递当前绑定，主动申请焦点会触发换代并丢失这次按键。
    pub fn press_button(
        &self,
        pos: nndesk_application::NormalizedCoord,
        button: nndesk_application::MouseButton,
    ) -> bool {
        if !self.accepts_input() {
            return false;
        }
        self.bridge.send_input(AppWindowInputEvent::Button {
            pos,
            button,
            state: nndesk_application::KeyState::Pressed,
        });
        true
    }

    /// 所有普通键鼠输入走同一出口，拒绝黑屏期和遮罩后的迟到事件。
    pub fn send_input(&self, event: AppWindowInputEvent) {
        if self.accepts_input() {
            self.bridge.send_input(event);
        }
    }

    /// 已登记持键的配对抬起不受首帧/Launching 普通输入门禁拦截，但仍必须属于当前连续 epoch。
    pub fn send_paired_release(&self, event: AppWindowInputEvent) {
        let paired = matches!(
            event,
            AppWindowInputEvent::Key {
                state: nndesk_application::KeyState::Released,
                ..
            } | AppWindowInputEvent::Button {
                state: nndesk_application::KeyState::Released,
                ..
            }
        );
        if paired && !self.closed && self.snapshot.input_epoch != 0 {
            self.bridge.send_input(event);
        }
    }

    /// 系统失活和 GPUI 失焦可能连续到达，按边沿释放一次。
    pub fn set_focused(&mut self, focused: bool) {
        if self.focused && !focused {
            self.release();
            self.menu_open = false;
        }
        if !focused {
            self.optimistic_activating = false;
            self.capture_epoch.set(None);
        }
        self.focused = focused;
        self.notify_capture_observer();
    }

    /// 菜单不转移系统焦点，因此显式切断修饰键序列。
    pub fn set_menu_open(&mut self, open: bool) {
        if open && !self.menu_open {
            self.release();
        }
        if open {
            self.capture_epoch.set(None);
        }
        self.menu_open = open;
        self.notify_capture_observer();
    }

    /// 清理是唯一可以越过门禁的控制事件，避免远端卡键。
    pub(super) fn release(&self) {
        if !self.closed {
            self.bridge
                .send_input(AppWindowInputEvent::ReleaseAllModifiers);
        }
    }

    /// 原生关闭、快捷键和实体析构共享幂等的解绑路径。
    pub fn close(&mut self) {
        if !self.closed {
            self.release();
            self.closed = true;
            self.optimistic_activating = false;
            self.capture_epoch.set(None);
            self.bridge.detach_and_close();
            self.notify_capture_observer();
        }
    }
}

impl super::StandaloneAppWindowView {
    /// 将原生键盘钩子目标与三态捕获策略观察者绑定，区分同 epoch 重绑等待与真实失活释放。
    pub fn set_capture_policy_observer(
        &mut self,
        observer: impl Fn(StandaloneCapturePolicy) + 'static,
    ) {
        self.interaction
            .set_capture_policy_observer(Rc::new(observer));
    }
}
