//! Pure Rust, platform-free terminal screen character grid engine (based on `vte`), rendered
//! directly by the native GPUI terminal view in `nndesk-ui`.
//!
//! @author kongweiguang

use std::collections::VecDeque;

use vte::Parser;

use crate::tools::terminal_ansi::GridPerformer;

/// Default maximum number of scrollback history lines.
pub const DEFAULT_SCROLLBACK_LINES: usize = 2_000;

/// Foreground or background color semantics of a terminal cell, supporting default colors, 16-color
/// ANSI, the 256-color palette and 24-bit TrueColor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TerminalColor {
    #[default]
    Default,
    /// Standard 0..=15 ANSI color index.
    Ansi(u8),
    /// 0..=255 xterm 256-color palette index.
    Indexed(u8),
    /// 24-bit RGB true color.
    Rgb(u8, u8, u8),
}

impl TerminalColor {
    /// Maps an xterm 256-color index (16..=255) to an exact `(R, G, B)`; 0..=15 are left to the UI
    /// theme to render with the light/dark palette.
    pub const fn indexed_to_rgb(index: u8) -> Option<(u8, u8, u8)> {
        if index < 16 {
            return None;
        }
        if index < 232 {
            let idx = index - 16;
            let r_i = idx / 36;
            let g_i = (idx % 36) / 6;
            let b_i = idx % 6;
            let r = if r_i == 0 { 0 } else { 55 + r_i * 40 };
            let g = if g_i == 0 { 0 } else { 55 + g_i * 40 };
            let b = if b_i == 0 { 0 } else { 55 + b_i * 40 };
            Some((r, g, b))
        } else {
            let gray = 8 + (index - 232) * 10;
            Some((gray, gray, gray))
        }
    }
}

/// Terminal cell style attribute flags.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TerminalCellFlags {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub strikethrough: bool,
    /// This cell holds the main glyph of an East Asian wide character occupying 2 columns.
    pub wide: bool,
    /// Placeholder spacer cell right after a wide character (skipped when drawing glyphs, only used
    /// for background and selection calculation).
    pub wide_spacer: bool,
}

/// State of a single terminal screen grid cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub flags: TerminalCellFlags,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self::blank()
    }
}

impl TerminalCell {
    /// Returns a blank cell with the default style.
    pub const fn blank() -> Self {
        Self {
            ch: ' ',
            fg: TerminalColor::Default,
            bg: TerminalColor::Default,
            flags: TerminalCellFlags {
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                inverse: false,
                strikethrough: false,
                wide: false,
                wide_spacer: false,
            },
        }
    }

    /// Builds a blank erase cell with the given background color (BCE semantics).
    pub const fn blank_with_bg(bg: TerminalColor) -> Self {
        let mut cell = Self::blank();
        cell.bg = bg;
        cell
    }
}

/// Snapshot of the current viewport cursor position and visibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalCursor {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ScreenBuffer {
    pub rows: usize,
    pub cols: usize,
    pub lines: Vec<Vec<TerminalCell>>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub saved_cursor: (usize, usize),
    pub wrap_pending: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
}

impl ScreenBuffer {
    /// Builds a blank screen buffer of the given rows and columns.
    pub fn new(rows: usize, cols: usize) -> Self {
        let r = rows.max(1);
        let c = cols.max(2);
        Self {
            rows: r,
            cols: c,
            lines: vec![vec![TerminalCell::blank(); c]; r],
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            wrap_pending: false,
            scroll_top: 0,
            scroll_bottom: r - 1,
        }
    }

    /// Resizes the screen buffer and clamps the cursor and scroll bounds; when shrinking columns
    /// cuts a double-width character on the right edge, the leftover cell is cleared automatically.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        let r = rows.max(1);
        let c = cols.max(2);
        for row in &mut self.lines {
            resize_row_cells(row, c);
        }
        self.lines.resize_with(r, || vec![TerminalCell::blank(); c]);
        self.rows = r;
        self.cols = c;
        self.cursor_row = self.cursor_row.min(r - 1);
        self.cursor_col = self.cursor_col.min(c - 1);
        self.saved_cursor.0 = self.saved_cursor.0.min(r - 1);
        self.saved_cursor.1 = self.saved_cursor.1.min(c - 1);
        self.scroll_top = 0;
        self.scroll_bottom = r - 1;
        self.wrap_pending = false;
    }
}

