//! 统一 Windows 物理键盘捕获路由（桌面与 RemoteApp 共用一套精确 HWND 绑定的按键序列状态机）。
//!
//! 设计原因：
//! - 旧钩子只拦截 5 类系统键，`Ctrl+1` 等普通应用快捷键会泄漏到本地 GPUI/热键；
//! - 这里在捕获激活且精确前台 HWND 匹配时统一接管修饰键与 Ctrl/Alt/Win 组合键及功能键，
//!   映射为 `win_scancode_to_hid` 后按物理按下/抬起严格保序转发，未修饰文本/输入法键继续走 GPUI 以保留 IME；
//! - 每个按下的物理键记录归属会话，焦点切换不会把 KeyUp 误发给新会话，
//!   本地保留快捷键触发前先释放全部远端按住键与修饰键。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use nndesk_protocol::{
    KeyState, ModifierFlags, ReliableInputEvent,
    hid::{self, usage},
};
use nndesk_ui::{InputBridge, LocalShortcutAction};

use super::HookPhysicalModifiers;

/// 当前物理键盘捕获归属的查看器模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum KeyboardCaptureMode {
    /// 远端桌面会话画布。
    Desktop,
    /// 独立远程应用窗口。
    RemoteApp,
}

/// 单个已注册查看器窗口的精确捕获目标描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardCaptureTarget {
    pub registration_id: u64,
    pub foreground_hwnd: isize,
    pub generation: u64,
    pub mode: KeyboardCaptureMode,
    pub enabled: bool,
    pub capture_system_combos: bool,
}

impl KeyboardCaptureTarget {
    /// 判断该捕获目标是否精确绑定当前前台窗口且已启用（未知 `hwnd=0` 永不匹配）。
    pub const fn matches_foreground(&self, foreground_hwnd: isize) -> bool {
        self.enabled && self.foreground_hwnd != 0 && self.foreground_hwnd == foreground_hwnd
    }
}

/// 本地保留动作（由组合根在主线程派发到对应查看器）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookLocalAction {
    /// 桌面查看器已有本地保留快捷键动作。
    LocalShortcut(LocalShortcutAction),
    /// RemoteApp `Ctrl+Alt+M`：展开/收起本地应用菜单。
    ToggleAppMenu,
    /// RemoteApp `Alt+F4`：本地解绑并关闭窗口，保持远端应用进程存活。
    DetachWindow,
    /// RemoteApp `Ctrl+Alt+F` / `F11`：切换本地窗口全屏。
    ToggleAppFullscreen,
}

/// 单个物理键的捕获策略决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookCaptureDecision {
    /// 放行给本地 OS / GPUI（未修饰文本与 IME、非接管系统组合键等）。
    PassThrough,
    /// 拦截并转发给远端。
    Remote,
    /// 命中本地保留快捷键：先释放远端按键状态再派发本地动作。
    LocalAction(HookLocalAction),
    /// 仅抑制本地投递且不转发（重复修饰键、AltGr 伪 Ctrl 等）。
    Suppress,
}

/// 单条待发送到指定注册查看器的远端事件。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookKeyDelivery {
    pub owner: u64,
    pub event: ReliableInputEvent,
}

/// 单次物理按键事件的完整路由结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HookKeyRoute {
    pub suppress_local: bool,
    pub deliveries: Vec<HookKeyDelivery>,
    pub local_action: Option<HookLocalAction>,
    pub local_action_owner: Option<u64>,
}

