//! 原生 GPUI 终端等宽字符与颜色网格渲染器：支持深浅主题自适应、光标闪烁、滚屏回溯、
//! 鼠标拖拽文本选区复制、右键粘贴及视口像素变化自动触发 `(rows, cols)` PTY 尺寸重算。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Bounds, Context, FontWeight, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollDelta, ScrollEvent, SharedString, canvas, div, prelude::*,
    px,
};
use nndesk_application::{TerminalCell, TerminalColor, TerminalScreenGrid};

use crate::{
    terminal::{TerminalSelection, TerminalView},
    theme::{ThemeTokens, resolve_terminal_indexed_color, resolve_terminal_rgb},
};

/// 终端等宽字号（13px）对应的单列字符逻辑像素宽度估值。
pub const TERM_CELL_WIDTH_PX: f32 = 7.8;
/// 终端等宽字号对应的单行固定逻辑像素行高。
pub const TERM_CELL_HEIGHT_PX: f32 = 19.0;
/// 画布内边距水平起点（px）。
const CANVAS_PAD_X: f32 = 10.0;
/// 画布内边距垂直起点（px）。
const CANVAS_PAD_Y: f32 = 8.0;

#[derive(Clone, PartialEq)]
struct SpanRun {
    text: String,
    fg: Hsla,
    bg: Option<Hsla>,
    bold: bool,
    underline: bool,
    dim: bool,
}

