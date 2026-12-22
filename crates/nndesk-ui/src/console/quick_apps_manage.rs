//! 管理页只依赖当前设备的已保存条目，离线也能调整顺序。@author kongweiguang

use gpui_kit::{
    AnyElement, Context, Window,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
};
use nndesk_domain::DeviceId;

use super::{
    MainConsoleView,
    quick_apps::mode_label,
    quick_apps_picker::{feedback, frame},
};
use crate::theme::ThemeTokens;
use uuid::Uuid;

#[derive(Clone)]
pub(super) enum Edit {
    Remove(Uuid),
    Reorder(Vec<Uuid>),
}

impl MainConsoleView {
    /// 重试保留原行号和顺序，由事务校验并发变化，不能按旧索引误删新条目。
    fn manage_edit(&mut self, id: DeviceId, edit: Edit, cx: &mut Context<Self>) {
        let mode = self.picker.mode;
        self.picker.last_edit = Some(edit.clone());
        self.edit_apps(
            move |bridge| match edit {
                Edit::Remove(row) => bridge.remove_quick_app(id, row),
                Edit::Reorder(rows) => bridge.reorder_quick_apps(id, mode, rows),
            },
            cx,
        );
    }
}

/// 仅提交目标页的完整行号排列，事务返回前禁用重复操作，冲突不乐观覆盖。
pub(super) fn render(
    view: &MainConsoleView,
    id: DeviceId,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mode = view.picker.mode;
    let busy = view.picker.saving;
    let apps: Vec<_> = view
        .devices
        .iter()
        .filter(|device| device.id == id)
        .flat_map(|device| device.quick_apps_for_mode(mode))
        .collect();
    let mut list = div()
        .id("manage-apps")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col();
    if apps.is_empty() {
        list = list
            .items_center()
            .justify_center()
            .text_size(theme.text_sm)
            .text_color(theme.muted)
            .child("No apps added yet");
    }
    for (index, app) in apps.iter().enumerate() {
        let app_id = app.id;
        let mut row = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(theme.metrics.icon_size * 3.25)
            .gap(theme.metrics.gap_sm)
            .rounded(theme.radius_ctrl)
            .hover(move |style| style.bg(theme.hover))
            .child(view.app_icons.slot(
                id,
                &app.executable_path,
                &app.name,
                app.icon_key.as_deref(),
                theme.metrics.main_padding_y,
                theme,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text_body)
                    .child(app.name.clone()),
            );
        for (delta, icon, label) in [
            (-1, IconName::ArrowUp, "Move up"),
            (1, IconName::ArrowDown, "Move down"),
        ] {
            let target = index
                .checked_add_signed(delta)
                .filter(|&next| next < apps.len());
            let mut order = apps.iter().map(|item| item.id).collect::<Vec<_>>();
            if let Some(next) = target {
                order.swap(index, next);
            }
            row = row.child(
                Button::new((label, index))
                    .ghost()
                    .small()
                    .icon(icon)
                    .tooltip(label)
                    .disabled(target.is_none() || busy)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.manage_edit(id, Edit::Reorder(order.clone()), cx);
                    })),
            );
        }
        list = list.child(
            row.child(
                Button::new(("app-remove", index))
                    .ghost()
                    .small()
                    .icon(IconName::Trash)
                    .tooltip("Remove")
                    .disabled(busy)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.manage_edit(id, Edit::Remove(app_id), cx)
                    })),
            ),
        );
    }
    frame(
        format!("Manage apps · {}", mode_label(mode)),
        apps.is_empty(),
        theme,
        window,
        cx,
    )
    .child(list)
    .child(feedback(view, theme))
    .child(
        div()
            .flex_shrink_0()
            .flex()
            .justify_end()
            .pt(theme.metrics.gap)
            .border_t_1()
            .border_color(theme.border)
            .gap(theme.metrics.gap)
            .when(view.picker.save_error.is_some(), |footer| {
                footer.child(
                    Button::new("manage-retry")
                        .outline()
                        .small()
                        .label("Retry")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if let Some(edit) = view.picker.last_edit.clone() {
                                view.manage_edit(id, edit, cx);
                            }
                        })),
                )
            })
            .child(
                Button::new("manage-done")
                    .primary()
                    .small()
                    .label("Done")
                    .disabled(busy)
                    .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
            ),
    )
    .child(div().absolute().track_focus(&view.app_modal_end))
    .into_any_element()
}
