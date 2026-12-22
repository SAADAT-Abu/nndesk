//! `400px` 右侧滑出文件传输抽屉：全程后台异步无阻塞发起上传、大文件流式进度（已传/总大小 + ETA）、
//! 增量 BLAKE3 校验状态与行内防误触取消二次确认。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, PathPromptOptions, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::TransferState;

#[path = "file_drawer_card.rs"]
mod card;
use card::render_transfer_card;

use crate::{
    bridge::TransferProgressItem,
    console::{MainConsoleView, NoticeKind},
    theme::{ThemeTokens, ui_surface::empty_state},
};

/// 渲染覆盖在标题栏下方的非破坏性文件传输右侧抽屉（宽 `400px`）。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let target_device_id = view
        .file_drawer_device_id
        .or_else(|| view.selected_device().map(|device| device.id))
        .or_else(|| view.devices.first().map(|device| device.id));
    let target_name = target_device_id
        .and_then(|id| view.devices.iter().find(|item| item.id == id))
        .map(|device| device.name.clone())
        .unwrap_or_else(|| "Current device".to_owned());

    let visible_transfers: Vec<&TransferProgressItem> = view
        .transfers
        .iter()
        .filter(|item| !view.hidden_finished_transfers.contains(&item.task.id))
        .collect();
    let has_finished = visible_transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });
    let upload_busy = view.file_upload_busy;

    let mut list = div()
        .id("file-drawer-transfer-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0));
    if visible_transfers.is_empty() {
        list = list.child(empty_state(
            theme,
            IconName::FolderOpen,
            "No file transfer tasks",
            Some(SharedString::from(
                "Click “Send files” below or drag files into the remote desktop window; large files stream with resumable transfers throughout",
            )),
        ));
    } else {
        for item in visible_transfers {
            let confirming = view.confirming_cancel_transfer == Some(item.task.id);
            list = list.child(render_transfer_card(item, confirming, theme, cx));
        }
    }

    div()
        .id("console-file-drawer-backdrop")
        .occlude()
        .absolute()
        .top(theme.metrics.titlebar_height)
        .left_0()
        .right_0()
        .bottom_0()
        .bg(theme.scrim)
        .flex()
        .justify_end()
        .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .on_click(cx.listener(|view, _, _, cx| {
            cx.stop_propagation();
            view.close_file_drawer(cx);
        }))
        .child(
            div()
                .id("console-file-drawer")
                .occlude()
                .w(theme.metrics.file_drawer_width)
                .h_full()
                .bg(theme.background)
                .border_l_1()
                .border_color(theme.border)
                .shadow_lg()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(format!("File transfer · {target_name}")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .when(has_finished, |header_actions| {
                                    header_actions.child(
                                        Button::new("file-drawer-clear-finished")
                                            .ghost()
                                            .xsmall()
                                            .label("Clear finished")
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                let bridge = Arc::clone(&view.bridge);
                                                cx.spawn(async move |this, cx| {
                                                    let res = cx
                                                        .background_executor()
                                                        .spawn(async move {
                                                            bridge
                                                                .clear_finished_transfers()
                                                                .map(|()| bridge.transfers())
                                                        })
                                                        .await;
                                                    let _ = this.update(cx, |view, cx| match res {
                                                        Ok(items) => {
                                                            view.hidden_finished_transfers.clear();
                                                            view.transfers = items;
                                                            cx.notify();
                                                        }
                                                        Err(err) => view.show_notice(
                                                            NoticeKind::Error,
                                                            err,
                                                            cx,
                                                        ),
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("file-drawer-close")
                                        .ghost()
                                        .small()
                                        .icon(IconName::X)
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.close_file_drawer(cx);
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("Separate low-priority QUIC streaming transfers with incremental BLAKE3 verification, never blocking the remote view or keyboard and mouse input."),
                )
                .child(list)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("file-drawer-send")
                                .primary()
                                .flex_1()
                                .disabled(upload_busy)
                                .icon(IconName::Upload)
                                .label(if upload_busy {
                                    "Establishing the transfer channel…"
                                } else {
                                    "Send files…"
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    if view.file_upload_busy {
                                        return;
                                    }
                                    let Some(device_id) = target_device_id else {
                                        view.show_notice(
                                            NoticeKind::Error,
                                            "Please select a target device before starting a file transfer",
                                            cx,
                                        );
                                        return;
                                    };
                                    view.file_upload_busy = true;
                                    cx.notify();
                                    let prompt = cx.prompt_for_paths(PathPromptOptions {
                                        files: true,
                                        directories: false,
                                        multiple: true,
                                        prompt: Some(SharedString::from("Choose files to send to the remote")),
                                    });
                                    cx.spawn(async move |this, cx| {
                                        let Ok(Ok(Some(paths))) = prompt.await else {
                                            let _ = this.update(cx, |view, cx| {
                                                view.file_upload_busy = false;
                                                cx.notify();
                                            });
                                            return;
                                        };
                                        let local_paths: Vec<String> = paths
                                            .into_iter()
                                            .map(|path| path.to_string_lossy().into_owned())
                                            .collect();
                                        if local_paths.is_empty() {
                                            let _ = this.update(cx, |view, cx| {
                                                view.file_upload_busy = false;
                                                cx.notify();
                                            });
                                            return;
                                        }
                                        let Ok(bridge) = this.update(cx, |view, _cx| {
                                            Arc::clone(&view.bridge)
                                        }) else {
                                            return;
                                        };
                                        let result = cx
                                            .background_executor()
                                            .spawn(async move {
                                                let added =
                                                    bridge.start_file_upload(device_id, local_paths)?;
                                                Ok::<_, String>((added.len(), bridge.transfers()))
                                            })
                                            .await;
                                        let _ = this.update(cx, |view, cx| {
                                            view.file_upload_busy = false;
                                            match result {
                                                Ok((count, transfers)) => {
                                                    view.transfers = transfers;
                                                    view.show_notice(
                                                        NoticeKind::Success,
                                                        format!("Added {count} items to the streaming file send queue"),
                                                        cx,
                                                    );
                                                }
                                                Err(err) => {
                                                    view.show_notice(NoticeKind::Error, err, cx);
                                                }
                                            }
                                        });
                                    })
                                    .detach();
                                })),
                        )
                        .child(
                            Button::new("file-drawer-collapse")
                                .label("Collapse")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_file_drawer(cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}
