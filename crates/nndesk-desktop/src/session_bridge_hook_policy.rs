//! 远控会话桥接的钩子修饰键映射策略快照：把 `ModifierMappingPolicy` 编码进单字节原子，
//! 供 Win32 低级键盘钩子线程零锁零分配读取，并与 GPUI `InputBridge::modifier_policy` 共用同一份真值。
//!
//! 设计原因：`hook_sender` 运行在系统低级钩子线程，任何互斥锁（`LiveViewerSession::snapshot()` 的
//! 整份快照克隆、`mac_key_mapping()` 的偏好闭包）都可能被 GPUI 主线程短暂持有，拖慢甚至阻塞系统输入；
//! 但策略又必须在钩子内生效，否则 Windows 主控访问 macOS 时 `Ctrl↔Command` 会被绕过。
//! 因此由 GPUI 侧在每次快照同步时写入快照，钩子线程只做一次 `AtomicU8::load`。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicU8, Ordering};

use nndesk_application::{MacKeyMapping, MacModifierTarget, ModifierMappingPolicy};
use nndesk_domain::DeviceOs;
use nndesk_ui::current_local_os;

use crate::viewer_session::LiveViewerSession;

/// 策略方向编码（占单字节高 2 位）：`Identity` / Win-Linux→macOS / macOS→Win-Linux。
const POLICY_DIRECTION_IDENTITY: u8 = 0;
/// 策略方向编码：本机 Win/Linux 修饰键映射为 macOS 语义。
const POLICY_DIRECTION_TO_MACOS: u8 = 1;
/// 策略方向编码：本机 macOS 修饰键映射为 Win/Linux 语义。
const POLICY_DIRECTION_FROM_MACOS: u8 = 2;

/// 单字节策略快照中三键映射占用的低位掩码（Win / Alt / Ctrl 各 2 位，共 6 位）。
const MAC_MAPPING_BITS: u8 = 0b0011_1111;

/// `MacModifierTarget` 的 2 位编码：三种取值全部保留，保证快照无损往返。
const fn mac_target_code(target: MacModifierTarget) -> u8 {
    match target {
        MacModifierTarget::Command => 0,
        MacModifierTarget::Option => 1,
        MacModifierTarget::Control => 2,
    }
}

/// 2 位编码还原为 `MacModifierTarget`：越界位型统一回退 `Command`，保证钩子线程永不 panic。
const fn mac_target_from_code(code: u8) -> MacModifierTarget {
    match code {
        1 => MacModifierTarget::Option,
        2 => MacModifierTarget::Control,
        _ => MacModifierTarget::Command,
    }
}

/// 把三键映射压进低 6 位，顺序固定为 `win_key | alt_key << 2 | ctrl_key << 4`。
const fn encode_mac_key_mapping(mapping: MacKeyMapping) -> u8 {
    mac_target_code(mapping.win_key)
        | (mac_target_code(mapping.alt_key) << 2)
        | (mac_target_code(mapping.ctrl_key) << 4)
}

/// 从低 6 位还原三键映射，与 `encode_mac_key_mapping` 严格互逆。
const fn decode_mac_key_mapping(bits: u8) -> MacKeyMapping {
    MacKeyMapping {
        win_key: mac_target_from_code(bits & 0b11),
        alt_key: mac_target_from_code((bits >> 2) & 0b11),
        ctrl_key: mac_target_from_code((bits >> 4) & 0b11),
    }
}

/// 把 `ModifierMappingPolicy` 压进单字节：高 2 位方向、低 6 位三键映射，覆盖全部 55 种取值。
const fn encode_modifier_policy(policy: ModifierMappingPolicy) -> u8 {
    match policy {
        ModifierMappingPolicy::Identity => POLICY_DIRECTION_IDENTITY,
        ModifierMappingPolicy::ToMacOs(mapping) => {
            (POLICY_DIRECTION_TO_MACOS << 6) | encode_mac_key_mapping(mapping)
        }
        ModifierMappingPolicy::FromMacOs(mapping) => {
            (POLICY_DIRECTION_FROM_MACOS << 6) | encode_mac_key_mapping(mapping)
        }
    }
}

/// 从单字节还原策略；未知方向位型回退 `Identity`（同构平台透传），避免坏字节放大成错误映射。
const fn decode_modifier_policy(code: u8) -> ModifierMappingPolicy {
    let mapping = decode_mac_key_mapping(code & MAC_MAPPING_BITS);
    match code >> 6 {
        POLICY_DIRECTION_TO_MACOS => ModifierMappingPolicy::ToMacOs(mapping),
        POLICY_DIRECTION_FROM_MACOS => ModifierMappingPolicy::FromMacOs(mapping),
        _ => ModifierMappingPolicy::Identity,
    }
}

/// 从会话当前快照与偏好推导钩子捕获路径的修饰键映射策略。
///
/// 设计原因：必须与 GPUI `InputBridge::modifier_policy` 使用同一 `local_os` 探测、同一
/// `remote_os` 缺省语义（`Unknown`）与同一 `for_os_pair` 推导，否则画布输入与钩子捕获会给出
/// 不一致的 `Ctrl↔Command` 语义。仅在建桥（GPUI 线程）与快照同步时调用，钩子线程不触碰。
pub fn session_modifier_policy(session: &LiveViewerSession) -> ModifierMappingPolicy {
    ModifierMappingPolicy::for_os_pair(
        current_local_os(),
        session.snapshot().remote_os.unwrap_or(DeviceOs::Unknown),
        session.mac_key_mapping(),
    )
}

/// 钩子线程专用的修饰键映射策略快照：单字节原子读写，读取路径零锁零分配。
#[derive(Debug)]
pub struct HookModifierPolicySnapshot {
    encoded: AtomicU8,
}

impl HookModifierPolicySnapshot {
    /// 以初始策略构造快照（建桥时由会话快照与偏好推导，保证 UI 首次快照同步前也不会绕开映射）。
    pub fn new(policy: ModifierMappingPolicy) -> Self {
        Self {
            encoded: AtomicU8::new(encode_modifier_policy(policy)),
        }
    }

    /// 覆盖当前策略快照：由 GPUI 主线程在每次快照同步时写入，钩子线程只读。
    pub fn store(&self, policy: ModifierMappingPolicy) {
        self.encoded
            .store(encode_modifier_policy(policy), Ordering::Release);
    }

    /// 无锁读取当前策略快照；未知编码回退 `Identity` 透传，绝不 panic 或阻塞钩子线程。
    pub fn load(&self) -> ModifierMappingPolicy {
        decode_modifier_policy(self.encoded.load(Ordering::Acquire))
    }
}
