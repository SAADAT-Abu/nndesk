//! SGR (Select Graphic Rendition, `CSI ... m`) style and color parser:
//! compatible with both ECMA-48 semicolon sequences (`38;2;r;g;b`) and ITU-T T.416 colon
//! sub-parameter sequences (`38:2::r:g:b`, `4:3`, `4:0`),
//! and safely swallows `58;...` underline color parameters so they cannot corrupt the
//! bold/italic/underline state bits.
//!
//! @author kongweiguang

use vte::Params;

use crate::tools::{
    terminal_ansi::GridPerformer,
    terminal_grid::{TerminalCellFlags, TerminalColor},
};

impl GridPerformer<'_> {
    /// Handles SGR (`CSI ... m`) style, 16-color, 256-color, 24-bit RGB true color and colon
    /// sub-parameter attribute changes.
    pub(crate) fn apply_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.reset_pen();
            return;
        }

        let groups: Vec<&[u16]> = params.iter().collect();
        let mut i = 0usize;
        while i < groups.len() {
            let sub = groups[i];
            if sub.len() > 1 {
                self.apply_colon_sgr(sub);
                i += 1;
                continue;
            }

            let code = sub.first().copied().unwrap_or(0);
            match code {
                0 => self.reset_pen(),
                1 => self.state.pen_flags.bold = true,
                2 => self.state.pen_flags.dim = true,
                3 => self.state.pen_flags.italic = true,
                4 => self.state.pen_flags.underline = true,
                7 => self.state.pen_flags.inverse = true,
                9 => self.state.pen_flags.strikethrough = true,
                21 => self.state.pen_flags.underline = true,
                22 => {
                    self.state.pen_flags.bold = false;
                    self.state.pen_flags.dim = false;
                }
                23 => self.state.pen_flags.italic = false,
                24 => self.state.pen_flags.underline = false,
                27 => self.state.pen_flags.inverse = false,
                29 => self.state.pen_flags.strikethrough = false,
                c @ 30..=37 => self.state.pen_fg = TerminalColor::Ansi((c - 30) as u8),
                39 => self.state.pen_fg = TerminalColor::Default,
                c @ 40..=47 => self.state.pen_bg = TerminalColor::Ansi((c - 40) as u8),
                49 => self.state.pen_bg = TerminalColor::Default,
                59 => {}
                c @ 90..=97 => self.state.pen_fg = TerminalColor::Ansi((c - 90 + 8) as u8),
                c @ 100..=107 => self.state.pen_bg = TerminalColor::Ansi((c - 100 + 8) as u8),
                38 | 48 | 58 => {
                    let mode = groups.get(i + 1).and_then(|g| g.first().copied());
                    if mode == Some(5) && i + 2 < groups.len() {
                        let raw_idx = groups[i + 2].first().copied().unwrap_or(0);
                        let color = Self::indexed_color(raw_idx);
                        if code == 38 {
                            self.state.pen_fg = color;
                        } else if code == 48 {
                            self.state.pen_bg = color;
                        }
                        i += 2;
                    } else if mode == Some(2) && i + 4 < groups.len() {
                        let r = groups[i + 2].first().copied().unwrap_or(0).min(255) as u8;
                        let g = groups[i + 3].first().copied().unwrap_or(0).min(255) as u8;
                        let b = groups[i + 4].first().copied().unwrap_or(0).min(255) as u8;
                        let color = TerminalColor::Rgb(r, g, b);
                        if code == 38 {
                            self.state.pen_fg = color;
                        } else if code == 48 {
                            self.state.pen_bg = color;
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Parses ITU-T T.416 colon-separated SGR sub-parameter groups (such as `4:0`, `4:3`,
    /// `38:5:208`, `38:2::r:g:b`, `38:2:r:g:b`).
    fn apply_colon_sgr(&mut self, sub: &[u16]) {
        match sub[0] {
            4 => {
                self.state.pen_flags.underline = sub[1] != 0;
            }
            38 | 48 => {
                let is_fg = sub[0] == 38;
                let parsed = match sub.get(1).copied() {
                    Some(5) if sub.len() >= 3 => Some(Self::indexed_color(sub[2])),
                    Some(2) if sub.len() >= 6 => Some(TerminalColor::Rgb(
                        sub[3].min(255) as u8,
                        sub[4].min(255) as u8,
                        sub[5].min(255) as u8,
                    )),
                    Some(2) if sub.len() == 5 => Some(TerminalColor::Rgb(
                        sub[2].min(255) as u8,
                        sub[3].min(255) as u8,
                        sub[4].min(255) as u8,
                    )),
                    _ => None,
                };
                if let Some(color) = parsed {
                    if is_fg {
                        self.state.pen_fg = color;
                    } else {
                        self.state.pen_bg = color;
                    }
                }
            }
            58 => {}
            _ => {}
        }
    }

    /// Resets the current pen's foreground, background and every glyph modifier bit.
    pub(crate) fn reset_pen(&mut self) {
        self.state.pen_fg = TerminalColor::Default;
        self.state.pen_bg = TerminalColor::Default;
        self.state.pen_flags = TerminalCellFlags::default();
    }

    fn indexed_color(raw_idx: u16) -> TerminalColor {
        let idx = raw_idx.min(255) as u8;
        if idx < 16 {
            TerminalColor::Ansi(idx)
        } else {
            TerminalColor::Indexed(idx)
        }
    }
}
