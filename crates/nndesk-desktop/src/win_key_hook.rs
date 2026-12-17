//! Windows 低级系统键盘钩子（`WH_KEYBOARD_LL`）：统一精确 HWND 绑定的物理键盘捕获模型。
//!
//! 设计原因：
//! - 在桌面远控画布与 RemoteApp 窗口聚焦且满足捕获条件时，统一接管修饰键、`Ctrl/Alt/Win` 组合键与功能键，
//!   经 `win_scancode_to_hid` 规范映射后按物理按下/抬起顺序转发到远端并抑制本地应用/热键/GPUI 重复消费；
//! - 未修饰文本/导航键继续透传给 GPUI，保留中文 IME 与 Unicode 输入链路；
//! - 保留 `classify_system_hook_key` / `resolve_intercepted_hook_events` 等旧纯函数供既有回归测试直接复用。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use nndesk_domain::SessionId;
use nndesk_protocol::{KeyState, ModifierFlags, ReliableInputEvent};

#[path = "win_key_hook_capture.rs"]
mod capture;

pub use capture::{
    HookCaptureDecision, HookCaptureState, HookKeyDelivery, HookKeyRoute, HookLocalAction,
    KeyboardCaptureMode, KeyboardCaptureTarget, classify_captured_key, is_modifier_hid,
    is_paste_forward_event, is_paste_key_hid, is_win_modifier, modifier_flags_from_phys,
    normalize_hook_scancode, vk_code_to_hid_usage,
};

/// 供 `win_key_hook` 转发拦截到的可靠键盘事件的回调类型。
type InputSender = Arc<dyn Fn(ReliableInputEvent) + Send + Sync>;

/// 本地保留动作回调（由组合根转换为 GPUI 主线程动作，钩子线程只投递不阻塞）。
type LocalActionHandler = Arc<dyn Fn(HookLocalAction) + Send + Sync>;

/// 单个已注册远控会话/窗口在全局钩子表中的运行状态。
struct HookSessionEntry {
    target: KeyboardCaptureTarget,
    send_input: InputSender,
    local_action: LocalActionHandler,
}

/// 进程级键盘钩子注册表与统一捕获状态机。
struct HookRegistry {
    sessions: HashMap<u64, HookSessionEntry>,
    capture: HookCaptureState,
}

/// 全局单调递增的键盘钩子注册句柄 ID 生成器，确保同 `SessionId` 的主会话窗与拆出副屏窗独立注册、互不覆盖。
static NEXT_HOOK_REGISTRATION_ID: AtomicU64 = AtomicU64::new(1);

/// 全局注册表互斥锁（所有临界区仅做极短内存读写，绝不持锁调用外部回调或阻塞）。
static REGISTRY: OnceLock<Mutex<HookRegistry>> = OnceLock::new();
/// 无锁快速通路标志：无任何启用的捕获目标时钩子回调单次原子读即刻透传。
static ANY_ACTIVE_CAPTURE: AtomicBool = AtomicBool::new(false);

/// 获取或初始化进程级钩子注册表。
fn registry() -> &'static Mutex<HookRegistry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(HookRegistry {
            sessions: HashMap::new(),
            capture: HookCaptureState::default(),
        })
    })
}

/// 根据注册表当前条目重新计算无锁快速通路标志（任一启用捕获目标即进入统一路由）。
fn refresh_active_flag(reg: &HookRegistry) {
    let any_active = reg.sessions.values().any(|entry| entry.target.enabled);
    ANY_ACTIVE_CAPTURE.store(any_active, Ordering::Release);
}

/// 收集路由结果对应的发送器与本地动作处理器，保证调用外部回调前已释放注册表锁。
struct PendingHookDispatch {
    events: Vec<(InputSender, ReliableInputEvent)>,
    local_action: Option<(LocalActionHandler, HookLocalAction)>,
}

impl PendingHookDispatch {
    fn from_deliveries(
        reg: &HookRegistry,
        deliveries: &[HookKeyDelivery],
        local_action_owner: Option<u64>,
        local_action: Option<HookLocalAction>,
    ) -> Self {
        let mut events = Vec::with_capacity(deliveries.len());
        for delivery in deliveries {
            if let Some(entry) = reg.sessions.get(&delivery.owner) {
                events.push((Arc::clone(&entry.send_input), delivery.event.clone()));
            }
        }
        let local_action = local_action.and_then(|action| {
            local_action_owner
                .and_then(|owner| reg.sessions.get(&owner))
                .map(|entry| (Arc::clone(&entry.local_action), action))
        });
        Self {
            events,
            local_action,
        }
    }