/// Adjusts a single row's cell width; if the new right edge lands exactly on a wide character's
/// main cell that lost its `wide_spacer`, it is cleared to a space.
fn resize_row_cells(row: &mut Vec<TerminalCell>, cols: usize) {
    let shrunk = cols < row.len();
    row.resize(cols, TerminalCell::blank());
    if shrunk && cols > 0 && row[cols - 1].flags.wide {
        row[cols - 1] = TerminalCell::blank_with_bg(row[cols - 1].bg);
    }
}

pub(crate) struct TerminalGridState {
    pub primary: ScreenBuffer,
    pub alt: ScreenBuffer,
    pub using_alt: bool,
    pub scrollback: VecDeque<Vec<TerminalCell>>,
    pub max_scrollback: usize,
    pub scroll_offset: usize,
    pub pen_fg: TerminalColor,
    pub pen_bg: TerminalColor,
    pub pen_flags: TerminalCellFlags,
    pub cursor_visible: bool,
    pub title: Option<String>,
}

impl TerminalGridState {
    pub fn active_buf(&self) -> &ScreenBuffer {
        if self.using_alt {
            &self.alt
        } else {
            &self.primary
        }
    }

    pub fn active_buf_mut(&mut self) -> &mut ScreenBuffer {
        if self.using_alt {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }
}

/// Pure in-memory stateful terminal screen grid model: holds a `vte::Parser` internally and streams
/// arbitrarily fragmented UTF-8 / ANSI escape byte streams.
pub struct TerminalScreenGrid {
    parser: Parser,
    state: TerminalGridState,
}

impl TerminalScreenGrid {
    /// Creates a terminal grid with the given initial rows/columns and scrollback capacity.
    pub fn new(rows: u16, cols: u16, max_scrollback: usize) -> Self {
        let r = usize::from(rows.max(1));
        let c = usize::from(cols.max(2));
        Self {
            parser: Parser::new(),
            state: TerminalGridState {
                primary: ScreenBuffer::new(r, c),
                alt: ScreenBuffer::new(r, c),
                using_alt: false,
                scrollback: VecDeque::new(),
                max_scrollback,
                scroll_offset: 0,
                pen_fg: TerminalColor::Default,
                pen_bg: TerminalColor::Default,
                pen_flags: TerminalCellFlags::default(),
                cursor_visible: true,
                title: None,
            },
        }
    }

    /// Streams in a PTY output byte block (automatically joining half UTF-8 characters and
    /// unfinished CSI/OSC control sequences across packets).
    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        let mut performer = GridPerformer {
            state: &mut self.state,
        };
        self.parser.advance(&mut performer, bytes);
    }

