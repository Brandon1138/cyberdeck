use super::{
    control::{Escape, escape},
    units,
    width::uncertain_width,
};
use std::sync::OnceLock;

#[derive(Default)]
struct Row {
    cells: Vec<u16>,
    positions: Vec<i64>,
    uncertain: bool,
}
#[derive(Debug)]
pub struct RenderedTerminalScreen {
    pub text: String,
    pub cleared_at: i64,
    positions: Vec<i64>,
}
impl RenderedTerminalScreen {
    pub fn written_at(&self, start: usize, end: usize) -> i64 {
        self.positions
            .get(start..end.min(self.positions.len()))
            .and_then(|a| a.iter().max().copied())
            .unwrap_or(-1)
    }
}
pub struct InputScreen {
    rows: Vec<Row>,
    row: usize,
    col: usize,
    top: usize,
    bottom: usize,
    offset: usize,
    cleared_at: i64,
    column_reliable: bool,
    reliable: bool,
    updating: bool,
    saved_cursor: Option<(usize, usize, bool)>,
    primary_cursor: Option<(usize, usize, usize, usize, bool)>,
    restoring_blank: bool,
    cached: OnceLock<RenderedTerminalScreen>,
}
impl Default for InputScreen {
    fn default() -> Self {
        Self {
            rows: vec![],
            row: 0,
            col: 0,
            top: 0,
            bottom: 199,
            offset: 0,
            cleared_at: -1,
            column_reliable: true,
            reliable: true,
            updating: false,
            saved_cursor: None,
            primary_cursor: None,
            restoring_blank: false,
            cached: OnceLock::new(),
        }
    }
}
impl InputScreen {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn reset(&mut self) {
        *self = Self::new();
    }
    pub fn text(&self) -> &str {
        self.snapshot().map_or("", |s| &s.text)
    }
    // Keep diagnostics tied to the exact reasons a projection is unusable.
    // Never return terminal text here (it can include a login or a draft).
    pub(super) fn projection_gap(&self) -> Option<&'static str> {
        if self.updating {
            Some("A synchronized terminal redraw is still open.")
        } else if self.restoring_blank || !self.reliable {
            Some("Terminal layout is unconfirmed until a reliable redraw.")
        } else if self.rows.iter().any(|r| r.uncertain) {
            Some("Uncertain character widths prevent a reliable terminal projection.")
        } else {
            None
        }
    }
    pub fn snapshot(&self) -> Option<&RenderedTerminalScreen> {
        if self.projection_gap().is_some() {
            return None;
        }
        Some(self.cached.get_or_init(|| {
            let len = self.rows.iter().map(|r| r.cells.len() + 1).sum();
            let mut text = String::with_capacity(len);
            let mut positions = Vec::with_capacity(len);
            for (i, row) in self.rows.iter().enumerate() {
                if i > 0 {
                    text.push('\n')
                }
                let before = text.len();
                // Reliable cells are all BMP and occupy one UTF-16 unit.
                text.extend(row.cells.iter().filter_map(|&u| char::from_u32(u as u32)));
                let trimmed = text[before..].trim_end().len();
                let removed = units(&text[before + trimmed..]);
                text.truncate(before + trimmed);
                positions.extend_from_slice(&row.positions[..row.positions.len() - removed]);
                positions.push(-1);
            }
            RenderedTerminalScreen {
                text,
                positions,
                cleared_at: self.cleared_at,
            }
        }))
    }
    pub fn append(&mut self, s: &str) {
        self.append_at(s, self.offset)
    }
    pub fn append_at(&mut self, mut segment: &str, mut offset: usize) {
        self.cached.take();
        while !segment.is_empty() {
            if segment.starts_with('\x1b') {
                let (token, n) = escape(segment);
                match token {
                    Escape::Csi(params, mid, cmd) => self.control(params, mid, cmd, offset as i64),
                    Escape::Other(b'M') if self.row == self.top => self.scroll(true),
                    Escape::Other(b'M') => self.row = self.row.saturating_sub(1),
                    Escape::Other(b'7') => {
                        self.saved_cursor = Some((self.row, self.col, self.column_reliable));
                    }
                    // Without a save, the terminal restores the home position.
                    Escape::Other(b'8') => {
                        (self.row, self.col, self.column_reliable) =
                            self.saved_cursor.unwrap_or((0, 0, true));
                    }
                    Escape::Invalid => self.reliable = false,
                    _ => {}
                }
                offset += units(&segment[..n]);
                segment = &segment[n..];
            } else {
                let n = memchr::memchr(27, segment.as_bytes()).unwrap_or(segment.len());
                for c in segment[..n].chars() {
                    self.print(c, offset as i64);
                    offset += c.len_utf16();
                }
                segment = &segment[n..];
            }
        }
        self.offset = offset;
    }
    fn scroll(&mut self, reverse: bool) {
        if self.rows.len() <= self.bottom {
            self.rows.resize_with(self.bottom + 1, Row::default);
        }
        let range = &mut self.rows[self.top..=self.bottom];
        if reverse {
            range.rotate_right(1)
        } else {
            range.rotate_left(1)
        }
        let row = &mut self.rows[if reverse { self.top } else { self.bottom }];
        row.cells.clear();
        row.positions.clear();
        row.uncertain = false;
    }
    fn print(&mut self, c: char, at: i64) {
        match c {
            '\r' | '\n' => {
                self.col = 0;
                self.column_reliable = true;
                if c == '\n' {
                    if self.row == self.bottom {
                        self.scroll(false)
                    } else {
                        self.row = (self.row + 1).min(199)
                    }
                }
                return;
            }
            '\x08' => {
                self.col = self.col.saturating_sub(1);
                return;
            }
            '\t' => {
                self.col = ((self.col / 8 + 1) * 8).min(511);
                return;
            }
            c if c < ' ' => return,
            _ => {}
        }
        self.column_reliable &= c.is_ascii() || !uncertain_width(c);
        if self.col + c.len_utf16() > 512 {
            self.reliable = false;
            return;
        }
        if self.rows.len() <= self.row {
            self.rows.resize_with(self.row + 1, Row::default)
        }
        let row = &mut self.rows[self.row];
        row.uncertain |= !self.column_reliable;
        if self.col > row.cells.len() {
            row.cells.resize(self.col, 32);
            row.positions.resize(self.col, -1);
        }
        for &u in c.encode_utf16(&mut [0; 2]).iter() {
            if self.col == row.cells.len() {
                row.cells.push(u);
                row.positions.push(at)
            } else {
                row.cells[self.col] = u;
                row.positions[self.col] = at
            }
            self.col += 1;
        }
    }
    fn control(&mut self, p: &str, mid: &str, cmd: u8, at: i64) {
        if mid.is_empty()
            && cmd == b'u'
            && p.starts_with(['<', '=', '>'])
            && p[1..].bytes().all(|b| b.is_ascii_digit() || b == b';')
        {
            return;
        }
        if p.starts_with(['?', '>']) || !mid.is_empty() {
            match (p, cmd) {
                // XTVERSION asks about the terminal without touching the displayed cells.
                (">0" | ">", b'q') if mid.is_empty() => {}
                ("?5", b'W') if mid.is_empty() => {} // DECST8C matches our eight-column stops.
                (_, b'p')
                    if mid == "$"
                        && p.strip_prefix('?').is_some_and(|s| {
                            !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
                        }) => {}
                ("?2026", b'h' | b'l') => self.updating = cmd == b'h',
                ("?47" | "?1047" | "?1049", b'h' | b'l') => {
                    // The restored cursor lets ED0 at the origin establish
                    // a fresh grid. The buffer switch itself never does.
                    let saved = self.primary_cursor.take();
                    let blank = !self.restoring_blank
                        && self.rows.is_empty()
                        && self.row == 0
                        && self.col == 0;
                    self.restoring_blank = false;
                    if p == "?1049" && mid.is_empty() {
                        if cmd == b'h'
                            && saved.is_none()
                            && self.reliable
                            && self.column_reliable
                            && !self.updating
                        {
                            self.primary_cursor =
                                Some((self.row, self.col, self.top, self.bottom, blank));
                        } else if cmd == b'l'
                            && let Some(cursor) = saved
                        {
                            (
                                self.row,
                                self.col,
                                self.top,
                                self.bottom,
                                self.restoring_blank,
                            ) = cursor;
                            self.column_reliable = true;
                        }
                    }
                    self.rows.clear();
                    self.reliable = self.restoring_blank
                }
                ("?6", b'h') => self.reliable = false,
                (_, b'h' | b'm' | b'n' | b'l' | b'c' | b'u') => {}
                (_, b'q') if mid == " " => {}
                _ => self.reliable = false,
            }
            return;
        }
        let mut values = p.split(';').map(|s| {
            if s.is_empty() {
                0
            } else {
                s.parse::<usize>().unwrap_or(usize::MAX)
            }
        });
        let mode = values.next().unwrap_or_default();
        let count = mode.max(1);
        match cmd {
            b'H' | b'f' => {
                self.row = count - 1;
                self.col = values.next().unwrap_or(1).max(1) - 1;
                self.column_reliable = true
            }
            b'A' => self.row = self.row.saturating_sub(count),
            b'B' => self.row = self.row.saturating_add(count),
            b'C' => self.col = self.col.saturating_add(count),
            b'D' => self.col = self.col.saturating_sub(count),
            b'G' => {
                self.col = count - 1;
                self.column_reliable = true
            }
            b'd' => self.row = count - 1,
            b'J' => match mode {
                3 => {}
                0 | 2 if mode == 2 || (self.row == 0 && self.col == 0) => {
                    self.rows.clear();
                    self.restoring_blank = false;
                    self.reliable = true;
                    self.cleared_at = at;
                }
                0 => {
                    self.rows.truncate(self.row + 1);
                    self.erase_line(0)
                }
                _ => self.reliable = false,
            },
            b'K' => {
                // EL at the restored origin suffices only when the primary
                // buffer was known empty and no intervening edit is unknown.
                if self.restoring_blank
                    && self.reliable
                    && self.column_reliable
                    && self.rows.is_empty()
                    && self.row == 0
                    && self.col == 0
                    && matches!(p, "" | "0" | "2")
                {
                    self.restoring_blank = false;
                    self.cleared_at = at;
                }
                self.erase_line(mode)
            }
            b'Z' if self.column_reliable && p.bytes().all(|b| b.is_ascii_digit()) => {
                self.col = self.col.div_ceil(8).saturating_sub(count) * 8;
            }
            b'P' | b'X' if self.column_reliable && p.bytes().all(|b| b.is_ascii_digit()) => {
                if let Some(row) = self.rows.get_mut(self.row) {
                    let start = self.col.min(row.cells.len());
                    let end = start.saturating_add(count).min(row.cells.len());
                    if cmd == b'P' {
                        row.cells.drain(start..end);
                        row.positions.drain(start..end);
                    } else {
                        row.cells[start..end].fill(32);
                        row.positions[start..end].fill(-1);
                    }
                }
            }
            b'r' => {
                self.top = count - 1;
                self.bottom = values.next().filter(|v| *v != 0).unwrap_or(200) - 1;
            }
            b'h' => {
                if p == "4" {
                    self.reliable = false
                }
            }
            b'm' | b'n' | b'c' | b'l' => {}
            _ => self.reliable = false,
        }
        if self.row > 199 || self.col > 511 || self.bottom > 199 || self.top > self.bottom {
            self.reliable = false;
            self.row = self.row.min(199);
            self.col = self.col.min(511);
            if self.bottom > 199 || self.top > self.bottom {
                self.top = 0;
                self.bottom = 199;
            }
        }
    }
    fn erase_line(&mut self, mode: usize) {
        let Some(row) = self.rows.get_mut(self.row) else {
            return;
        };
        match mode {
            0 => {
                row.cells.truncate(self.col);
                row.positions.truncate(self.col);
                if self.column_reliable && self.col == 0 {
                    row.uncertain = false;
                }
            }
            2 => *row = Row::default(),
            1 => {
                let end = (self.col + 1).min(row.cells.len());
                row.cells[..end].fill(32);
                row.positions[..end].fill(-1);
            }
            _ => self.reliable = false,
        }
    }
}