    fn dispatch(self) {
        for (sender, event) in self.events {
            sender(event);
        }
        if let Some((handler, action)) = self.local_action {
            handler(action);
        }
    }
}

/// 将钩子停用、切换会话或销毁前残留的已拦截按键列表转换为远端非修饰键释放事件：
/// 自动跳过修饰键区间（`0xE0..=0xE7`，由会话统一的 `release_all_modifiers` 负责释放），
/// 仅为 `Tab`/`Esc`/`F4`/`PrintScreen` 等非修饰键生成 `KeyState::Released` 补偿事件以防远端卡键。
pub fn build_non_modifier_release_events(
    intercepted_down: &[(u32, u16)],
) -> Vec<ReliableInputEvent> {
    intercepted_down
        .iter()
        .copied()
        .filter(|&(_vk_code, hid_usage)| !(0xE0..=0xE7).contains(&hid_usage))
        .map(|(_vk_code, hid_usage)| ReliableInputEvent::Key {
            scancode: 0,
            hid_usage: Some(hid_usage),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
        .collect()
}

/// 远控会话窗口持有的系统快捷键钩子句柄；Drop 时仅注销本窗口对应句柄，防止副屏关闭误删主窗钩子。
pub struct KeyboardHookHandle {
    registration_id: u64,
}

impl KeyboardHookHandle {
    /// 兼容入口：仅更新画布激活态与系统组合键接管开关（保留已绑定的前台 HWND / 模式 / 代次）。
    /// 任一时刻最多只允许一个会话处于活跃接管态；停用或抢占时释放其残留按键并补发屏障。
    pub fn update_state(&self, canvas_active: bool, capture_system_combos: bool) {
        self.update_target_internal(None, None, None, canvas_active, capture_system_combos);
    }

    /// 更新精确捕获目标：精确前台 HWND、查看器模式（桌面/RemoteApp）与目标代次，同时同步启用态。
    pub fn update_capture_target(
        &self,
        foreground_hwnd: isize,
        mode: KeyboardCaptureMode,
        generation: u64,
        canvas_active: bool,
        capture_system_combos: bool,
    ) {
        self.update_target_internal(
            Some(foreground_hwnd),
            Some(mode),
            Some(generation),
            canvas_active,
            capture_system_combos,
        );
    }

    /// 内部统一更新逻辑：在注册表锁内更新目标并收集需释放的按键，解锁后派发远端释放与屏障。
    fn update_target_internal(
        &self,
        foreground_hwnd: Option<isize>,
        mode: Option<KeyboardCaptureMode>,
        generation: Option<u64>,
        canvas_active: bool,
        capture_system_combos: bool,
    ) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            if canvas_active {
                // 新查看器接管时释放其他会话遗留的按住键，避免旧远端卡键或把后续释放发错会话。
                let drained = reg.capture.release_owners_except(self.registration_id);
                if !drained.is_empty() {
                    pending.push(PendingHookDispatch::from_deliveries(
                        &reg, &drained, None, None,
                    ));
                }
            }
            if let Some(entry) = reg.sessions.get_mut(&self.registration_id) {
                if let Some(hwnd) = foreground_hwnd {
                    entry.target.foreground_hwnd = hwnd;
                }
                if let Some(mode) = mode {
                    entry.target.mode = mode;
                }
                if let Some(generation) = generation {
                    entry.target.generation = generation;
                }
                let was_enabled = entry.target.enabled;
                entry.target.enabled = canvas_active;
                entry.target.capture_system_combos = capture_system_combos;
                if was_enabled && !canvas_active {
                    let drained = reg.capture.release_owner(self.registration_id);
                    if !drained.is_empty() {
                        pending.push(PendingHookDispatch::from_deliveries(
                            &reg, &drained, None, None,
                        ));
                    }
                }
            }
            refresh_active_flag(&reg);
        }
        for dispatch in pending {
            dispatch.dispatch();
        }
    }
}

impl Drop for KeyboardHookHandle {
    /// 销毁句柄时立即注销会话并清理活跃标志；释放该会话仍按住的物理键并发送屏障防远端卡键。
    fn drop(&mut self) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            let removed = reg.sessions.remove(&self.registration_id);
            let drained = reg.capture.release_owner(self.registration_id);
            if !drained.is_empty() {
                pending.push(PendingHookDispatch::from_deliveries(
                    &reg, &drained, None, None,
                ));
            }
            let _ = removed;
            refresh_active_flag(&reg);
        }
        for dispatch in pending {
            dispatch.dispatch();
        }
    }
}