impl HookKeyRoute {
    /// 构造仅抑制本地且不产生远端事件的决策结果。
    fn suppressed() -> Self {
        Self {
            suppress_local: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
struct OwnedPhysicalKey {
    owner: u64,
    hid_usage: u16,
    scancode: u32,
    modifiers: ModifierFlags,
    is_modifier: bool,
}

/// 跨事件持久化的物理键盘捕获状态机（只含纯内存状态，可脱离 Windows 钩子做确定性单测）。
#[derive(Debug, Default)]
pub struct HookCaptureState {
    owned_down: HashMap<u32, OwnedPhysicalKey>,
    suppressed_until_up: HashSet<u32>,
    pseudo_altgr_ctrl_vk: Option<u32>,
}

impl HookCaptureState {
    /// 规范化 `KBDLLHOOKSTRUCT` 扫描码：拼入 E0 扩展前缀并保留 Pause 等特殊前缀。
    pub fn normalize_scan_code(scan_code: u32, extended: bool) -> u32 {
        normalize_hook_scancode(scan_code, extended)
    }

    /// 由虚拟键与规范化扫描码解析 USB HID Usage ID（优先物理扫描码，虚拟键兜底）。
    pub fn resolve_hid_usage(vk_code: u32, scan_code: u32, extended: bool) -> Option<u16> {
        let normalized = normalize_hook_scancode(scan_code, extended);
        hid::win_scancode_to_hid(normalized).or_else(|| vk_code_to_hid_usage(vk_code))
    }

    /// 当前仍由本钩子持有（按下未抬起）的物理键数量。
    pub fn owned_count(&self) -> usize {
        self.owned_down.len()
    }

    /// 仅释放指定 owner 仍按住的物理键并发送成对释放 + `ReleaseAllModifiers` 屏障。
    pub fn release_owner(&mut self, owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner == owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        for (vk, _) in &keys {
            self.owned_down.remove(vk);
            self.suppressed_until_up.insert(*vk);
        }
        self.build_release_deliveries(keys, Some(owner))
    }

    /// 切换活跃查看器时仅释放其他会话遗留按键，避免旧会话卡键且保留当前会话自有状态。
    pub fn release_owners_except(&mut self, keep_owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner != keep_owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        for (vk, _) in &keys {
            self.owned_down.remove(vk);
            self.suppressed_until_up.insert(*vk);
        }
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        self.build_release_deliveries_with_owners(keys, owners)
    }

    /// 释放全部仍按住的物理键并发送释放 + `ReleaseAllModifiers` 屏障（失活/销毁兜底）。
    pub fn release_all(&mut self) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect::<Vec<_>>();
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        let deliveries = self.build_release_deliveries_with_owners(keys, owners);
        self.suppressed_until_up.clear();
        self.pseudo_altgr_ctrl_vk = None;
        deliveries
    }

    /// 处理单次物理键盘事件并返回是否抑制本地投递、远端事件与本地保留动作。
    pub fn route(
        &mut self,
        target: Option<&KeyboardCaptureTarget>,
        vk_code: u32,
        scan_code_raw: u32,
        extended: bool,
        is_key_down: bool,
        phys: HookPhysicalModifiers,
    ) -> HookKeyRoute {
        let normalized_scan = normalize_hook_scancode(scan_code_raw, extended);
        let resolved_hid =
            hid::win_scancode_to_hid(normalized_scan).or_else(|| vk_code_to_hid_usage(vk_code));
        if !is_key_down {
            if self.pseudo_altgr_ctrl_vk == Some(vk_code) {
                self.pseudo_altgr_ctrl_vk = None;
                return HookKeyRoute::suppressed();
            }
            if self.suppressed_until_up.remove(&vk_code) {
                return HookKeyRoute::suppressed();
            }
            if let Some(owned) = self.owned_down.remove(&vk_code) {
                let modifiers = release_modifier_flags(owned.modifiers, owned.hid_usage);
                return HookKeyRoute {
                    suppress_local: true,
                    deliveries: vec![HookKeyDelivery {
                        owner: owned.owner,
                        event: ReliableInputEvent::Key {
                            scancode: owned.scancode,
                            hid_usage: Some(owned.hid_usage),
                            state: KeyState::Released,
                            modifiers,
                        },
                    }],
                    local_action: None,
                    local_action_owner: None,
                };
            }
            return HookKeyRoute::default();
        }

        let Some(target) = target else {
            return HookKeyRoute::default();
        };
        if !target.enabled {
            return HookKeyRoute::default();
        }
        let Some(hid_usage) = resolved_hid else {
            return HookKeyRoute::default();
        };
        if self.suppressed_until_up.contains(&vk_code) {
            return HookKeyRoute::suppressed();
        }

        if is_modifier_hid(hid_usage) {
            if is_win_modifier(hid_usage)
                && !(target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos)
            {
                return HookKeyRoute::default();
            }
            // AltGr 驱动常在右 Alt 按下后注入伪左 Ctrl；若左 Ctrl 尚未由物理先按持有则抑制伪事件。
            if hid_usage == usage::CONTROL_LEFT
                && (phys.ralt || self.owned_has_hid(usage::ALT_RIGHT))
                && !self.owned_has_hid(usage::CONTROL_LEFT)
            {
                self.pseudo_altgr_ctrl_vk = Some(vk_code);
                return HookKeyRoute::suppressed();
            }
            if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
                if existing.owner == target.registration_id {
                    // 修饰键自动重复不得重复发送按住。
                    return HookKeyRoute::suppressed();
                }
                let mut route = self.release_single_owned(vk_code, existing);
                let mut fresh = self.synthesize_missing_modifiers(target, phys, Some(hid_usage));
                route.deliveries.append(&mut fresh.deliveries);
                route.suppress_local = true;
                self.push_modifier_press(
                    &mut route,
                    target,
                    vk_code,
                    normalized_scan,
                    hid_usage,
                    phys,
                );
                return route;
            }
            let mut route = self.synthesize_missing_modifiers(target, phys, Some(hid_usage));
            route.suppress_local = true;
            self.push_modifier_press(
                &mut route,
                target,
                vk_code,
                normalized_scan,
                hid_usage,
                phys,
            );
            return route;
        }

        if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
            if existing.owner != target.registration_id {
                return HookKeyRoute::suppressed();
            }
            let modifiers = self.effective_modifiers(phys);
            return HookKeyRoute {
                suppress_local: true,
                deliveries: vec![HookKeyDelivery {
                    owner: existing.owner,
                    event: ReliableInputEvent::Key {
                        scancode: existing.scancode,
                        hid_usage: Some(existing.hid_usage),
                        state: KeyState::Pressed,
                        modifiers,
                    },
                }],
                local_action: None,
                local_action_owner: None,
            };
        }

        let effective_phys = self.effective_modifiers_input(phys);
        let decision = classify_captured_key(target, vk_code, hid_usage, &effective_phys);
        match decision {
            HookCaptureDecision::PassThrough => HookKeyRoute::default(),
            HookCaptureDecision::Suppress => HookKeyRoute::suppressed(),
            HookCaptureDecision::Remote => {
                let mut route = self.synthesize_missing_modifiers(target, effective_phys, None);
                let flags = modifier_flags_from_phys(&effective_phys);
                self.owned_down.insert(
                    vk_code,
                    OwnedPhysicalKey {
                        owner: target.registration_id,
                        hid_usage,
                        scancode: normalized_scan,
                        modifiers: flags,
                        is_modifier: false,
                    },
                );
                route.suppress_local = true;
                route.deliveries.push(HookKeyDelivery {
                    owner: target.registration_id,
                    event: ReliableInputEvent::Key {
                        scancode: normalized_scan,
                        hid_usage: Some(hid_usage),
                        state: KeyState::Pressed,
                        modifiers: flags,
                    },
                });
                route
            }
            HookCaptureDecision::LocalAction(action) => {
                let mut route = self.release_owned_for_local_action(target.registration_id);
                self.suppressed_until_up.insert(vk_code);
                route.suppress_local = true;
                route.local_action = Some(action);
                route.local_action_owner = Some(target.registration_id);
                route
            }
        }
    }

