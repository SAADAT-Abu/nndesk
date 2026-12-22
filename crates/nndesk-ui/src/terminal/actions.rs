//! 远程终端视图的页签管理（新建/附着/切换/重命名/终止）、选区复制粘贴、滚屏与视口行列自适应方法。
//!
//! 拆离自 `terminal/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Bounds, Context, Pixels, Point, Window};
use nndesk_application::{
    DEFAULT_SCROLLBACK_LINES, MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalScreenGrid,
};
use uuid::Uuid;

use crate::{
    session::capabilities::BannerTone,
    terminal::{
        TerminalSelection, TerminalTabState, TerminalView,
        canvas::{TERM_CELL_HEIGHT_PX, TERM_CELL_WIDTH_PX, map_point_to_cell},
        compute_terminal_grid_dimensions,
    },
};

impl TerminalView {
    /// 新建一个持久化终端会话页签（硬上限 5 个）。
    pub(crate) fn open_new_session(
        &mut self,
        shell: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.len() >= MAX_PERSISTENT_TERMINAL_SESSIONS {
            self.show_banner(
                BannerTone::Error,
                format!("At most {MAX_PERSISTENT_TERMINAL_SESSIONS} persistent terminal sessions can be open at once"),
                cx,
            );
            return;
        }
        let next_idx = self.tabs.len() + 1;
        let shell_tag = match shell.as_deref() {
            Some("cmd") => "CMD",
            Some("bash") | Some("zsh") => "Shell",
            _ => "PowerShell",
        };
        let name = format!("{shell_tag} {next_idx}");
        let session_id = format!("term-{}", Uuid::new_v4().simple());
        let (rows, cols) = self.viewport_dims;
        match self
            .bridge
            .open_session(session_id, name, shell, rows, cols)
        {
            Ok(info) => {
                let grid = TerminalScreenGrid::new(rows, cols, DEFAULT_SCROLLBACK_LINES);
                self.tabs.push(TerminalTabState { info, grid });
                self.active_tab = self.tabs.len() - 1;
                self.selection = None;
                self.drain_polled_events(cx);
                if let Some(window) = window {
                    window.focus(&self.focus_handle, cx);
                }
                cx.notify();
            }
            Err(err) => self.show_banner(BannerTone::Error, err, cx),
        }
    }

    /// 附着远端后台已存在的持久化终端会话并回放环形历史缓冲。
    pub(crate) fn attach_existing_session(
        &mut self,
        session_id: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(pos) = self
            .tabs
            .iter()
            .position(|t| t.info.session_id == session_id)
        {
            self.active_tab = pos;
            cx.notify();
            return;
        }
        let (rows, cols) = self.viewport_dims;
        match self.bridge.attach_session(session_id, rows, cols) {
            Ok((info, replay)) => {
                let mut grid = TerminalScreenGrid::new(rows, cols, DEFAULT_SCROLLBACK_LINES);
                if !replay.is_empty() {
                    grid.feed_bytes(&replay);
                }
                self.tabs.push(TerminalTabState { info, grid });
                self.active_tab = self.tabs.len() - 1;
                self.selection = None;
                if let Some(window) = window {
                    window.focus(&self.focus_handle, cx);
                }
                self.show_banner(
                    BannerTone::Success,
                    "Reattached to the background persistent terminal session",
                    cx,
                );
            }
            Err(err) => self.show_banner(BannerTone::Error, err, cx),
        }
    }