    /// Resizes the terminal viewport rows and columns, scaling the main and alternate screen
    /// buffers together;
    /// when the main screen height shrinks, top lines are pushed into `scrollback`, so the bottom
    /// active prompt line is not cut off (compatible with the two-phase resize on reconnect).
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let r = usize::from(rows.max(1));
        let c = usize::from(cols.max(2));
        if r < self.state.primary.rows && self.state.primary.cursor_row >= r {
            let max_shift = self.state.primary.rows - r;
            let needed_shift = (self.state.primary.cursor_row + 1 - r).min(max_shift);
            for _ in 0..needed_shift {
                let mut popped = self.state.primary.lines.remove(0);
                resize_row_cells(&mut popped, c);
                if self.state.max_scrollback > 0 {
                    if self.state.scrollback.len() >= self.state.max_scrollback {
                        self.state.scrollback.pop_front();
                    }
                    self.state.scrollback.push_back(popped);
                }
            }
            self.state.primary.rows -= needed_shift;
            self.state.primary.cursor_row =
                self.state.primary.cursor_row.saturating_sub(needed_shift);
            self.state.primary.saved_cursor.0 = self
                .state
                .primary
                .saved_cursor
                .0
                .saturating_sub(needed_shift);
        }
        self.state.primary.resize(r, c);
        self.state.alt.resize(r, c);
        self.state.scroll_offset = self.state.scroll_offset.min(self.scrollback_len());
    }

    /// Returns the current number of viewport rows.
    pub fn rows(&self) -> u16 {
        self.state.active_buf().rows as u16
    }

    /// Returns the current number of viewport columns.
    pub fn cols(&self) -> u16 {
        self.state.active_buf().cols as u16
    }

    /// Returns whether a full-screen app (such as `vim`/`htop`) alternate screen mode is active.
    pub fn is_alternate_screen(&self) -> bool {
        self.state.using_alt
    }

    /// Returns the total number of scrollback history lines accumulated on the main screen (0 on
    /// the alternate screen).
    pub fn scrollback_len(&self) -> usize {
        if self.state.using_alt {
            0
        } else {
            self.state.scrollback.len()
        }
    }

    /// Returns the current offset in lines when scrolling back through history (`0` means pinned to
    /// the latest bottom).
    pub fn scroll_offset(&self) -> usize {
        if self.state.using_alt {
            0
        } else {
            self.state.scroll_offset.min(self.state.scrollback.len())
        }
    }

    /// Sets the scrollback offset in lines (clamped automatically to `0..=scrollback_len()`).
    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.state.scroll_offset = offset.min(self.scrollback_len());
    }

    /// Scrolls the viewport by lines (positive scrolls back into history, negative returns towards
    /// the latest output).
    pub fn scroll_by(&mut self, delta_lines: i32) {
        let current = self.scroll_offset() as i64;
        let next = (current + i64::from(delta_lines)).clamp(0, self.scrollback_len() as i64);
        self.state.scroll_offset = next as usize;
    }

    /// Returns the terminal title last set by OSC 0/2 (if any).
    pub fn title(&self) -> Option<&str> {
        self.state.title.as_deref()
    }

    /// Returns the current cursor state; the cursor is hidden automatically while the user scrolls
    /// back through history, avoiding misplaced flicker.
    pub fn cursor(&self) -> TerminalCursor {
        let buf = self.state.active_buf();
        TerminalCursor {
            row: buf.cursor_row as u16,
            col: buf.cursor_col as u16,
            visible: self.state.cursor_visible && self.scroll_offset() == 0,
        }
    }

    /// Reads the cell slice of viewport row `viewport_row` (`0..rows`) at the current scroll
    /// position, for zero-allocation direct rendering.
    pub fn visible_row(&self, viewport_row: u16) -> Option<&[TerminalCell]> {
        let row_idx = usize::from(viewport_row);
        let buf = self.state.active_buf();
        if row_idx >= buf.rows {
            return None;
        }
        let offset = self.scroll_offset();
        if offset == 0 || self.state.using_alt {
            return buf.lines.get(row_idx).map(Vec::as_slice);
        }
        let sb_len = self.state.scrollback.len();
        let start_in_total = sb_len.saturating_sub(offset);
        let target = start_in_total + row_idx;
        if target < sb_len {
            self.state.scrollback.get(target).map(Vec::as_slice)
        } else {
            buf.lines.get(target - sb_len).map(Vec::as_slice)
        }
    }

    /// Extracts the plain text selection between any start and end coordinates in the viewport
    /// (order normalized automatically), for mouse drag copy.
    pub fn extract_selection_text(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> String {
        let ((r0, c0), (r1, c1)) = if (start_row, start_col) <= (end_row, end_col) {
            ((start_row, start_col), (end_row, end_col))
        } else {
            ((end_row, end_col), (start_row, start_col))
        };
        let max_row = r1.min(self.rows().saturating_sub(1));
        let mut lines_out = Vec::new();
        for r in r0..=max_row {
            let Some(cells) = self.visible_row(r) else {
                continue;
            };
            if cells.is_empty() {
                continue;
            }
            let from_c = if r == r0 { usize::from(c0) } else { 0 };
            let to_c = if r == r1 {
                usize::from(c1).min(cells.len() - 1)
            } else {
                cells.len() - 1
            };
            if from_c > to_c || from_c >= cells.len() {
                lines_out.push(String::new());
                continue;
            }
            let mut line = String::new();
            for cell in &cells[from_c..=to_c] {
                if !cell.flags.wide_spacer {
                    line.push(cell.ch);
                }
            }
            lines_out.push(line.trim_end_matches(' ').to_owned());
        }
        lines_out.join("\n")
    }

    /// Clears the main screen's scrollback history buffer.
    pub fn clear_scrollback(&mut self) {
        self.state.scrollback.clear();
        self.state.scroll_offset = 0;
    }

    /// Fully resets the terminal parser, screen content and pen attributes (equivalent to `ESC c`
    /// RIS).
    pub fn reset(&mut self) {
        let rows = self.rows();
        let cols = self.cols();
        let max_sb = self.state.max_scrollback;
        *self = Self::new(rows, cols, max_sb);
    }
}

/// Returns whether a Unicode code point takes 2 columns in a monospace terminal (covering CJK
/// unified ideographs, fullwidth symbols and common emoji).
pub(crate) fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    if u < 0x1100 {
        return 1;
    }
    let is_wide = matches!(
        u,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD
    );
    if is_wide { 2 } else { 1 }
}