    /// 记录捕获的修饰键按下并生成带自身修饰位的 Pressed 事件。
    fn push_modifier_press(
        &mut self,
        route: &mut HookKeyRoute,
        target: &KeyboardCaptureTarget,
        vk_code: u32,
        scancode: u32,
        hid_usage: u16,
        phys: HookPhysicalModifiers,
    ) {
        let mut flags = modifier_flags_from_phys(&phys);
        let self_bit = match hid_usage {
            usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
            usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
            usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
            usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
            _ => None,
        };
        if let Some(bit) = self_bit {
            flags = flags.with(bit);
        }
        self.owned_down.insert(
            vk_code,
            OwnedPhysicalKey {
                owner: target.registration_id,
                hid_usage,
                scancode,
                modifiers: flags,
                is_modifier: true,
            },
        );
        route.deliveries.push(HookKeyDelivery {
            owner: target.registration_id,
            event: ReliableInputEvent::Key {
                scancode,
                hid_usage: Some(hid_usage),
                state: KeyState::Pressed,
                modifiers: flags,
            },
        });
    }

    /// 补发新捕获目标启动时仍被物理按住但尚未转发过的修饰键（如切换查看器时仍按住 Ctrl）。
    fn synthesize_missing_modifiers(
        &mut self,
        target: &KeyboardCaptureTarget,
        phys: HookPhysicalModifiers,
        exclude_hid: Option<u16>,
    ) -> HookKeyRoute {
        let effective = self.effective_modifiers_input(phys);
        let mut candidates = Vec::new();
        let allow_win = target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos;
        let left_ctrl = effective.lctrl || (effective.ctrl && !effective.rctrl);
        let left_alt = effective.lalt || (effective.alt && !effective.ralt);
        let left_shift = effective.lshift || (effective.shift && !effective.rshift);
        for (present, vk, hid) in [
            (left_ctrl, 0xA2u32, usage::CONTROL_LEFT),
            (effective.rctrl, 0xA3, usage::CONTROL_RIGHT),
            (left_alt, 0xA4, usage::ALT_LEFT),
            (effective.ralt, 0xA5, usage::ALT_RIGHT),
            (left_shift, 0xA0, usage::SHIFT_LEFT),
            (effective.rshift, 0xA1, usage::SHIFT_RIGHT),
            (
                allow_win && (effective.lwin || effective.rwin),
                0x5B,
                usage::META_LEFT,
            ),
        ] {
            if !present || exclude_hid == Some(hid) {
                continue;
            }
            if self.suppressed_until_up.contains(&vk)
                || self
                    .owned_down
                    .values()
                    .any(|key| key.owner == target.registration_id && key.hid_usage == hid)
            {
                continue;
            }
            candidates.push((vk, hid));
        }
        if allow_win
            && effective.rwin
            && !effective.lwin
            && exclude_hid != Some(usage::META_RIGHT)
            && !self.suppressed_until_up.contains(&0x5C)
            && !self.owned_down.values().any(|key| {
                key.owner == target.registration_id && key.hid_usage == usage::META_RIGHT
            })
        {
            candidates.push((0x5C, usage::META_RIGHT));
        }
        let mut route = HookKeyRoute::default();
        for (vk, hid) in candidates {
            let flags = modifier_flags_from_phys(&effective);
            self.owned_down.insert(
                vk,
                OwnedPhysicalKey {
                    owner: target.registration_id,
                    hid_usage: hid,
                    scancode: 0,
                    modifiers: flags,
                    is_modifier: true,
                },
            );
            route.deliveries.push(HookKeyDelivery {
                owner: target.registration_id,
                event: ReliableInputEvent::Key {
                    scancode: 0,
                    hid_usage: Some(hid),
                    state: KeyState::Pressed,
                    modifiers: flags,
                },
            });
        }
        route
    }