/// 为指定远控会话窗口注册桌面模式的低级钩子句柄（兼容旧入口，使用空本地动作处理器）。
pub fn register_session_keyboard_hook(
    session_id: SessionId,
    send_input: Arc<dyn Fn(ReliableInputEvent) + Send + Sync>,
) -> KeyboardHookHandle {
    register_keyboard_capture_hook(
        session_id,
        KeyboardCaptureMode::Desktop,
        send_input,
        Arc::new(|_| {}),
    )
}

/// 注册支持精确 HWND、桌面/RemoteApp 模式与本地动作回调的统一键盘捕获句柄；Windows 下懒启动消息泵线程。
pub fn register_keyboard_capture_hook(
    session_id: SessionId,
    mode: KeyboardCaptureMode,
    send_input: Arc<dyn Fn(ReliableInputEvent) + Send + Sync>,
    local_action: LocalActionHandler,
) -> KeyboardHookHandle {
    let _ = session_id;
    #[cfg(windows)]
    ensure_windows_hook_thread();

    let registration_id = NEXT_HOOK_REGISTRATION_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut reg) = registry().lock() {
        reg.sessions.insert(
            registration_id,
            HookSessionEntry {
                target: KeyboardCaptureTarget {
                    registration_id,
                    foreground_hwnd: 0,
                    generation: 0,
                    mode,
                    enabled: false,
                    capture_system_combos: false,
                },
                send_input,
                local_action,
            },
        );
        refresh_active_flag(&reg);
    }

    KeyboardHookHandle { registration_id }
}

/// 纯函数判定指定虚拟键码与修饰键组合是否应由低级钩子拦截并映射为远端 HID Usage ID：
/// - 将本地保留组合交给 GPUI，保留动作与窗口输入共用 HID 分类；
/// - 拦截会被 Windows Shell/DWM 抢占的系统热键：`LWin`/`RWin`、`Alt(+Shift)+Tab`、`Alt/Ctrl+Esc`、`Alt+F4`、`PrintScreen`；
/// - 返回 `Some(hid_usage)` 表示拦截并转发到远端，返回 `None` 表示原样透传给本地窗口与操作系统。
pub fn classify_system_hook_key(vk_code: u32, ctrl: bool, alt: bool, shift: bool) -> Option<u16> {
    let _ = shift;

    // 1. 严格放行 NNDesk 本地保留控制快捷键（Ctrl+Alt 组合），避免远端截走全屏/退出/切屏/菜单热键。
    if ctrl && alt && is_local_reserved_ctrl_alt_vk(vk_code) {
        return None;
    }

    // 2. 拦截会被 Windows Shell / DWM 截获的系统级组合键并转换为 USB HID Usage ID。
    match vk_code {
        // VK_LWIN -> HID Keyboard Left GUI (0xE3)
        0x5B => Some(0xE3),
        // VK_RWIN -> HID Keyboard Right GUI (0xE7)
        0x5C => Some(0xE7),
        // VK_TAB while Alt is held (Alt+Tab / Alt+Shift+Tab) -> HID Tab (0x2B)
        0x09 if alt => Some(0x2B),
        // VK_ESCAPE while Alt or Ctrl is held (Alt+Esc / Ctrl+Esc / Ctrl+Shift+Esc) -> HID Escape (0x29)
        0x1B if alt || ctrl => Some(0x29),
        // VK_F4 while Alt is held (Alt+F4) -> HID F4 (0x3D)
        0x73 if alt => Some(0x3D),
        // VK_SNAPSHOT (PrintScreen) -> HID PrintScreen (0x46)
        0x2C => Some(0x46),
        _ => None,
    }
}

/// 将 Windows 字母、功能键和控制键转换为 HID 后查询 UI 的动作表，避免重复维护快捷键语义。
pub fn is_local_reserved_ctrl_alt_vk(vk_code: u32) -> bool {
    let usage = match vk_code {
        0x41..=0x5A => 0x04 + (vk_code - 0x41) as u16,
        0x70..=0x7B => 0x3A + (vk_code - 0x70) as u16,
        0x0D => 0x28, // Enter
        0x13 => 0x48, // Pause
        0x23 => 0x4D, // End
        0x2E => 0x4C, // Delete
        0x08 => 0x2A, // Backspace
        0x25 => 0x50, // Left
        0x27 => 0x4F, // Right
        0xDB => 0x2F, // [
        0xDD => 0x30, // ]
        _ => return false,
    };
    nndesk_ui::InputBridge::ctrl_alt_action_for_hid(usage).is_some()
}

