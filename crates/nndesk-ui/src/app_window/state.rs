//! 独立窗口快照和呈现门禁，不依赖平台事件循环。
//! @author kongweiguang

use std::{cell::Cell, rc::Rc, sync::Arc};

use super::{AppWindowInputEvent, StandaloneAppWindowBridge};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppWindowCandidate {
    pub window_id: u64,
    pub title: String,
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
}

impl StandaloneAppWindowSnapshot {
    /// 槽位会被复用，帧和输入必须同时匹配窗口、槽位与代次。
    pub fn binding(&self) -> (u64, Option<u16>, u64) {
        (self.window_id, self.stream_slot, self.generation)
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

pub struct WindowInteraction {
    pub(super) bridge: Arc<dyn StandaloneAppWindowBridge>,
    pub(super) snapshot: StandaloneAppWindowSnapshot,
    pub(super) menu_open: bool,
    focused: bool,
    presentation: Presentation,
    closed: bool,
    capture_observer: Option<Rc<dyn Fn(bool)>>,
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

    /// 桥接绑定随窗口代次变化，必须先向旧绑定释放按键。
    pub fn replace_bridge(&mut self, bridge: Arc<dyn StandaloneAppWindowBridge>) -> bool {
        if !Arc::ptr_eq(&self.bridge, &bridge) {
            self.release();
            self.bridge = bridge;
            self.presentation = Presentation::default();
            self.menu_open = false;
            self.notify_capture_observer();
            return true;
        }
        false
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
        }
    }

    /// 注册捕获许可观察者并立即同步当前门禁状态；仅由组合根绑定到原生键盘钩子目标。
    pub fn set_capture_observer(&mut self, observer: Rc<dyn Fn(bool)>) {
        let allowed = self.accepts_input();
        observer(allowed);
        self.capture_observer = Some(observer);
    }

    /// 在任何可能改变 `accepts_input` 的状态迁移后同步观察者，避免钩子目标过期。
    pub fn sync_capture_observer(&self) {
        self.notify_capture_observer();
    }

    fn notify_capture_observer(&self) {
        if let Some(observer) = &self.capture_observer {
            observer(self.accepts_input());
        }
    }

    /// 保留同一推流代次的绘制许可，避免每次遥测刷新都阻断按键。
    pub fn apply_snapshot(&mut self, next: StandaloneAppWindowSnapshot) -> bool {
        let reset =
            self.snapshot.binding() != next.binding() || self.snapshot.status != next.status;
        if reset {
            if self.streaming() {
                self.release();
            }
            self.presentation = Presentation::default();
            self.menu_open = false;
        }
        self.snapshot = next;
        self.notify_capture_observer();
        reset
    }

    /// 只为活跃推流提供当前绘制许可，暂停期的迟到帧不能开启输入。
    pub fn presentation(&self) -> Option<Presentation> {
        self.streaming().then(|| self.presentation.clone())
    }

    /// 关闭后拒绝所有滞留的异步任务。
    pub fn streaming(&self) -> bool {
        !self.closed && self.snapshot.status == StandaloneAppWindowStatus::Streaming
    }

    /// 焦点、遮罩与首帧缺一不可，窗口激活本身不等于画面就绪。
    pub fn accepts_input(&self) -> bool {
        self.streaming() && self.focused && !self.menu_open && self.presentation.0.get()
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

    /// 系统失活和 GPUI 失焦可能连续到达，按边沿释放一次。
    pub fn set_focused(&mut self, focused: bool) {
        if self.focused && !focused {
            self.release();
            self.menu_open = false;
        }
        self.focused = focused;
        self.notify_capture_observer();
    }

    /// 菜单不转移系统焦点，因此显式切断修饰键序列。
    pub fn set_menu_open(&mut self, open: bool) {
        if open && !self.menu_open {
            self.release();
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
            self.bridge.detach_and_close();
            self.notify_capture_observer();
        }
    }
}
