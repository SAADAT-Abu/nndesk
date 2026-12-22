//! 远端剪贴板显式文件供给（`RemoteFilesOffered`）顶缘轻量胶囊锚点（拆离自 `overlays.rs`）。
//!
//! 根因治本（#86 P0-5）：
//! - 彻底废除「画布内任意左键拖向 8px 边缘即劫持远端鼠标触发模态 `DoDragDrop` / 静默下载」的反人类交互；
//! - 仅在收到 `RemoteFilesOffered` 且未被新图文剪贴板覆盖或用户收起时，于会话顶缘展示克制胶囊锚点：
//!   - Windows 提供 `[按住拖出]`（独立 STA 线程非阻塞启动原生 `DoDragDrop`，0ms 返回永不卡死 GPUI 主线程）与 `[保存至下载]`；
//!   - macOS / Linux 提供显式 `[保存至下载]`（用户主动点击后后台流式落盘并给出明确 Toast，绝不碰边静默下载）。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceOs;

use crate::{
    bridge::OfferedRemoteFilesSummary,
    session::{RemoteSessionView, input_bridge::current_local_os},
    theme::ThemeTokens,
};

impl RemoteSessionView {
    /// 读取当前应展示在会话顶缘的远端剪贴板文件供给摘要：
    /// 关闭双向剪贴板或用户已手动收起同一 `offer_id` 时立即隐藏，杜绝残留过时文件胶囊。
    pub(crate) fn visible_offered_files_summary(&self) -> Option<OfferedRemoteFilesSummary> {
        if !self.snapshot.profile.clipboard_sync {
            return None;
        }
        let summary = self.bridge.offered_remote_files_summary()?;
        if summary.file_count == 0 || self.dismissed_file_offer_id == Some(summary.offer_id) {
            return None;
        }
        Some(summary)
    }

    /// 在后台线程池显式流式保存当前远端剪贴板供给文件至本机下载目录，完成后展示明确 Toast。
    pub(crate) fn trigger_save_offered_remote_files(
        &mut self,
        offer_id: u64,
        cx: &mut Context<Self>,
    ) {
        if self.saving_offered_files {
            return;
        }
        self.saving_offered_files = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.save_offered_remote_files() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.saving_offered_files = false;
                match result {
                    Ok(note) => {
                        view.dismissed_file_offer_id = Some(offer_id);
                        view.show_banner_note(note, cx);
                    }
                    Err(err) => view.show_error_banner(err, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// 格式化字节数为人类可读文本（如 `1.2 KB` / `14.5 MB`）。
fn format_offered_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 按本机操作系统格式化远端剪贴板文件供给胶囊标题文案：
/// - Windows 已挂载原生 OLE 虚拟文件剪贴板，提示 `· 可本地 Ctrl+V`；
/// - macOS 已挂载 `NSPasteboardItemDataProvider` 延迟承诺剪贴板，提示 `· 可本地 ⌘V`；
/// - 其他平台保持简洁文件名与大小摘要，引导点击「保存至下载」。
pub fn format_offered_files_bar_title(
    summary: &OfferedRemoteFilesSummary,
    local_os: DeviceOs,
) -> String {
    let size_suffix = if summary.total_bytes > 0 {
        format!(" ({})", format_offered_bytes(summary.total_bytes))
    } else {
        String::new()
    };
    let paste_hint = match local_os {
        DeviceOs::Windows => " · paste locally with Ctrl+V",
        DeviceOs::MacOs => " · paste locally with ⌘V",
        DeviceOs::Linux | DeviceOs::Unknown => "",
    };
    if summary.file_count == 1 {
        format!(
            "The remote copied “{}”{size_suffix}{paste_hint}",
            summary.primary_file_name
        )
    } else {
        format!(
            "The remote copied {} files{size_suffix}{paste_hint}",
            summary.file_count
        )
    }
}

/// 渲染远端剪贴板文件供给顶缘轻量胶囊锚点（100% 消费 `ThemeTokens`，挂载 `.occlude()` 隔离画布点击）。
pub fn render_offered_files_bar(
    view: &RemoteSessionView,
    summary: OfferedRemoteFilesSummary,
    max_bar_width: gpui_kit::Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let local_os = current_local_os();
    let is_windows = local_os == DeviceOs::Windows;
    let offer_id = summary.offer_id;
    let saving = view.saving_offered_files;
    let title_text = format_offered_files_bar_title(&summary, local_os);
    let full_tooltip = SharedString::from(title_text.clone());

    div()
        .id("session-offered-files-bar")
        .occlude()
        .max_w(max_bar_width)
        .pl(px(12.0))
        .pr(px(6.0))
        .py(px(5.0))
        .rounded_full()
        .border_1()
        .border_color(theme.popup_border)
        .bg(theme.popup_surface)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .id("session-offered-files-title")
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .tooltip(move |window, cx| Tooltip::new(full_tooltip.clone()).build(window, cx))
                .child(
                    Icon::new(IconName::Folder)
                        .size(px(14.0))
                        .text_color(theme.accent),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(title_text),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .when(is_windows, |actions| {
                    actions.child(
                        div()
                            .id("session-offered-files-drag-out")
                            .h(px(22.0))
                            .px(px(8.0))
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.surface_subtle)
                            .cursor_grab()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .hover(move |s| s.bg(theme.hover).border_color(theme.accent))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _, window, cx| {
                                    view.reset_os_input_hooks();
                                    view.release_input_guard(cx);
                                    if let Err(err) = view.bridge.begin_virtual_file_drag_out() {
                                        view.show_error_banner(err, cx);
                                        view.restore_canvas_capture_state(window, cx);
                                    }
                                    cx.stop_propagation();
                                }),
                            )
                            .child("Hold to drag out"),
                    )
                })
                .child(
                    Button::new("session-offered-files-save")
                        .outline()
                        .xsmall()
                        .disabled(saving)
                        .label(if saving {
                            "Saving…"
                        } else {
                            "Save to Downloads"
                        })
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.trigger_save_offered_remote_files(offer_id, cx);
                            view.restore_canvas_capture_state(window, cx);
                        })),
                )
                .child(
                    Button::new("session-offered-files-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Hide tip")
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.dismissed_file_offer_id = Some(offer_id);
                            view.restore_canvas_capture_state(window, cx);
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}