/// 物理修饰键瞬时采样状态，由 Windows 低级键盘钩子通过 `GetAsyncKeyState` 采集后传入纯决策逻辑。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HookPhysicalModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub lwin: bool,
    pub rwin: bool,
    pub lctrl: bool,
    pub rctrl: bool,
    pub lalt: bool,
    pub ralt: bool,
    pub lshift: bool,
    pub rshift: bool,
}

/// 纯函数构造与当前拦截按键同步的 `ModifierFlags` 位图：
/// 除实时物理采样外，额外核对 `intercepted_down` 中已拦截的 `LWin`/`RWin`，
/// 避免 `Win` 被低级钩子吞掉后 `GetAsyncKeyState` 报告失真导致远端缺少 `META` 修饰位。
pub fn build_hook_modifiers(
    vk_code: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
    intercepted_down: &HashMap<u32, u16>,
) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if phys.shift || phys.lshift || phys.rshift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if phys.ctrl || phys.lctrl || phys.rctrl {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if phys.alt || phys.lalt || phys.ralt {
        flags = flags.with(ModifierFlags::ALT);
    }
    let meta_down = match vk_code {
        0x5B => is_key_down || phys.rwin || intercepted_down.contains_key(&0x5C),
        0x5C => is_key_down || phys.lwin || intercepted_down.contains_key(&0x5B),
        _ => {
            phys.lwin
                || phys.rwin
                || intercepted_down.contains_key(&0x5B)
                || intercepted_down.contains_key(&0x5C)
        }
    };
    if meta_down {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 纯函数执行单次低级键盘钩子拦截判定并生成待发送的 FIFO 可靠输入事件序列（旧系统键回归兼容路径）：
/// - `KeyDown`：命中系统组合键时记录至 `intercepted_down`；若为依赖 `Alt`/`Ctrl` 的组合键
///   （`Alt+Tab`/`Alt+F4`/`Alt+Esc`/`Ctrl+Esc`），在目标键之前同步前置幂等 `LCtrl(0xE0)`/`LAlt(0xE2)` 按下事件，
///   确保即使 GPUI UI 线程滞后半帧，远端也严格先看到修饰键再看到目标键；
/// - `KeyUp`：严格仅当 `intercepted_down` 中存在成对记录时才拦截并移除，绝不吞掉外部切入或未拦截按键的 `KeyUp`。
pub fn resolve_intercepted_hook_events(
    intercepted_down: &mut HashMap<u32, u16>,
    vk_code: u32,
    scancode: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
) -> Option<Vec<ReliableInputEvent>> {
    let hid_usage = if is_key_down {
        let hid = classify_system_hook_key(vk_code, phys.ctrl, phys.alt, phys.shift)?;
        intercepted_down.insert(vk_code, hid);
        hid
    } else {
        intercepted_down.remove(&vk_code)?
    };

    let modifiers = build_hook_modifiers(vk_code, is_key_down, phys, intercepted_down);
    let mut events = Vec::with_capacity(3);

    if is_key_down {
        let requires_ctrl = vk_code == 0x1B && phys.ctrl;
        let requires_alt = matches!(vk_code, 0x09 | 0x73 | 0x1B) && phys.alt;
        if requires_ctrl {
            events.push(ReliableInputEvent::Key {
                scancode: 0x1D,
                hid_usage: Some(0xE0),
                state: KeyState::Pressed,
                modifiers,
            });
        }
        if requires_alt {
            events.push(ReliableInputEvent::Key {
                scancode: 0x38,
                hid_usage: Some(0xE2),
                state: KeyState::Pressed,
                modifiers,
            });
        }
    }

    events.push(ReliableInputEvent::Key {
        scancode,
        hid_usage: Some(hid_usage),
        state: if is_key_down {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        modifiers,
    });
    Some(events)
}

#[cfg(windows)]
#[path = "win_key_hook_ll.rs"]
mod win_impl;

#[cfg(windows)]
use win_impl::ensure_windows_hook_thread;