    /// 本地保留快捷键触发前释放全部已拥有按键并追加 `ReleaseAllModifiers` 屏障。
    fn release_owned_for_local_action(&mut self, active_owner: u64) -> HookKeyRoute {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect();
        for (vk, _) in &keys {
            self.suppressed_until_up.insert(*vk);
        }
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        owners.insert(active_owner);
        HookKeyRoute {
            suppress_local: true,
            deliveries: self.build_release_deliveries_with_owners(keys, owners),
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 释放单个被新目标覆盖的旧归属按键。
    fn release_single_owned(&mut self, vk: u32, owned: OwnedPhysicalKey) -> HookKeyRoute {
        self.owned_down.remove(&vk);
        HookKeyRoute {
            suppress_local: true,
            deliveries: vec![HookKeyDelivery {
                owner: owned.owner,
                event: ReliableInputEvent::Key {
                    scancode: owned.scancode,
                    hid_usage: Some(owned.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(owned.modifiers, owned.hid_usage),
                },
            }],
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 将待释放按键按「非修饰键先、修饰键后」排序并补齐 ReleaseAllModifiers 屏障。
    fn build_release_deliveries(
        &self,
        keys: Vec<(u32, OwnedPhysicalKey)>,
        active_owner: Option<u64>,
    ) -> Vec<HookKeyDelivery> {
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        if let Some(owner) = active_owner {
            owners.insert(owner);
        }
        self.build_release_deliveries_with_owners(keys, owners)
    }

    fn build_release_deliveries_with_owners(
        &self,
        mut keys: Vec<(u32, OwnedPhysicalKey)>,
        owners: HashSet<u64>,
    ) -> Vec<HookKeyDelivery> {
        keys.sort_by_key(|(_, key)| (key.is_modifier, key.hid_usage));
        let mut deliveries = Vec::with_capacity(keys.len() + owners.len());
        for (_, key) in keys {
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        for owner in owners {
            deliveries.push(HookKeyDelivery {
                owner,
                event: ReliableInputEvent::ReleaseAllModifiers,
            });
        }
        deliveries
    }

    fn owned_has_hid(&self, hid_usage: u16) -> bool {
        self.owned_down
            .values()
            .any(|key| key.hid_usage == hid_usage)
    }

    /// 屏蔽异常 AltGr 伪 Ctrl 对组合键判定的干扰。
    fn effective_modifiers_input(&self, mut phys: HookPhysicalModifiers) -> HookPhysicalModifiers {
        if self.pseudo_altgr_ctrl_vk.is_some() {
            phys.ctrl = false;
            phys.lctrl = false;
            phys.rctrl = false;
        }
        phys
    }

    /// 计算当前有效修饰键位图。
    fn effective_modifiers(&self, phys: HookPhysicalModifiers) -> ModifierFlags {
        let effective = self.effective_modifiers_input(phys);
        modifier_flags_from_phys(&effective)
    }
}

/// 规范化 Windows 钩子扫描码（E0 扩展前缀、Pause 0xE1 保留）。
pub fn normalize_hook_scancode(scan_code: u32, extended: bool) -> u32 {
    let low = scan_code & 0xFF;
    if low == 0 {
        return 0;
    }
    let prefix = (scan_code >> 8) & 0xFF;
    if prefix == 0xE1 {
        return scan_code & 0xFFFF;
    }
    if extended || prefix == 0xE0 || (scan_code & 0x0100_0000) != 0 {
        0xE000 | low
    } else {
        low
    }
}

/// 依据 USB HID Usage Page 0x07 判断是否左右 8 个修饰键。
pub fn is_modifier_hid(hid_usage: u16) -> bool {
    (0xE0..=0xE7).contains(&hid_usage)
}

/// 判断 HID 是否为左右 Windows 徽标键。
pub fn is_win_modifier(hid_usage: u16) -> bool {
    matches!(hid_usage, usage::META_LEFT | usage::META_RIGHT)
}

/// 将虚拟键码兜底映射为 USB HID Usage ID（扫描码缺失或键盘布局特殊时使用）。
pub fn vk_code_to_hid_usage(vk_code: u32) -> Option<u16> {
    match vk_code {
        0x41..=0x5A => Some(0x04 + (vk_code - 0x41) as u16),
        0x31..=0x39 => Some(0x1E + (vk_code - 0x31) as u16),
        0x30 => Some(0x27),
        0x70..=0x87 => Some(0x3A + (vk_code - 0x70) as u16),
        0xA0 => Some(usage::SHIFT_LEFT),
        0xA1 => Some(usage::SHIFT_RIGHT),
        0xA2 | 0x11 => Some(usage::CONTROL_LEFT),
        0xA3 => Some(usage::CONTROL_RIGHT),
        0xA4 | 0x12 => Some(usage::ALT_LEFT),
        0xA5 => Some(usage::ALT_RIGHT),
        0x10 => Some(usage::SHIFT_LEFT),
        0x5B => Some(usage::META_LEFT),
        0x5C => Some(usage::META_RIGHT),
        0x1B => Some(usage::ESCAPE),
        0x09 => Some(usage::TAB),
        0x0D => Some(usage::ENTER),
        0x20 => Some(usage::SPACE),
        0x08 => Some(0x2A),
        0x2E => Some(0x4C),
        0x2D => Some(0x49),
        0x24 => Some(0x4A),
        0x23 => Some(0x4D),
        0x21 => Some(0x4B),
        0x22 => Some(0x4E),
        0x25 => Some(usage::ARROW_LEFT),
        0x26 => Some(usage::ARROW_UP),
        0x27 => Some(usage::ARROW_RIGHT),
        0x28 => Some(usage::ARROW_DOWN),
        0x2C => Some(0x46),
        0x13 => Some(0x48),
        0x90 => Some(0x53),
        0x91 => Some(0x47),
        0x14 => Some(0x39),
        _ => None,
    }
}

/// 有效修饰键位图（包含 Win/Meta）。
pub fn modifier_flags_from_phys(phys: &HookPhysicalModifiers) -> ModifierFlags {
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
    if phys.lwin || phys.rwin {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 释放按键事件中清除自身对应的修饰位，保证左右修饰键释放对称。
fn release_modifier_flags(mut flags: ModifierFlags, hid_usage: u16) -> ModifierFlags {
    let clear = match hid_usage {
        usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
        usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
        usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
        usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
        _ => None,
    };
    if let Some(bit) = clear {
        flags = ModifierFlags(flags.0 & !bit);
    }
    flags
}

/// 纯函数判定物理键在指定查看器模式下应透传、转发远端还是触发本地保留动作。
pub fn classify_captured_key(
    target: &KeyboardCaptureTarget,
    vk_code: u32,
    hid_usage: u16,
    phys: &HookPhysicalModifiers,
) -> HookCaptureDecision {
    let ctrl = phys.ctrl || phys.lctrl || phys.rctrl;
    let alt = phys.alt || phys.lalt || phys.ralt;
    let shift = phys.shift || phys.lshift || phys.rshift;
    let meta = phys.lwin || phys.rwin;

    match target.mode {
        KeyboardCaptureMode::Desktop => {
            if ctrl
                && alt
                && !shift
                && !meta
                && let Some(action) = InputBridge::ctrl_alt_action_for_hid(hid_usage)
            {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(action));
            }
            if !ctrl && alt && shift && !meta && hid_usage == 0x19 {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
                    LocalShortcutAction::ToggleViewOnly,
                ));
            }
            if meta {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::TAB && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x3D && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::ESCAPE && (alt || ctrl) {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x46 {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if ctrl || alt {
                return HookCaptureDecision::Remote;
            }
        }
        KeyboardCaptureMode::RemoteApp => {
            if ctrl && alt && !shift && !meta {
                match hid_usage {
                    0x10 => {
                        return HookCaptureDecision::LocalAction(HookLocalAction::ToggleAppMenu);
                    }
                    0x09 | 0x44 => {
                        return HookCaptureDecision::LocalAction(
                            HookLocalAction::ToggleAppFullscreen,
                        );
                    }
                    _ => return HookCaptureDecision::Remote,
                }
            }
            if hid_usage == 0x3D && alt && !ctrl && !meta {
                return HookCaptureDecision::LocalAction(HookLocalAction::DetachWindow);
            }
            if meta {
                return HookCaptureDecision::PassThrough;
            }
            if (hid_usage == usage::TAB || hid_usage == usage::ESCAPE) && alt {
                return HookCaptureDecision::PassThrough;
            }
            if hid_usage == 0x46 {
                return HookCaptureDecision::Remote;
            }
            if ctrl || alt {
                return HookCaptureDecision::Remote;
            }
        }
    }

    // 未修饰时仅拦截功能键，普通文本/编辑/导航键留给 GPUI 以保留中文 IME 与本地组合输入。
    if (0x70..=0x87).contains(&vk_code) {
        HookCaptureDecision::Remote
    } else {
        HookCaptureDecision::PassThrough
    }
}

/// 判断给定 HID 是否代表标准粘贴键 `V`（用于钩子捕获 `Ctrl+V` 时保留粘贴前剪贴板抢同步）。
pub const fn is_paste_key_hid(hid_usage: u16) -> bool {
    hid_usage == 0x19
}

/// 判断可靠输入事件是否为粘贴组合键按下（触发控制器 pre-paste 同步）。
pub fn is_paste_forward_event(event: &ReliableInputEvent) -> bool {
    matches!(
        event,
        ReliableInputEvent::Key {
            hid_usage: Some(hid),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if is_paste_key_hid(*hid)
            && (modifiers.contains(ModifierFlags::CTRL) || modifiers.contains(ModifierFlags::META))
    )
}