/// 渲染当前激活终端会话的等宽字符网格画布。
pub(super) fn render_terminal_canvas(
    view: &TerminalView,
    theme: ThemeTokens,
    cx: &mut Context<TerminalView>,
) -> AnyElement {
    let measure_entity = cx.entity().downgrade();
    let bounds_probe = canvas(
        move |bounds: Bounds<Pixels>, _window, app| {
            if let Some(entity) = measure_entity.upgrade()
                && entity.read(app).canvas_bounds != Some(bounds)
            {
                app.defer(move |app| {
                    entity.update(app, |view, cx| {
                        view.on_canvas_bounds_changed(bounds, cx);
                    });
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0();

    let Some(tab) = view.tabs.get(view.active_tab) else {
        return div()
            .id("terminal-empty-canvas")
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(theme.term_bg)
            .text_color(theme.muted)
            .flex()
            .items_center()
            .justify_center()
            .text_size(theme.text_sm)
            .child(bounds_probe)
            .child("No terminal sessions are open. Click + above to create a persistent terminal")
            .into_any_element();
    };

    let grid = &tab.grid;
    let rows = grid.rows();
    let cols = grid.cols();
    let cursor = grid.cursor();
    let show_cursor = cursor.visible && view.cursor_blink_visible && tab.info.alive;
    let scroll_offset = grid.scroll_offset();
    let selection = view.selection;

    let mut lines_col = div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .font_family(ThemeTokens::mono_font_family())
        .text_size(px(13.0))
        .line_height(px(TERM_CELL_HEIGHT_PX));

    for r in 0..rows {
        let row_cells = grid.visible_row(r).unwrap_or(&[]);
        let runs = build_row_runs(
            r,
            cols,
            row_cells,
            show_cursor.then_some((cursor.row, cursor.col)),
            selection,
            theme,
        );
        let mut line_el = div()
            .h(px(TERM_CELL_HEIGHT_PX))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .whitespace_nowrap();

        for run in runs {
            let mut span = div().text_color(run.fg);
            if let Some(bg) = run.bg {
                span = span.bg(bg);
            }
            if run.bold {
                span = span.font_weight(FontWeight::BOLD);
            }
            if run.underline {
                span = span.underline();
            }
            if run.dim {
                span = span.opacity(0.68);
            }
            line_el = line_el.child(span.child(SharedString::from(run.text)));
        }
        lines_col = lines_col.child(line_el);
    }

    div()
        .id("nndesk-terminal-canvas")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.term_bg)
        .text_color(theme.term_fg)
        .px(px(CANVAS_PAD_X))
        .py(px(CANVAS_PAD_Y))
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|view, ev: &MouseDownEvent, window, cx| {
                if view.shell_menu_open {
                    view.shell_menu_open = false;
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                view.commit_or_cancel_rename(window, cx);
                window.focus(&view.focus_handle, cx);
                if let Some((r, c)) = view.point_to_grid_coord(ev.position) {
                    view.begin_selection(r, c, cx);
                }
                cx.stop_propagation();
            }),
        )
        .on_mouse_move(cx.listener(|view, ev: &MouseMoveEvent, _, cx| {
            if view.dragging_selection
                && let Some((r, c)) = view.point_to_grid_coord(ev.position)
            {
                view.update_selection(r, c, cx);
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|view, _: &MouseUpEvent, _, cx| {
                view.finish_selection_and_copy(cx);
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|view, _: &MouseUpEvent, _, cx| {
                view.finish_selection_and_copy(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|view, _, window, cx| {
                if view.shell_menu_open {
                    view.shell_menu_open = false;
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if !view.copy_active_selection(cx) {
                    view.paste_from_clipboard(cx);
                }
                cx.stop_propagation();
            }),
        )
        .on_scroll(cx.listener(|view, ev: &ScrollEvent, _, cx| {
            let lines = match ev.delta {
                ScrollDelta::Lines(pt) => pt.y.round() as i32 * 3,
                ScrollDelta::Pixels(pt) => (f32::from(pt.y) / TERM_CELL_HEIGHT_PX).round() as i32,
            };
            if lines != 0 {
                view.scroll_active_grid(lines, cx);
            }
            cx.stop_propagation();
        }))
        .child(bounds_probe)
        .child(lines_col)
        .when(scroll_offset > 0, |vp| {
            vp.child(
                div()
                    .id("term-scrollback-pill")
                    .absolute()
                    .bottom(px(12.0))
                    .right(px(16.0))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.hud_border)
                    .bg(theme.hud_surface)
                    .text_size(px(11.5))
                    .text_color(theme.hud_foreground)
                    .cursor_pointer()
                    .hover(move |s| s.border_color(theme.accent))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.scroll_to_bottom(cx);
                    }))
                    .child(format!(
                        "↓ Back to bottom (scrolled up {scroll_offset} lines)"
                    )),
            )
        })
        .into_any_element()
}

/// 将单行终端单元格归并为最少数量的等宽样式连续片段，兼顾颜色保真与 144fps 渲染性能。
fn build_row_runs(
    row: u16,
    cols: u16,
    cells: &[TerminalCell],
    cursor_pos: Option<(u16, u16)>,
    selection: Option<TerminalSelection>,
    theme: ThemeTokens,
) -> Vec<SpanRun> {
    let mut runs: Vec<SpanRun> = Vec::with_capacity(8);
    for col in 0..cols {
        let cell = cells
            .get(usize::from(col))
            .copied()
            .unwrap_or_else(TerminalCell::blank);
        if cell.flags.wide_spacer {
            continue;
        }
        let is_cursor = cursor_pos == Some((row, col));
        let is_selected = selection.is_some_and(|sel| sel.contains(row, col));

        let mut fg = resolve_color(cell.fg, true, theme);
        let mut bg = resolve_bg_opt(cell.bg, theme);
        if cell.flags.inverse {
            let actual_bg = bg.unwrap_or(theme.term_bg);
            bg = Some(fg);
            fg = actual_bg;
        }
        if is_cursor {
            bg = Some(theme.term_cursor);
            fg = theme.foreground_on(theme.term_cursor);
        } else if is_selected {
            bg = Some(theme.term_selection);
        }

        let ch = if cell.ch < ' ' { ' ' } else { cell.ch };
        if let Some(last) = runs.last_mut()
            && last.fg == fg
            && last.bg == bg
            && last.bold == cell.flags.bold
            && last.underline == cell.flags.underline
            && last.dim == cell.flags.dim
        {
            last.text.push(ch);
        } else {
            let mut text = String::with_capacity(16);
            text.push(ch);
            runs.push(SpanRun {
                text,
                fg,
                bg,
                bold: cell.flags.bold,
                underline: cell.flags.underline,
                dim: cell.flags.dim,
            });
        }
    }
    runs
}

/// 将 `TerminalColor` 解析为深浅自适应的语义 `Hsla` 前景色。
fn resolve_color(color: TerminalColor, is_fg: bool, theme: ThemeTokens) -> Hsla {
    match color {
        TerminalColor::Default => {
            if is_fg {
                theme.term_fg
            } else {
                theme.term_bg
            }
        }
        TerminalColor::Ansi(idx) => theme.term_ansi[usize::from(idx.min(15))],
        TerminalColor::Indexed(idx) => resolve_terminal_indexed_color(idx, &theme.term_ansi),
        TerminalColor::Rgb(r, g, b) => resolve_terminal_rgb(r, g, b),
    }
}

/// 将非默认背景色解析为 `Option<Hsla>`（默认背景返回 `None` 直接复用画布底色）。
fn resolve_bg_opt(color: TerminalColor, theme: ThemeTokens) -> Option<Hsla> {
    match color {
        TerminalColor::Default => None,
        other => Some(resolve_color(other, false, theme)),
    }
}

/// 将窗口逻辑坐标映射为网格 `(row, col)` 坐标。
pub(super) fn map_point_to_cell(
    point: Point<Pixels>,
    bounds: Bounds<Pixels>,
    grid: &TerminalScreenGrid,
) -> (u16, u16) {
    let rel_x = (f32::from(point.x - bounds.origin.x) - CANVAS_PAD_X).max(0.0);
    let rel_y = (f32::from(point.y - bounds.origin.y) - CANVAS_PAD_Y).max(0.0);
    let max_col = grid.cols().saturating_sub(1);
    let max_row = grid.rows().saturating_sub(1);
    let col = ((rel_x / TERM_CELL_WIDTH_PX).floor() as u16).min(max_col);
    let row = ((rel_y / TERM_CELL_HEIGHT_PX).floor() as u16).min(max_row);
    (row, col)
}
