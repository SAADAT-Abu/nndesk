//! 独立双栏文件传输窗口底部 `220px`「传输列表」面板：批量控制与逐行进度、吞吐与状态操作。
//!
//! 严格使用 `ThemeTokens` 语义色令牌，支持全部暂停、全部开始、全部取消、清除完结任务与单任务操作。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{TransferDirection, TransferState};

use crate::{
    bridge::TransferProgressItem,
    file_transfer::{
        FileTransferView,
        state::{format_bytes, format_throughput, format_transfer_eta},
    },
    theme::ThemeTokens,
};

/// 渲染底部 `220px`「传输列表」区：标题与 4 枚批量按钮、表头与可滚动任务表格。
pub fn render_transfer_queue(
    view: &FileTransferView,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let total_count = view.transfers.len();
    let has_in_progress = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::InProgress);
    let has_paused = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::Paused);
    let has_active = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        )
    });
    let has_finished = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });

    let mut rows = div()
        .id("ft-transfer-queue-rows")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col();

    if view.transfers.is_empty() {
        rows = rows.child(
            div()
                .flex_1()
                .py(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("No file transfer tasks. Check files above and click “Send” to start transferring"),
        );
    } else {
        for item in &view.transfers {
            let confirming = view.confirming_cancel_transfer == Some(item.task.id);
            rows = rows.child(render_transfer_row(item, confirming, theme, cx));
        }
    }

    div()
        .id("ft-transfer-queue-panel")
        .h(px(220.0))
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(36.0))
                .flex_shrink_0()
                .px(px(14.0))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("Transfer list"),
                        )
                        .when(total_count > 0, |header| {
                            header.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(theme.hover)
                                    .text_size(px(11.0))
                                    .text_color(theme.muted)
                                    .child(format!("{total_count}")),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            Button::new("ft-queue-pause-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_in_progress)
                                .icon(IconName::Pause)
                                .label("Pause all")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.pause_all_transfers(cx);
                                })),
                        )
                        .child(
                            Button::new("ft-queue-resume-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_paused)
                                .icon(IconName::Play)
                                .label("Start all")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.resume_all_transfers(cx);
                                })),
                        )
                        .when(!view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all")
                                    .ghost()
                                    .xsmall()
                                    .disabled(!has_active)
                                    .icon(IconName::X)
                                    .label("Cancel all")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = true;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all-keep")
                                    .ghost()
                                    .xsmall()
                                    .label("Back")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ft-queue-cancel-all-confirm")
                                    .danger()
                                    .xsmall()
                                    .label("Confirm cancel all")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.cancel_all_transfers(cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("ft-queue-clear-finished")
                                .ghost()
                                .xsmall()
                                .disabled(!has_finished)
                                .icon(IconName::Trash)
                                .label("Clear finished tasks")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.clear_finished_transfers(cx);
                                })),
                        ),
                ),
        )
        .child(render_queue_table_header(theme))
        .child(rows)
        .into_any_element()
}

