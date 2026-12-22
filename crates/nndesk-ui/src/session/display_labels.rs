//! 远程会话显示器页签与控制中心标题纯函数格式化：消费 EDID `model_name`、Win32 设备名清洗、
//! 独占虚拟屏与多槽位扩展虚拟屏统一序号命名。
//!
//! @author kongweiguang

use std::collections::HashMap;

use nndesk_application::DisplayDescriptor;

use crate::session::ack_tracker::SystemControlAckTracker;

/// 单块显示器的统一命名解析结果（顶栏页签、显示器选择器与控制中心屏幕列表共享同一真值）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedDisplayLabel {
    pub display_id: u16,
    pub title: String,
    pub is_virtual: bool,
    pub is_exclusive_virtual: bool,
    pub physical_ordinal: Option<usize>,
    pub virtual_ordinal: Option<usize>,
}

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
pub fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor::default()]
}

/// 保留按物理屏数量判断的公开契约，兼容旧宿主未命名的独占屏。
pub fn is_exclusive_virtual_display(display: &DisplayDescriptor, physical_count: usize) -> bool {
    display.is_virtual
        && (physical_count == 0
            || display.name.contains("独占虚拟屏")
            || display.name.contains("超级屏")
            || {
                let lower = display.name.to_ascii_lowercase();
                lower.contains("dedicated virtual display") || lower.contains("super display")
            })
}

/// 有完整拓扑时，无头多屏不能共用单屏的独占推断，否则关闭副屏会还原整套显示器。
pub(in crate::session) fn is_exclusive_in_topology(
    display: &DisplayDescriptor,
    displays: &[DisplayDescriptor],
) -> bool {
    let physical_count = displays.iter().filter(|item| !item.is_virtual).count();
    (physical_count > 0 || displays.len() == 1)
        && is_exclusive_virtual_display(display, physical_count)
}

/// 顶栏和控制中心共享同一拓扑判定，避免同一屏幕在不同入口显示不同名称或执行不同关闭动作。
pub fn resolve_display_labels(displays: &[DisplayDescriptor]) -> Vec<ResolvedDisplayLabel> {
    let mut physical_ordinal = 0usize;
    let mut virtual_ordinal = 0usize;

    displays
        .iter()
        .map(|display| {
            let (phys_ord, virt_ord, list_index) = if display.is_virtual {
                virtual_ordinal += 1;
                (None, Some(virtual_ordinal), 0)
            } else {
                let idx = physical_ordinal;
                physical_ordinal += 1;
                (Some(idx + 1), None, idx)
            };
            let is_exclusive = is_exclusive_in_topology(display, displays);
            let title =
                format_display_tab_title(display, list_index, virt_ord.unwrap_or(0), is_exclusive);
            ResolvedDisplayLabel {
                display_id: display.id,
                title,
                is_virtual: display.is_virtual,
                is_exclusive_virtual: is_exclusive,
                physical_ordinal: phys_ord,
                virtual_ordinal: virt_ord,
            }
        })
        .collect()
}

/// 按多屏上下文生成页签标题：
/// - 独占虚拟屏：`独占虚拟屏`
/// - 扩展虚拟屏：`虚拟屏 1`、`虚拟屏 2`…
/// - 物理屏：含 EDID 型号时展示 `显示屏 1 (Q27G2G3R4B)`，无型号时展示 `显示屏 1`。
pub fn format_display_tab_title(
    display: &DisplayDescriptor,
    list_index: usize,
    virtual_ordinal: usize,
    is_exclusive_virtual: bool,
) -> String {
    if is_exclusive_virtual {
        return "Dedicated virtual display".to_owned();
    }
    if display.is_virtual {
        return format!("Virtual display {}", virtual_ordinal.max(1));
    }
    let base = display_tab_label(display);
    if base.starts_with("Display ") || base.starts_with("显示屏 ") {
        return base;
    }
    let num = list_index.saturating_add(1);
    format!("Display {num} ({base})")
}

/// 格式化单块显示器友好标签：虚拟屏默认返回 `独占虚拟屏`，Win32 内核路径 `\\.\DISPLAY<N>` 及通用占位名
/// （`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`）统一归一化为 `显示屏 <N>`，
/// 若协议上报真实 EDID `model_name` 或名称尾部附带型号则拼接为 `显示屏 <N> (<型号>)`。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        let name = display.name.trim();
        if let Some(rest) = name
            .strip_prefix("虚拟屏")
            .or_else(|| name.strip_prefix("Virtual display"))
        {
            let suffix = rest.trim();
            if !suffix.is_empty() {
                return format!("Virtual display {suffix}");
            }
        }
        return "Dedicated virtual display".to_owned();
    }
    let edid_model = display
        .model_name
        .as_deref()
        .and_then(extract_clean_model_suffix);
    let trimmed = display.name.trim();
    if let Some((num, tail)) = parse_generic_display_name(trimmed, display.id) {
        if let Some(model) = edid_model.or_else(|| extract_clean_model_suffix(tail)) {
            return format!("Display {num} ({model})");
        }
        return format!("Display {num}");
    }
    edid_model.unwrap_or(trimmed).to_owned()
}

