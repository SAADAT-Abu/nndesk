//! `vte::Perform` terminal escape sequence executor: handles character placement, scrolling, CSI
//! cursor/erase, SGR color attributes and alternate screen switching.
//!
//! @author kongweiguang

use vte::{Params, Perform};

use crate::tools::terminal_grid::{
    TerminalCell, TerminalColor, TerminalGridState, char_display_width,
};

pub(crate) struct GridPerformer<'a> {
    pub state: &'a mut TerminalGridState,
}

impl GridPerformer<'_> {
    /// Scrolls the given scroll region up by `count` lines; in the main screen's full-screen scroll
    /// region the scrolled-off content is pushed into `scrollback`.
    fn scroll_up(&mut self, count: usize) {
        let record_scrollback = !self.state.using_alt && self.state.primary.scroll_top == 0;
        let bg = self.state.pen_bg;
        let max_sb = self.state.max_scrollback;
        let buf = if self.state.using_alt {
            &mut self.state.alt
        } else {
            &mut self.state.primary
        };
        let top = buf.scroll_top.min(buf.rows - 1);
        let bottom = buf.scroll_bottom.min(buf.rows - 1).max(top);
        let region_len = bottom - top + 1;
        let n = count.max(1).min(region_len);

        for _ in 0..n {
            let removed = buf.lines.remove(top);
            if record_scrollback && max_sb > 0 {
                if self.state.scrollback.len() >= max_sb {
                    self.state.scrollback.pop_front();
                }
                self.state.scrollback.push_back(removed);
            }
            buf.lines
                .insert(bottom, vec![TerminalCell::blank_with_bg(bg); buf.cols]);
        }
    }

    /// Scrolls the given scroll region down by `count` lines, inserting blank lines at the top.
    fn scroll_down(&mut self, count: usize) {
        let bg = self.state.pen_bg;
        let buf = self.state.active_buf_mut();
        let top = buf.scroll_top.min(buf.rows - 1);
        let bottom = buf.scroll_bottom.min(buf.rows - 1).max(top);
        let region_len = bottom - top + 1;
        let n = count.max(1).min(region_len);
        for _ in 0..n {
            buf.lines.remove(bottom);
            buf.lines
                .insert(top, vec![TerminalCell::blank_with_bg(bg); buf.cols]);
        }
    }

    /// Performs a line feed (LF/VT/FF), scrolling up one line automatically at the bottom of the
    /// scroll region.
    fn line_feed(&mut self) {
        let (at_bottom, rows) = {
            let buf = self.state.active_buf_mut();
            buf.wrap_pending = false;
            (buf.cursor_row == buf.scroll_bottom, buf.rows)
        };
        if at_bottom {
            self.scroll_up(1);
        } else {
            let buf = self.state.active_buf_mut();
            buf.cursor_row = (buf.cursor_row + 1).min(rows - 1);
        }
    }

    /// Before overwriting a cell, clears the left/right halves of a wide character that might be
    /// cut in half, so no half-character garbage remains.
    fn clear_split_wide_char(row: &mut [TerminalCell], col: usize, bg: TerminalColor) {
        if col >= row.len() {
            return;
        }
        if row[col].flags.wide_spacer && col > 0 {
            row[col - 1] = TerminalCell::blank_with_bg(bg);
        } else if row[col].flags.wide && col + 1 < row.len() {
            row[col + 1] = TerminalCell::blank_with_bg(bg);
        }
    }

    /// Handles DEC private mode switches (such as `?25h`/`?25l` cursor visibility and
    /// `?1049h`/`?1049l` alternate screen switching).
    fn handle_dec_private_mode(&mut self, params: &Params, enable: bool) {
        for sub in params.iter() {
            let mode = sub.first().copied().unwrap_or(0);
            match mode {
                25 => self.state.cursor_visible = enable,
                47 | 1047 | 1049 => {
                    if enable && !self.state.using_alt {
                        if mode == 1049 {
                            let p = &mut self.state.primary;
                            p.saved_cursor = (p.cursor_row, p.cursor_col);
                        }
                        let (r, c) = (self.state.primary.rows, self.state.primary.cols);
                        self.state.alt = crate::tools::terminal_grid::ScreenBuffer::new(r, c);
                        self.state.using_alt = true;
                    } else if !enable && self.state.using_alt {
                        self.state.using_alt = false;
                        if mode == 1049 {
                            let p = &mut self.state.primary;
                            p.cursor_row = p.saved_cursor.0.min(p.rows - 1);
                            p.cursor_col = p.saved_cursor.1.min(p.cols - 1);
                            p.wrap_pending = false;
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl Perform for GridPerformer<'_> {
    fn print(&mut self, ch: char) {
        let width = char_display_width(ch);
        let need_wrap = {
            let buf = self.state.active_buf();
            buf.wrap_pending || (width == 2 && buf.cursor_col + 1 >= buf.cols)
        };
        if need_wrap {
            {
                let bg = self.state.pen_bg;
                let buf = self.state.active_buf_mut();
                if !buf.wrap_pending && buf.cursor_col < buf.cols {
                    buf.lines[buf.cursor_row][buf.cursor_col] = TerminalCell::blank_with_bg(bg);
                }
                buf.cursor_col = 0;
            }
            self.line_feed();
        }

        let fg = self.state.pen_fg;
        let bg = self.state.pen_bg;
        let mut flags = self.state.pen_flags;
        flags.wide = width == 2;
        flags.wide_spacer = false;

        let buf = self.state.active_buf_mut();
        let r = buf.cursor_row;
        let c = buf.cursor_col;
        Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
        if width == 2 && c + 1 < buf.cols {
            Self::clear_split_wide_char(&mut buf.lines[r], c + 1, bg);
        }

        buf.lines[r][c] = TerminalCell { ch, fg, bg, flags };
        if width == 2 && c + 1 < buf.cols {
            let mut spacer_flags = flags;
            spacer_flags.wide = false;
            spacer_flags.wide_spacer = true;
            buf.lines[r][c + 1] = TerminalCell {
                ch: ' ',
                fg,
                bg,
                flags: spacer_flags,
            };
            if c + 2 >= buf.cols {
                buf.cursor_col = buf.cols - 1;
                buf.wrap_pending = true;
            } else {
                buf.cursor_col = c + 2;
            }
        } else if c + 1 >= buf.cols {
            buf.cursor_col = buf.cols - 1;
            buf.wrap_pending = true;
        } else {
            buf.cursor_col = c + 1;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => {
                let buf = self.state.active_buf_mut();
                buf.cursor_col = 0;
                buf.wrap_pending = false;
            }
            b'\n' | 0x0B | 0x0C => self.line_feed(),
            0x08 => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_col = buf.cursor_col.saturating_sub(1);
            }
            b'\t' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                let next_tab = ((buf.cursor_col / 8) + 1) * 8;
                buf.cursor_col = next_tab.min(buf.cols - 1);
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() >= 2 && matches!(params[0], b"0" | b"2") {
            self.state.title = Some(String::from_utf8_lossy(params[1]).into_owned());
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => {
                let buf = self.state.active_buf_mut();
                buf.saved_cursor = (buf.cursor_row, buf.cursor_col);
            }
            b'8' => {
                let buf = self.state.active_buf_mut();
                buf.cursor_row = buf.saved_cursor.0.min(buf.rows - 1);
                buf.cursor_col = buf.saved_cursor.1.min(buf.cols - 1);
                buf.wrap_pending = false;
            }
            b'D' => self.line_feed(),
            b'E' => {
                self.state.active_buf_mut().cursor_col = 0;
                self.line_feed();
            }
            b'M' => {
                let at_top = {
                    let buf = self.state.active_buf_mut();
                    buf.wrap_pending = false;
                    buf.cursor_row == buf.scroll_top
                };
                if at_top {
                    self.scroll_down(1);
                } else {
                    let buf = self.state.active_buf_mut();
                    buf.cursor_row = buf.cursor_row.saturating_sub(1);
                }
            }
            b'c' => {
                let (r, c) = (self.state.primary.rows, self.state.primary.cols);
                self.state.primary = crate::tools::terminal_grid::ScreenBuffer::new(r, c);
                self.state.alt = crate::tools::terminal_grid::ScreenBuffer::new(r, c);
                self.state.using_alt = false;
                self.reset_pen();
                self.state.cursor_visible = true;
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        if intermediates == b"?" {
            match action {
                'h' => self.handle_dec_private_mode(params, true),
                'l' => self.handle_dec_private_mode(params, false),
                _ => {}
            }
            return;
        }
        if !intermediates.is_empty() {
            return;
        }

        let p0 = params
            .iter()
            .next()
            .and_then(|s| s.first().copied())
            .unwrap_or(0) as usize;
        let p1 = params
            .iter()
            .nth(1)
            .and_then(|s| s.first().copied())
            .unwrap_or(0) as usize;
        let n = p0.max(1);
        let bg = self.state.pen_bg;

        match action {
            'm' => self.apply_sgr(params),
            'A' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = buf.cursor_row.saturating_sub(n);
            }
            'B' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = (buf.cursor_row + n).min(buf.rows - 1);
            }
            'C' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_col = (buf.cursor_col + n).min(buf.cols - 1);
            }
            'D' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_col = buf.cursor_col.saturating_sub(n);
            }
            'E' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = (buf.cursor_row + n).min(buf.rows - 1);
                buf.cursor_col = 0;
            }
            'F' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = buf.cursor_row.saturating_sub(n);
                buf.cursor_col = 0;
            }
            'G' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_col = n.saturating_sub(1).min(buf.cols - 1);
            }
            'd' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = n.saturating_sub(1).min(buf.rows - 1);
            }
            'H' | 'f' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                buf.cursor_row = p0.max(1).saturating_sub(1).min(buf.rows - 1);
                buf.cursor_col = p1.max(1).saturating_sub(1).min(buf.cols - 1);
            }
            's' => {
                let buf = self.state.active_buf_mut();
                buf.saved_cursor = (buf.cursor_row, buf.cursor_col);
            }
            'u' => {
                let buf = self.state.active_buf_mut();
                buf.cursor_row = buf.saved_cursor.0.min(buf.rows - 1);
                buf.cursor_col = buf.saved_cursor.1.min(buf.cols - 1);
                buf.wrap_pending = false;
            }
            'J' => {
                if p0 == 3 {
                    self.state.scrollback.clear();
                    self.state.scroll_offset = 0;
                }
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                let blank = TerminalCell::blank_with_bg(bg);
                match p0 {
                    0 => {
                        let (r, c) = (buf.cursor_row, buf.cursor_col);
                        Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
                        buf.lines[r][c..].fill(blank);
                        for row in &mut buf.lines[r + 1..] {
                            row.fill(blank);
                        }
                    }
                    1 => {
                        let (r, c) = (buf.cursor_row, buf.cursor_col);
                        for row in &mut buf.lines[..r] {
                            row.fill(blank);
                        }
                        let end = c.min(buf.cols - 1);
                        Self::clear_split_wide_char(&mut buf.lines[r], end, bg);
                        buf.lines[r][..=end].fill(blank);
                    }
                    2 | 3 => {
                        for row in &mut buf.lines {
                            row.fill(blank);
                        }
                    }
                    _ => {}
                }
            }
            'K' => {
                let buf = self.state.active_buf_mut();
                buf.wrap_pending = false;
                let (r, c, cols) = (buf.cursor_row, buf.cursor_col, buf.cols);
                let blank = TerminalCell::blank_with_bg(bg);
                match p0 {
                    0 => {
                        Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
                        buf.lines[r][c..].fill(blank);
                    }
                    1 => {
                        let end = c.min(cols - 1);
                        Self::clear_split_wide_char(&mut buf.lines[r], end, bg);
                        buf.lines[r][..=end].fill(blank);
                    }
                    2 => buf.lines[r].fill(blank),
                    _ => {}
                }
            }
            'P' => {
                let buf = self.state.active_buf_mut();
                let (r, c, cols) = (buf.cursor_row, buf.cursor_col, buf.cols);
                let del = n.min(cols - c);
                Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
                if c + del < cols {
                    Self::clear_split_wide_char(&mut buf.lines[r], c + del, bg);
                }
                for _ in 0..del {
                    buf.lines[r].remove(c);
                    buf.lines[r].push(TerminalCell::blank_with_bg(bg));
                }
            }
            '@' => {
                let buf = self.state.active_buf_mut();
                let (r, c, cols) = (buf.cursor_row, buf.cursor_col, buf.cols);
                let ins = n.min(cols - c);
                Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
                for _ in 0..ins {
                    buf.lines[r].pop();
                    buf.lines[r].insert(c, TerminalCell::blank_with_bg(bg));
                }
                if buf.lines[r][cols - 1].flags.wide {
                    buf.lines[r][cols - 1] = TerminalCell::blank_with_bg(bg);
                }
            }
            'X' => {
                let buf = self.state.active_buf_mut();
                let (r, c, cols) = (buf.cursor_row, buf.cursor_col, buf.cols);
                let end = (c + n).min(cols);
                Self::clear_split_wide_char(&mut buf.lines[r], c, bg);
                if end > 0 && end <= cols {
                    Self::clear_split_wide_char(&mut buf.lines[r], end - 1, bg);
                }
                buf.lines[r][c..end].fill(TerminalCell::blank_with_bg(bg));
            }
            'L' => {
                let buf = self.state.active_buf_mut();
                if buf.cursor_row >= buf.scroll_top && buf.cursor_row <= buf.scroll_bottom {
                    let ins = n.min(buf.scroll_bottom - buf.cursor_row + 1);
                    for _ in 0..ins {
                        buf.lines.remove(buf.scroll_bottom);
                        buf.lines.insert(
                            buf.cursor_row,
                            vec![TerminalCell::blank_with_bg(bg); buf.cols],
                        );
                    }
                }
            }
            'M' => {
                let buf = self.state.active_buf_mut();
                if buf.cursor_row >= buf.scroll_top && buf.cursor_row <= buf.scroll_bottom {
                    let del = n.min(buf.scroll_bottom - buf.cursor_row + 1);
                    for _ in 0..del {
                        buf.lines.remove(buf.cursor_row);
                        buf.lines.insert(
                            buf.scroll_bottom,
                            vec![TerminalCell::blank_with_bg(bg); buf.cols],
                        );
                    }
                }
            }
            'S' => self.scroll_up(n),
            'T' => self.scroll_down(n),
            'r' => {
                let buf = self.state.active_buf_mut();
                let top = p0.max(1).saturating_sub(1).min(buf.rows - 1);
                let bottom = if p1 == 0 {
                    buf.rows - 1
                } else {
                    p1.saturating_sub(1).min(buf.rows - 1)
                };
                if top < bottom {
                    buf.scroll_top = top;
                    buf.scroll_bottom = bottom;
                    buf.cursor_row = 0;
                    buf.cursor_col = 0;
                    buf.wrap_pending = false;
                }
            }
            _ => {}
        }
    }
}
