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
use nndesk_ui::app_window::StandaloneCapturePolicy;

#[path = "win_key_hook_capture.rs"]
mod capture;

pub use capture::{
    HookCaptureDecision, HookCaptureState, HookKeyDelivery, HookKeyRoute, HookLocalAction,
    KeyboardCaptureMode, KeyboardCaptureTarget, classify_captured_key, is_modifier_hid,
    is_paste_forward_event, is_paste_forward_event_for_policy, is_paste_key_hid, is_win_modifier,
    modifier_flags_from_phys, normalize_hook_scancode, prepare_hook_event_for_policy,
    remap_hook_event_for_policy, vk_code_to_hid_usage,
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
/// 无锁快速通路标志：捕获状态机仍持有待释放/待清理的物理键账本（`owned_down`、
/// `suppressed_until_up` 或 AltGr 伪 Ctrl 标记非空）。
///
/// 设计原因：失焦后 `ANY_ACTIVE_CAPTURE` 变为 `false`，但账本里可能还有待物理抬起的修饰键；
/// 若快路直接透传，失焦期间松开的 Ctrl 永远不会被清除，回到 nnDesk 后第一次 Ctrl 被静默吞掉。
static HAS_PENDING_HOOK_STATE: AtomicBool = AtomicBool::new(false);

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

/// 重新计算“仍有待物理释放清理的账本”标志，必须与 `refresh_active_flag` 在同一临界区内调用。
fn refresh_pending_flag(reg: &HookRegistry) {
    HAS_PENDING_HOOK_STATE.store(reg.capture.has_pending_hook_state(), Ordering::Release);
}

/// 低级钩子是否需要进入统一路由：任一捕获目标启用，或状态机仍有待物理释放清理的账本。
///
/// 该判定必须无锁且极快（钩子线程每键调用），但结论必须覆盖“失焦后仍需清理”的场景。
pub fn hook_processing_required() -> bool {
    ANY_ACTIVE_CAPTURE.load(Ordering::Acquire) || HAS_PENDING_HOOK_STATE.load(Ordering::Acquire)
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

/// 在注册表锁内执行统一捕获路由，锁外派发远端事件与本地保留动作；返回是否应抑制本地投递。
///
/// 设计原因：低级钩子回调与回归测试必须走**同一条**路径，否则“失焦清理”“精确 HWND 绑定”
/// 这些关键语义只能在真机上碰运气验证。因此把采样后的物理状态与前台窗口作为参数传入，
/// Win32 采样本身留在钩子线程。
pub fn route_physical_key(
    vk_code: u32,
    scan_code: u32,
    extended: bool,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
    foreground_hwnd: Option<isize>,
) -> Option<bool> {
    let mut reg = lock_registry_bounded()?;
    let target = foreground_hwnd.and_then(|hwnd| {
        reg.sessions
            .values()
            .find(|entry| entry.target.matches_foreground(hwnd))
            .map(|entry| entry.target)
    });
    let route = reg.capture.route(
        target.as_ref(),
        vk_code,
        scan_code,
        extended,
        is_key_down,
        phys,
    );
    // 账本发生变化后必须刷新待清理标志，确保下一次物理抬起不会因快路被跳过。
    refresh_pending_flag(&reg);
    if !route.suppress_local && route.deliveries.is_empty() && route.local_action.is_none() {
        return None;
    }
    let dispatch = PendingHookDispatch::from_deliveries(
        &reg,
        &route.deliveries,
        route.local_action_owner,
        route.local_action,
    );
    let suppress_local = route.suppress_local;
    drop(reg);
    dispatch.dispatch();
    Some(suppress_local)
}

/// 有界短重试获取注册表锁：低级钩子绝不能长时间阻塞 Windows 输入，
/// 但键抬起一旦被 `try_lock` 丢弃，钩子账本就会永久卡住（远端卡键）。
/// 注册表临界区只做纯内存读写，因此先自旋/让出若干次，最后才短路到阻塞锁。
fn lock_registry_bounded() -> Option<std::sync::MutexGuard<'static, HookRegistry>> {
    const SPIN_ATTEMPTS: u32 = 64;
    for attempt in 0..SPIN_ATTEMPTS {
        if let Ok(guard) = registry().try_lock() {
            return Some(guard);
        }
        if attempt % 8 == 7 {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
    registry().lock().ok()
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
        let policy = if canvas_active {
            StandaloneCapturePolicy::Active
        } else {
            StandaloneCapturePolicy::Inactive
        };
        self.update_target_internal(None, None, None, policy, capture_system_combos);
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
        let policy = if canvas_active {
            StandaloneCapturePolicy::Active
        } else {
            StandaloneCapturePolicy::Inactive
        };
        self.update_target_internal(
            Some(foreground_hwnd),
            Some(mode),
            Some(generation),
            policy,
            capture_system_combos,
        );
    }

    /// 以显式三态策略更新捕获目标：同 `input_epoch` 重绑期间传入 `ReleaseOnly` 仅停新捕获、
    /// 不调用 `release_owner`，保留 `owned_down` 让物理松开仍按原 owner 配对转发。
    pub fn update_capture_policy(
        &self,
        foreground_hwnd: isize,
        mode: KeyboardCaptureMode,
        generation: u64,
        policy: StandaloneCapturePolicy,
        capture_system_combos: bool,
    ) {
        self.update_target_internal(
            Some(foreground_hwnd),
            Some(mode),
            Some(generation),
            policy,
            capture_system_combos,
        );
    }

    /// 内部统一更新逻辑：在注册表锁内更新目标并按三态策略决定是否释放持键，解锁后派发远端事件。
    fn update_target_internal(
        &self,
        foreground_hwnd: Option<isize>,
        mode: Option<KeyboardCaptureMode>,
        generation: Option<u64>,
        policy: StandaloneCapturePolicy,
        capture_system_combos: bool,
    ) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            let canvas_active = policy == StandaloneCapturePolicy::Active;
            if canvas_active {
                // 新查看器接管时释放其他会话遗留的按住键，避免旧远端卡键或把后续释放发错会话。
                let drained = reg.capture.release_owners_except(self.registration_id);
                if !drained.is_empty() {
                    pending.push(PendingHookDispatch::from_deliveries(
                        &reg, &drained, None, None,
                    ));
                }
            }
            let release_self = if let Some(entry) = reg.sessions.get_mut(&self.registration_id) {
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
                policy == StandaloneCapturePolicy::Inactive && was_enabled
            } else {
                false
            };
            if policy == StandaloneCapturePolicy::Inactive
                && (release_self || reg.capture.has_owned_for(self.registration_id))
            {
                let drained = reg.capture.release_owner(self.registration_id);
                if !drained.is_empty() {
                    pending.push(PendingHookDispatch::from_deliveries(
                        &reg, &drained, None, None,
                    ));
                }
            }
            refresh_active_flag(&reg);
            refresh_pending_flag(&reg);
        }
        for dispatch in pending {
            dispatch.dispatch();
        }
    }
}

impl Drop for KeyboardHookHandle {
    /// 销毁句柄时立即注销会话并清理活跃标志；释放该会话仍按住的物理键并发送屏障防远端卡键。
    ///
    /// 设计约束：必须**先**释放按键并解析发送器回调、**再**移除会话条目，否则释放事件会因为
    /// 找不到注册而全部被丢弃（异常窗口销毁、实体意外不存在的场景下就再没有保底释放）。
    fn drop(&mut self) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            let drained = reg.capture.release_owner(self.registration_id);
            if !drained.is_empty() {
                pending.push(PendingHookDispatch::from_deliveries(
                    &reg, &drained, None, None,
                ));
            }
            reg.sessions.remove(&self.registration_id);
            refresh_active_flag(&reg);
            refresh_pending_flag(&reg);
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
        refresh_pending_flag(&reg);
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