    /// 切换当前激活的终端页签。
    pub(crate) fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.tabs.len() {
            self.active_tab = index;
            self.selection = None;
            self.shell_menu_open = false;
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    /// 启动指定页签的行内重命名输入框。
    pub(crate) fn begin_rename_session(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter().find(|t| t.info.session_id == session_id) else {
            return;
        };
        let current_name = tab.info.name.clone();
        self.renaming_session_id = Some(session_id.to_owned());
        self.rename_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// 提交或收起行内会话重命名。
    pub(crate) fn commit_or_cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sid) = self.renaming_session_id.take() else {
            return;
        };
        let next_name = self.rename_input.read(cx).value().trim().to_owned();
        if !next_name.is_empty() {
            match self.bridge.rename_session(&sid, next_name.clone()) {
                Ok(()) => {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.info.session_id == sid) {
                        tab.info.name = next_name;
                    }
                }
                Err(err) => self.show_banner(BannerTone::Error, err, cx),
            }
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 终止并关闭指定终端会话页签。
    pub(crate) fn kill_session_tab(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.bridge.kill_session(session_id);
        self.tabs.retain(|t| t.info.session_id != session_id);
        self.remote_sessions_cache
            .retain(|s| s.session_id != session_id);
        if self.active_tab >= self.tabs.len() && !self.tabs.is_empty() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.selection = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 开关新建/附着下拉菜单，打开时刷新远端会话缓存。
    pub(crate) fn toggle_shell_menu(&mut self, cx: &mut Context<Self>) {
        self.shell_menu_open = !self.shell_menu_open;
        if self.shell_menu_open
            && let Ok(list) = self.bridge.list_sessions()
        {
            self.remote_sessions_cache = list;
        }
        cx.notify();
    }

    /// 响应画布尺寸变化：重算 `(rows, cols)` 并同步缩放全部页签网格与远端 PTY。
    pub(crate) fn on_canvas_bounds_changed(
        &mut self,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.canvas_bounds = Some(bounds);
        let next_dims = compute_terminal_grid_dimensions(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            TERM_CELL_WIDTH_PX,
            TERM_CELL_HEIGHT_PX,
        );
        if next_dims == self.viewport_dims {
            return;
        }
        self.viewport_dims = next_dims;
        let (rows, cols) = next_dims;
        for tab in &mut self.tabs {
            tab.grid.resize(rows, cols);
            tab.info.rows = rows;
            tab.info.cols = cols;
            let _ = self.bridge.resize_session(&tab.info.session_id, rows, cols);
        }
        cx.notify();
    }

    /// 将画布鼠标位置转换为当前网格 `(row, col)`。
    pub(crate) fn point_to_grid_coord(&self, point: Point<Pixels>) -> Option<(u16, u16)> {
        let bounds = self.canvas_bounds?;
        let tab = self.tabs.get(self.active_tab)?;
        Some(map_point_to_cell(point, bounds, &tab.grid))
    }

    /// 开始鼠标拖拽选区。
    pub(crate) fn begin_selection(&mut self, row: u16, col: u16, cx: &mut Context<Self>) {
        self.selection = Some(TerminalSelection {
            start: (row, col),
            end: (row, col),
        });
        self.dragging_selection = true;
        cx.notify();
    }

    /// 更新拖拽中的选区终点。
    pub(crate) fn update_selection(&mut self, row: u16, col: u16, cx: &mut Context<Self>) {
        if let Some(sel) = &mut self.selection {
            sel.end = (row, col);
            cx.notify();
        }
    }

    /// 完成拖拽选区并在非空时自动复制到剪贴板。
    pub(crate) fn finish_selection_and_copy(&mut self, cx: &mut Context<Self>) {
        if !self.dragging_selection {
            return;
        }
        self.dragging_selection = false;
        if self.selection.is_some_and(|s| !s.is_non_empty()) {
            self.selection = None;
            cx.notify();
            return;
        }
        let _ = self.copy_active_selection(cx);
    }

    /// 有可复制文本就消费本次操作；写入失败时保留选区供重试，避免触发中断或右键粘贴。
    pub(crate) fn copy_active_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(sel) = self.selection.filter(|s| s.is_non_empty()) else {
            return false;
        };
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return false;
        };
        let text = tab
            .grid
            .extract_selection_text(sel.start.0, sel.start.1, sel.end.0, sel.end.1);
        if text.is_empty() {
            return false;
        }
        match self.bridge.copy_to_clipboard(&text) {
            Ok(()) => {
                self.selection = None;
                self.show_banner(
                    BannerTone::Success,
                    "Copied the selected terminal content",
                    cx,
                );
            }
            Err(err) => self.show_banner(BannerTone::Error, err, cx),
        }
        true
    }

    /// 将本地剪贴板纯文本写入当前激活终端会话。
    pub(crate) fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.bridge.read_clipboard_text().filter(|s| !s.is_empty()) else {
            return;
        };
        self.send_bytes_to_active(text.into_bytes(), cx);
    }

    /// 滚动当前激活终端的历史缓冲。
    pub(crate) fn scroll_active_grid(&mut self, delta_lines: i32, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.grid.scroll_by(delta_lines);
            cx.notify();
        }
    }

    /// 一键回到最新输出底部。
    pub(crate) fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.grid.set_scroll_offset(0);
            cx.notify();
        }
    }

    pub(crate) fn send_bytes_to_active(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        tab.grid.set_scroll_offset(0);
        self.cursor_blink_visible = true;
        let sid = tab.info.session_id.clone();
        if let Err(err) = self.bridge.send_stdin(&sid, bytes) {
            self.show_banner(BannerTone::Error, err, cx);
        }
    }

    pub(crate) fn show_banner(
        &mut self,
        tone: BannerTone,
        msg: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.banner_gen = self.banner_gen.saturating_add(1);
        let generation = self.banner_gen;
        self.banner_note = Some((generation, tone, msg.into()));
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .banner_note
                    .as_ref()
                    .is_some_and(|(g, _, _)| *g == generation)
                {
                    view.banner_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}
