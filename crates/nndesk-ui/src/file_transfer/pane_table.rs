//! 双栏文件浏览器表格表头与可滚动条目列表：全选复选框、单击选中、双击进入目录/盘符与语义图标匹配。
//!
//! 拆分自 `pane.rs` 以保持单文件结构精炼清晰。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{RemoteFsEntry, RemoteFsEntryKind},
    file_transfer::{
        FileTransferView,
        state::{
            FilePaneSide, FilePaneState, format_entry_kind, format_entry_size, format_modified_time,
        },
    },
    theme::{ThemeTokens, ui_surface::empty_state},
};

/// 渲染文件表格固定表头：`[✓] 全选 | 名称 | 修改日期 | 类型 | 大小`。
pub(super) fn render_table_header(
    side: FilePaneSide,
    pane: &FilePaneState,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let has_selectable = pane.selectable_count() > 0;
    let all_checked = pane.all_selected();

    div()
        .h(px(30.0))
        .flex_shrink_0()
        .px(px(10.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.subtle)
        .child(
            div()
                .w(px(22.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .when(has_selectable, |box_el| {
                    box_el.child(
                        Checkbox::new(SharedString::from(format!("ft-{prefix}-select-all")))
                            .checked(all_checked)
                            .on_click(cx.listener(move |view, _checked: &bool, _, cx| {
                                view.toggle_select_all(side, cx);
                            })),
                    )
                }),
        )
        .child(div().flex_1().min_w_0().child("Name"))
        .child(div().w(px(96.0)).flex_shrink_0().child("Date modified"))
        .child(div().w(px(56.0)).flex_shrink_0().child("Type"))
        .child(div().w(px(62.0)).flex_shrink_0().text_right().child("Size"))
        .into_any_element()
}

/// 渲染可滚动文件条目列表（支持勾选、单击选中、双击进入盘符/目录、无闪动加载条与一键重试/回退错误态）。
pub(super) fn render_file_rows(
    side: FilePaneSide,
    pane: &FilePaneState,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let mut list = div()
        .id(SharedString::from(format!("ft-{prefix}-file-list")))
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col();

    if pane.loading && pane.entries.is_empty() {
        let loading_title = if side == FilePaneSide::Remote && pane.is_at_root() {
            "Connecting to the remote device…"
        } else {
            "Reading directory…"
        };
        return list
            .child(empty_state(theme, IconName::RefreshCw, loading_title, None))
            .into_any_element();
    }

    if let Some(err) = &pane.error {
        let has_current_dir = !pane.current_path.is_empty();
        return list
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.0))
                    .pb(px(16.0))
                    .child(empty_state(
                        theme,
                        IconName::TriangleAlert,
                        "Failed to read the directory",
                        Some(SharedString::from(err.clone())),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new(SharedString::from(format!("ft-{prefix}-error-retry")))
                                    .primary()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .label("Reconnect / retry")
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.refresh_pane(side, cx);
                                    })),
                            )
                            .when(has_current_dir, |row| {
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "ft-{prefix}-error-back-current"
                                    )))
                                    .small()
                                    .label("Back to current directory")
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.clear_pane_error(side, cx);
                                    })),
                                )
                            }),
                    ),
            )
            .into_any_element();
    }

    if pane.entries.is_empty() {
        let hint = if pane.is_at_root() {
            "No disks or shortcut directories available. Click refresh in the toolbar to retry"
        } else {
            "This directory is empty. Create a folder above or send files here from the other side"
        };
        return list
            .child(empty_state(
                theme,
                IconName::FolderOpen,
                "No content",
                Some(SharedString::from(hint)),
            ))
            .into_any_element();
    }

    if pane.loading {
        list = list.child(div().h(px(2.0)).w_full().flex_shrink_0().bg(theme.accent));
    }

    for entry in &pane.entries {
        let path = entry.path.clone();
        let path_for_check = path.clone();
        let path_for_click = path.clone();
        let kind = entry.kind;
        let selected = pane.selected_paths.contains(&path);
        let selectable = kind != RemoteFsEntryKind::Drive;
        let icon = icon_for_fs_entry(entry);
        let icon_color = match kind {
            RemoteFsEntryKind::Drive | RemoteFsEntryKind::Directory => theme.accent,
            RemoteFsEntryKind::File => theme.muted,
        };

        list =
            list.child(
                div()
                    .id(SharedString::from(format!("ft-{prefix}-row-{path}")))
                    .h(px(32.0))
                    .flex_shrink_0()
                    .px(px(10.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .when(selected, |row| row.bg(theme.selected))
                    .hover(move |style| {
                        style.bg(if selected {
                            theme.selected
                        } else {
                            theme.hover
                        })
                    })
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(theme.text_xs)
                    .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
                        if event.click_count() >= 2
                            && matches!(
                                kind,
                                RemoteFsEntryKind::Drive | RemoteFsEntryKind::Directory
                            )
                        {
                            view.navigate_to(side, path_for_click.clone(), true, cx);
                        } else if selectable {
                            view.select_single_entry(side, &path_for_click, cx);
                        }
                    }))
                    .child(
                        div()
                            .w(px(22.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .when(selectable, |box_el| {
                                box_el.child(
                                    Checkbox::new(SharedString::from(format!(
                                        "ft-{prefix}-chk-{path}"
                                    )))
                                    .checked(selected)
                                    .on_click(cx.listener(move |view, _checked: &bool, _, cx| {
                                        view.toggle_entry_selection(side, &path_for_check, cx);
                                    })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(Icon::new(icon).size(px(14.0)).text_color(icon_color))
                            .child(
                                div()
                                    .truncate()
                                    .text_color(theme.foreground)
                                    .child(entry.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .text_color(theme.muted)
                            .truncate()
                            .child(format_modified_time(entry.modified_unix_secs)),
                    )
                    .child(
                        div()
                            .w(px(56.0))
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(theme.subtle)
                            .truncate()
                            .child(format_entry_kind(entry)),
                    )
                    .child(
                        div()
                            .w(px(62.0))
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .text_color(theme.muted)
                            .text_right()
                            .truncate()
                            .child(format_entry_size(entry)),
                    ),
            );
    }

    list.into_any_element()
}

/// 根据文件条目类型挑选对应的 Lucide 语义图标（磁盘 / 文件夹 / 文档或通用文件）。
pub(super) fn icon_for_fs_entry(entry: &RemoteFsEntry) -> IconName {
    match entry.kind {
        RemoteFsEntryKind::Drive => IconName::HardDrive,
        RemoteFsEntryKind::Directory => IconName::Folder,
        RemoteFsEntryKind::File => {
            let lower = entry.name.to_ascii_lowercase();
            if lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".webp")
                || lower.ends_with(".svg")
            {
                IconName::Image
            } else if lower.ends_with(".mp4") || lower.ends_with(".mkv") || lower.ends_with(".mov")
            {
                IconName::Film
            } else if lower.ends_with(".mp3") || lower.ends_with(".wav") || lower.ends_with(".flac")
            {
                IconName::Music
            } else if lower.ends_with(".txt")
                || lower.ends_with(".md")
                || lower.ends_with(".json")
                || lower.ends_with(".toml")
                || lower.ends_with(".log")
            {
                IconName::FileText
            } else {
                IconName::File
            }
        }
    }
}
