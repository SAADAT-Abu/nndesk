//! 文件传输抽屉单任务卡片渲染：流式进度（已传/总大小）、吞吐率 + ETA、增量 BLAKE3 状态与行内二次取消确认。
//!
//! 拆离自 `file_drawer.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{TransferDirection, TransferState, TransportPathKind};

use crate::{
    bridge::TransferProgressItem,
    console::MainConsoleView,
    file_transfer::state::{format_bytes, format_throughput, format_transfer_eta},
    theme::{ThemeTokens, ui_surface::panel_card},
};

/// 渲染单条文件传输任务卡片：流式进度（已传/总大小）、吞吐率 + ETA、增量 BLAKE3 状态与行内二次取消确认。
pub(super) fn render_transfer_card(
    item: &TransferProgressItem,
    confirming_cancel: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let task = &item.task;
    let transfer_id = task.id;
    let effective_state = task.state;
    let ratio = task.progress_ratio().clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let remaining = task.total_bytes.saturating_sub(task.transferred_bytes);
    let speed_and_eta = if effective_state == TransferState::Paused {
        "Paused".to_owned()
    } else if effective_state == TransferState::InProgress {
        let speed = format_throughput(item.throughput_bytes_per_sec);
        if let Some(eta) = format_transfer_eta(remaining, item.throughput_bytes_per_sec) {
            format!("{speed} · {eta}")
        } else {
            speed
        }
    } else {
        format_bytes(task.total_bytes)
    };
    let size_progress = if matches!(
        effective_state,
        TransferState::InProgress | TransferState::Paused
    ) {
        format!(
            "{} / {}",
            format_bytes(task.transferred_bytes),
            format_bytes(task.total_bytes)
        )
    } else {
        format_transfer_integrity(effective_state, item.path_kind)
    };
    let dir_icon = match task.direction {
        TransferDirection::Upload => IconName::Upload,
        TransferDirection::Download => IconName::Download,
    };
    let can_cancel = matches!(
        effective_state,
        TransferState::Queued
            | TransferState::InProgress
            | TransferState::Paused
            | TransferState::Verifying
    );
    let needs_confirm = matches!(
        effective_state,
        TransferState::InProgress | TransferState::Paused | TransferState::Verifying
    ) && task.transferred_bytes > 0;
    let can_retry = matches!(
        effective_state,
        TransferState::Failed | TransferState::Cancelled
    );
    let bar_color = match effective_state {
        TransferState::Completed => theme.success,
        TransferState::Failed => theme.danger,
        TransferState::Cancelled | TransferState::Paused => theme.subtle,
        _ => theme.accent,
    };

    panel_card(theme)
        .id(SharedString::from(format!("transfer-card-{transfer_id}")))
        .p(px(12.0))
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(Icon::new(dir_icon).size(px(13.0)).text_color(theme.muted))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(task.file_name.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(format!("{pct}% · {speed_and_eta}")),
                ),
        )
        .child(
            div()
                .h(px(6.0))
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
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(theme.subtle)
                        .truncate()
                        .child(size_progress),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .when(can_cancel && !confirming_cancel, |actions| {
                            actions.child(
                                Button::new(SharedString::from(format!(
                                    "transfer-cancel-{transfer_id}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        if needs_confirm {
                                            view.confirming_cancel_transfer = Some(transfer_id);
                                            cx.notify();
                                        } else {
                                            view.cancel_transfer(transfer_id, cx);
                                        }
                                    },
                                )),
                            )
                        })
                        .when(can_cancel && confirming_cancel, |actions| {
                            actions
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "transfer-cancel-keep-{transfer_id}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Back")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_transfer = None;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "transfer-cancel-confirm-{transfer_id}"
                                    )))
                                    .danger()
                                    .xsmall()
                                    .label("Confirm cancel")
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.confirming_cancel_transfer = None;
                                        view.cancel_transfer(transfer_id, cx);
                                    })),
                                )
                        })
                        .when(can_retry, |actions| {
                            actions.child(
                                Button::new(SharedString::from(format!(
                                    "transfer-retry-{transfer_id}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::RotateCw)
                                .label("Retry")
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        view.hidden_finished_transfers.remove(&transfer_id);
                                        view.retry_transfer(transfer_id, cx);
                                    },
                                )),
                            )
                        }),
                ),
        )
        .when_some(task.error_message.clone(), |card, err| {
            card.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .into_any_element()
}

/// 组合流式增量 BLAKE3 校验阶段与传输路径的真实说明文本。
fn format_transfer_integrity(state: TransferState, path: TransportPathKind) -> String {
    let integrity = match state {
        TransferState::Queued => "Waiting for a separate QUIC bulk stream",
        TransferState::InProgress => "Streaming incremental BLAKE3 verification",
        TransferState::Paused => "Transfer paused (resumable)",
        TransferState::Verifying => "Full BLAKE3 verification of the final chunk",
        TransferState::Completed => "BLAKE3 verification passed",
        TransferState::Cancelled => "Task cancelled",
        TransferState::Failed => "Transfer failed",
    };
    let path_label = match path {
        TransportPathKind::DirectLan => "UDP P2P (LAN)",
        TransportPathKind::DirectWan => "UDP P2P (WAN)",
        TransportPathKind::Relay => "Relay (Encrypted)",
        TransportPathKind::Connecting => "Connecting",
    };
    format!("{integrity} · {path_label}")
}