/// 识别空白、Win32 设备路径及中英文通用占位显示器名（`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`），
/// 提取展示序号与可能附带在名称尾部的型号后缀。
fn parse_generic_display_name(trimmed: &str, fallback_id: u16) -> Option<(String, &str)> {
    let fallback_num = || fallback_id.saturating_add(1).to_string();
    if trimmed.is_empty() || is_generic_pnp_placeholder(trimmed) {
        return Some((fallback_num(), ""));
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix_len) = lower
        .strip_prefix(r"\\.\display")
        .map(|r| trimmed.len() - r.len())
        .or_else(|| {
            lower
                .strip_prefix(r"\\?\display")
                .map(|r| trimmed.len() - r.len())
        })
    {
        let after = trimmed[prefix_len..].trim_start();
        let digits: String = after.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        let num = if digits.is_empty() {
            fallback_num()
        } else {
            digits.clone()
        };
        let tail = after[digits.len()..].trim();
        let clean_tail = if tail.starts_with('\\') { "" } else { tail };
        return Some((num, clean_tail));
    }

    if let Some(rest) = trimmed
        .strip_prefix("显示器")
        .or_else(|| trimmed.strip_prefix("显示屏"))
    {
        return parse_placeholder_ordinal_and_tail(rest, fallback_id);
    }

    for ascii_prefix in ["display", "monitor"] {
        if trimmed.len() >= ascii_prefix.len()
            && trimmed.is_char_boundary(ascii_prefix.len())
            && trimmed[..ascii_prefix.len()].eq_ignore_ascii_case(ascii_prefix)
        {
            return parse_placeholder_ordinal_and_tail(&trimmed[ascii_prefix.len()..], fallback_id);
        }
    }

    None
}

/// 解析通用前缀之后的序号与括号后缀；若紧跟普通字母词根（如 `DisplayPort-1`）则判定为非占位名。
fn parse_placeholder_ordinal_and_tail(rest: &str, fallback_id: u16) -> Option<(String, &str)> {
    if !rest.is_empty()
        && !rest.starts_with(|c: char| {
            c.is_whitespace() || c.is_ascii_digit() || matches!(c, '#' | '-' | '_' | '(' | '（')
        })
    {
        return None;
    }
    let after_sep =
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '-' | '_'));
    let digits: String = after_sep
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let tail = after_sep[digits.len()..].trim();
    if !tail.is_empty() && !tail.starts_with(['(', '（', '-', '·', ':']) {
        return None;
    }
    let num = if digits.is_empty() {
        fallback_id.saturating_add(1).to_string()
    } else {
        digits
    };
    Some((num, tail))
}

/// 判断字符串是否为操作系统通用即插即用监视器占位词。
fn is_generic_pnp_placeholder(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("generic pnp monitor")
        || raw.eq_ignore_ascii_case("generic non-pnp monitor")
        || raw.eq_ignore_ascii_case("default monitor")
        || raw == "通用即插即用监视器"
        || raw == "通用非即插即用监视器"
}

/// 从 EDID 字段或设备名尾部提取干净的真实显示器型号（剔除空括号、通用 PnP 与纯序号占位词）。
fn extract_clean_model_suffix(raw: &str) -> Option<&str> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['-', '·', ':'])
        .trim()
        .trim_start_matches(['(', '（'])
        .trim_end_matches([')', '）'])
        .trim();
    if trimmed.is_empty()
        || is_generic_pnp_placeholder(trimmed)
        || parse_generic_display_name(trimmed, 0).is_some_and(|(_, tail)| tail.is_empty())
    {
        None
    } else {
        Some(trimmed)
    }
}

/// 从扩展虚拟屏友好名中解析 0-based 槽位编号（如 `虚拟屏 2` / `Virtual 2` → `Some(1)`）。
fn parse_virtual_slot_from_name(name: &str) -> Option<u8> {
    let trimmed = name.trim();
    let suffix = trimmed
        .strip_prefix("虚拟屏")
        .or_else(|| {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("virtual") {
                Some(&trimmed["virtual".len()..])
            } else {
                None
            }
        })?
        .trim_start_matches(|c: char| !c.is_ascii_digit());
    let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
    let one_based = digits.parse::<usize>().ok()?;
    one_based.checked_sub(1).and_then(|s| u8::try_from(s).ok())
}