/// 渲染传输列表固定 6 列表头：`名称 | 状态 | 大小 | 发送路径 | 接收路径 | 操作`。
fn render_queue_table_header(theme: ThemeTokens) -> AnyElement {
    div()
        .h(px(28.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.subtle)
        .child(div().w(px(180.0)).flex_shrink_0().child("Name"))
        .child(div().w(px(196.0)).flex_shrink_0().child("Status"))
        .child(div().w(px(96.0)).flex_shrink_0().child("Size"))
        .child(div().flex_1().min_w_0().child("Source path"))
        .child(div().flex_1().min_w_0().child("Destination path"))
        .child(
            div()
                .w(px(124.0))
                .flex_shrink_0()
                .text_right()
                .child("Actions"),
        )
        .into_any_element()
}

/// 渲染单条文件传输任务表格行：方向图标、流式进度条、实时吞吐/ETA/BLAKE3 校验与行内二次取消确认。
fn render_transfer_row(
    item: &TransferProgressItem,
    confirming_cancel: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let task = &item.task;
    let transfer_id = task.id;
    let state = task.state;
    let ratio = task.progress_ratio().clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let remaining = task.total_bytes.saturating_sub(task.transferred_bytes);

    let (dir_icon, src_path, dst_path) = match task.direction {
        TransferDirection::Upload => (
            IconName::Upload,
            task.local_path.clone(),
            task.remote_path.clone(),
        ),
        TransferDirection::Download => (
            IconName::Download,
            task.remote_path.clone(),
            task.local_path.clone(),
        ),
    };

    let (status_text, bar_color, status_color) = match state {
        TransferState::Queued => ("Queued".to_owned(), theme.accent, theme.muted),
        TransferState::InProgress => {
            let speed = format_throughput(item.throughput_bytes_per_sec);
            let txt =
                if let Some(eta) = format_transfer_eta(remaining, item.throughput_bytes_per_sec) {
                    format!("{pct}% · {speed} · {eta}")
                } else {
                    format!("{pct}% · {speed}")
                };
            (txt, theme.accent, theme.accent)
        }
        TransferState::Paused => (format!("{pct}% · Paused"), theme.subtle, theme.muted),
        TransferState::Verifying => (
            "Verifying final chunk with BLAKE3".to_owned(),
            theme.accent,
            theme.accent,
        ),
        TransferState::Completed => (
            "Done · BLAKE3 ✓".to_owned(),
            theme.success,
            theme.success_text,
        ),
        TransferState::Cancelled => ("Cancelled".to_owned(), theme.subtle, theme.muted),
        TransferState::Failed => (
            task.error_message
                .as_deref()
                .map(|msg| format!("Failed · {msg}"))
                .unwrap_or_else(|| "Failed".to_owned()),
            theme.danger,
            theme.danger,
        ),
    };
    let size_label = if matches!(state, TransferState::InProgress | TransferState::Paused) {
        format!(
            "{}/{}",
            format_bytes(task.transferred_bytes),
            format_bytes(task.total_bytes)
        )
    } else {
        format_bytes(task.total_bytes)
    };
    let needs_confirm = matches!(
        state,
        TransferState::InProgress | TransferState::Paused | TransferState::Verifying
    ) && task.transferred_bytes > 0;

    let can_pause = state == TransferState::InProgress;
    let can_resume = state == TransferState::Paused;
    let can_cancel = matches!(
        state,
        TransferState::Queued
            | TransferState::InProgress
            | TransferState::Paused
            | TransferState::Verifying
    );
    let can_retry = matches!(state, TransferState::Failed | TransferState::Cancelled);

    div()
        .id(SharedString::from(format!("ft-queue-row-{transfer_id}")))
        .h(px(38.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .hover(move |style| style.bg(theme.hover))
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .child(
            div()
                .w(px(180.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(Icon::new(dir_icon).size(px(13.0)).text_color(theme.accent))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(task.file_name.clone()),
                ),
        )
        .child(
            div()
                .w(px(196.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .rounded_full()
                        .bg(theme.hover)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui_kit::relative(ratio))
                                .rounded_full()
                                .bg(bar_color),
                        ),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(status_color)
                        .truncate()
                        .child(status_text),
                ),
        )
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_color(theme.muted)
                .truncate()
                .child(size_label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(px(11.5))
                .text_color(theme.muted)
                .truncate()
                .child(src_path),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(px(11.5))
                .text_color(theme.muted)
                .truncate()
                .child(dst_path),
        )
        .child(
            div()
                .w(px(124.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(2.0))
                .when(can_pause, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-pause-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("Pause")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.pause_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_resume, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-resume-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("Resume")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.resume_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_cancel && !confirming_cancel, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-cancel-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if needs_confirm {
                                    view.confirming_cancel_transfer = Some(transfer_id);
                                    cx.notify();
                                } else {
                                    view.cancel_transfer(transfer_id, cx);
                                }
                            })),
                    )
                })
                .when(can_cancel && confirming_cancel, |actions| {
                    actions
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-keep-{transfer_id}"
                            )))
                            .ghost()
                            .xsmall()
                            .label("Back")
                            .on_click(cx.listener(
                                |view, _, _, cx| {
                                    view.confirming_cancel_transfer = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-confirm-{transfer_id}"
                            )))
                            .danger()
                            .xsmall()
                            .label("Confirm")
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    view.cancel_transfer(transfer_id, cx);
                                },
                            )),
                        )
                })
                .when(can_retry, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-retry-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("Retry")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.retry_transfer(transfer_id, cx);
                            })),
                    )
                }),
        )
        .into_any_element()
}
