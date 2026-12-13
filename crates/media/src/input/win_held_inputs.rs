//! @author kongweiguang

use super::*;

/// 键鼠使用相同的提交边界，失败时不制造虚假按下或遗失待释放项。
pub(in crate::input) fn commit<Item: Eq + std::hash::Hash>(
    held: &mut HashSet<Item>,
    item: Item,
    pressed: bool,
    result: Result<(), AppError>,
) -> Result<(), AppError> {
    result?;
    if pressed {
        held.insert(item);
    } else {
        held.remove(&item);
    }
    Ok(())
}

/// 从不可变快照构建完整批次，允许部分投递后幂等重试所有抬起事件。
pub(in crate::input) fn release(
    keys: &mut HashSet<ResolvedWinKey>,
    buttons: &mut HashSet<MouseButton>,
    send_checked: impl FnOnce(Vec<INPUT>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let plan = plan_release_all_modifiers(&keys.iter().copied().collect::<Vec<_>>());
    let mut batch = Vec::with_capacity(buttons.len() + plan.len());
    for &button in buttons.iter() {
        let (flags, data) = encode_mouse_button_flags(button, false);
        batch.push(build_mouse_input(0, 0, data, flags));
    }
    batch.extend(plan.into_iter().map(win_key_action_to_input));
    send_checked(batch)?;
    keys.clear();
    buttons.clear();
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/held_inputs.rs"]
mod tests;