/// 从 `0..max_virtual_displays` 中查找最小未使用扩展虚拟屏槽位，
/// 彻底根治销毁槽位 0 后再新建虚拟屏撞上既有槽位 1 的碰撞 Bug。
pub fn find_next_available_virtual_slot(
    displays: &[DisplayDescriptor],
    tracked_slots: &[u8],
    max_virtual_displays: usize,
) -> Option<u8> {
    let active_virtual_count = displays.iter().filter(|d| d.is_virtual).count();
    if active_virtual_count >= max_virtual_displays {
        return None;
    }
    let mut used = vec![false; max_virtual_displays];
    for &slot in tracked_slots {
        if let Some(occupied) = used.get_mut(usize::from(slot)) {
            *occupied = true;
        }
    }
    for disp in displays.iter().filter(|d| d.is_virtual) {
        if let Some(slot) = parse_virtual_slot_from_name(&disp.name)
            && let Some(occupied) = used.get_mut(usize::from(slot))
        {
            *occupied = true;
        }
    }
    used.iter()
        .position(|&occupied| !occupied)
        .and_then(|idx| u8::try_from(idx).ok())
}

/// 保留只持有槽位号的旧调用方契约。缺少创建前快照时只接受唯一未登记屏，避免按枚举顺序猜测。
pub fn reconcile_virtual_display_slots(
    displays: &[DisplayDescriptor],
    virtual_display_slots: &mut HashMap<u16, u8>,
    pending_attach_virtual_slot: &mut Option<u8>,
) {
    virtual_display_slots.retain(|id, _| {
        displays
            .iter()
            .any(|display| display.is_virtual && display.id == *id)
    });
    let Some(slot) = *pending_attach_virtual_slot else {
        return;
    };
    let mut candidates = displays
        .iter()
        .filter(|display| display.is_virtual && !virtual_display_slots.contains_key(&display.id));
    if let (Some(display), None) = (candidates.next(), candidates.next()) {
        virtual_display_slots.insert(display.id, slot);
        *pending_attach_virtual_slot = None;
    }
}

/// 还原期间冻结映射，挂载期间使用连续的设备身份记录抵御短暂缺屏，普通热插拔按前后快照回收槽位。
pub(in crate::session) fn reconcile_snapshot_slots(
    previous: &[DisplayDescriptor],
    displays: &[DisplayDescriptor],
    slots: &mut HashMap<u16, u8>,
    tracker: &mut SystemControlAckTracker,
) -> bool {
    if tracker.pending_restore_displays.is_some() || previous == displays {
        return false;
    }
    if tracker.pending_attach.is_some() {
        return reconcile_session_slots(displays, slots, tracker);
    }
    if !slots.is_empty() {
        let mut remapped = HashMap::new();
        for display in displays.iter().filter(|display| display.is_virtual) {
            let name = display.name.trim();
            if let Some(old_id) = existing_display_id(previous, display.id, name)
                && let Some(slot) = slots.get(&old_id)
                && existing_display_id(displays, old_id, name) == Some(display.id)
            {
                remapped.insert(display.id, *slot);
            }
        }
        *slots = remapped;
    }
    false
}

/// 先核对创建前的全部设备，缺屏或身份冲突时保留上次完整映射。旧槽位随设备换号，
/// 无需等待新建回执，只有新增槽位须同时满足回执成功、候选唯一两个条件。
pub(in crate::session) fn reconcile_session_slots(
    displays: &[DisplayDescriptor],
    slots: &mut HashMap<u16, u8>,
    tracker: &mut SystemControlAckTracker,
) -> bool {
    let Some(attach) = &mut tracker.pending_attach else {
        return false;
    };
    let mut candidates = Vec::new();
    for display in displays.iter().filter(|display| display.is_virtual) {
        if candidates.contains(&display.id) {
            return false;
        }
        candidates.push(display.id);
    }
    let mut matched = Vec::with_capacity(attach.existing.len());
    for (id, name) in &attach.existing {
        let Some(previous) = existing_display_id(displays, *id, name) else {
            return false;
        };
        let Some(index) = candidates
            .iter()
            .position(|candidate| *candidate == previous)
        else {
            return false;
        };
        matched.push(candidates.swap_remove(index));
    }
    let mut remapped = HashMap::new();
    for ((id, _), current_id) in attach.existing.iter_mut().zip(matched) {
        if let Some(slot) = slots.get(id) {
            remapped.insert(current_id, *slot);
        }
        *id = current_id;
    }
    *slots = remapped;
    if !attach.accepted {
        return false;
    }
    let [new_id] = candidates.as_slice() else {
        return false;
    };
    slots.insert(*new_id, attach.slot);
    tracker.clear_virtual_display();
    true
}

/// DXGI 编号可能被新屏复用，优先认设备名。无名屏仅在名称仍为空且编号一致时降级匹配。
fn existing_display_id(displays: &[DisplayDescriptor], id: u16, name: &str) -> Option<u16> {
    let mut matches = displays
        .iter()
        .filter(|display| display.is_virtual && display.name.trim().eq_ignore_ascii_case(name));
    if !name.is_empty() {
        let mut named = matches.clone();
        if let (Some(display), None) = (named.next(), named.next()) {
            return Some(display.id);
        }
    }
    matches.any(|display| display.id == id).then_some(id)
}
