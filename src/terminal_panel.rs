//! Dolphin-style (`F4`) embedded interactive terminal panel backend.
//!
//! Spawns the user's `$SHELL` (fallback `/bin/sh`) inside a Linux PTY allocated via
//! `libc::openpty`, drains output asynchronously on a non-blocking `poll(2)` reader thread
//! into a VT100/ANSI screen + ring-buffered scrollback, and provides safe bidirectional
//! CWD synchronization (`/proc/<pid>/cwd` + OSC-7, and idle-prompt `cd` injection).

use std::collections::VecDeque;
#[cfg(unix)]
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread::{self, JoinHandle};
#[cfg(unix)]
use std::time::{Duration, Instant};

use eframe::egui;

/// Default maximum scrollback history retained above the visible viewport.
pub const DEFAULT_SCROLLBACK_LIMIT: usize = 2000;
/// Maximum queued VT query reply bytes retained per read cycle to prevent PTY reply floods.
const MAX_PENDING_REPLIES_BYTES: usize = 4096;
/// Bounded timeout for non-blocking PTY master writes so a stopped child cannot freeze the UI.
#[cfg(unix)]
const PTY_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

/// ANSI / truecolor terminal color specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TermColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl TermColor {
    /// Resolves this terminal color into an `egui::Color32` using a standard xterm-256color palette.
    pub fn to_color32(
        self,
        default_color: egui::Color32,
        is_light: bool,
    ) -> egui::Color32 {
        match self {
            Self::Default => default_color,
            Self::Rgb(r, g, b) => egui::Color32::from_rgb(r, g, b),
            Self::Indexed(idx) => ansi256_to_color32(idx, is_light),
        }
    }
}

fn ansi256_to_color32(idx: u8, is_light: bool) -> egui::Color32 {
    // 0..16: standard + bright ANSI 16 colors (tuned for dark/light readability)
    const DARK_ANSI16: [(u8, u8, u8); 16] = [
        (30, 32, 40),    // 0 Black
        (224, 108, 117), // 1 Red
        (152, 195, 121), // 2 Green
        (229, 192, 123), // 3 Yellow
        (97, 175, 239),  // 4 Blue
        (198, 120, 221), // 5 Magenta
        (86, 182, 194),  // 6 Cyan
        (205, 214, 244), // 7 White
        (108, 112, 134), // 8 Bright Black
        (243, 139, 168), // 9 Bright Red
        (166, 227, 161), // 10 Bright Green
        (249, 226, 175), // 11 Bright Yellow
        (137, 180, 250), // 12 Bright Blue
        (203, 166, 247), // 13 Bright Magenta
        (148, 226, 213), // 14 Bright Cyan
        (245, 247, 255), // 15 Bright White
    ];
    const LIGHT_ANSI16: [(u8, u8, u8); 16] = [
        (40, 44, 52),    // 0 Black
        (196, 42, 48),   // 1 Red
        (38, 138, 62),   // 2 Green
        (168, 114, 12),  // 3 Yellow
        (28, 102, 206),  // 4 Blue
        (146, 54, 184),  // 5 Magenta
        (14, 128, 146),  // 6 Cyan
        (220, 224, 232), // 7 White
        (110, 116, 130), // 8 Bright Black
        (220, 62, 68),   // 9 Bright Red
        (56, 164, 82),   // 10 Bright Green
        (194, 136, 20),  // 11 Bright Yellow
        (48, 124, 228),  // 12 Bright Blue
        (170, 74, 206),  // 13 Bright Magenta
        (26, 150, 168),  // 14 Bright Cyan
        (248, 249, 252), // 15 Bright White
    ];

    if idx < 16 {
        let (r, g, b) = if is_light {
            LIGHT_ANSI16[idx as usize]
        } else {
            DARK_ANSI16[idx as usize]
        };
        return egui::Color32::from_rgb(r, g, b);
    }
    if idx < 232 {
        // 6x6x6 RGB cube
        let n = idx - 16;
        let r_i = n / 36;
        let g_i = (n % 36) / 6;
        let b_i = n % 6;
        let comp = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        return egui::Color32::from_rgb(comp(r_i), comp(g_i), comp(b_i));
    }
    // 232..=255: 24-step grayscale ramp
    let gray = 8 + (idx - 232) * 10;
    egui::Color32::from_rgb(gray, gray, gray)
}

/// Visual styling attributes for a terminal character cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CellAttrs {
    pub fg: TermColor,
    pub bg: TermColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

/// Single character cell inside the terminal screen grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermCell {
    pub ch: char,
    pub attrs: CellAttrs,
}

impl Default for TermCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            attrs: CellAttrs::default(),
        }
    }
}

impl TermCell {
    fn blank_with_bg(bg: TermColor) -> Self {
        Self {
            ch: ' ',
            attrs: CellAttrs {
                bg,
                ..CellAttrs::default()
            },
        }
    }
}

#[derive(Clone, Debug)]
enum ParserState {
    Normal,
    Esc,
    EscCharset,
    Csi { params: Vec<u8> },
    Osc { buf: Vec<u8>, saw_esc: bool },
    Dcs { saw_esc: bool },
}

#[derive(Clone, Debug)]
struct AltScreenBackup {
    grid: Vec<Vec<TermCell>>,
    cursor_row: usize,
    cursor_col: usize,
    attrs: CellAttrs,
    scroll_top: usize,
    scroll_bottom: usize,
    pending_wrap: bool,
}

/// VT100/ANSI terminal screen + ring-buffered scrollback state machine.
pub struct TerminalScreen {
    cols: usize,
    rows: usize,
    scrollback_limit: usize,
    grid: Vec<Vec<TermCell>>,
    scrollback: VecDeque<Vec<TermCell>>,
    cursor_row: usize,
    cursor_col: usize,
    saved_cursor: (usize, usize),
    cursor_visible: bool,
    #[cfg(any(unix, test))]
    bracketed_paste: bool,
    pending_wrap: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    attrs: CellAttrs,
    title: String,
    osc7_cwd: Option<PathBuf>,
    alt_screen: Option<AltScreenBackup>,
    state: ParserState,
    utf8_buf: Vec<u8>,
    pending_replies: Vec<u8>,
}

impl TerminalScreen {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with_scrollback(cols, rows, DEFAULT_SCROLLBACK_LIMIT)
    }

    pub fn with_scrollback(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let grid = vec![vec![TermCell::default(); cols]; rows];
        Self {
            cols,
            rows,
            scrollback_limit,
            grid,
            scrollback: VecDeque::new(),
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            cursor_visible: true,
            #[cfg(any(unix, test))]
            bracketed_paste: false,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            attrs: CellAttrs::default(),
            title: String::new(),
            osc7_cwd: None,
            alt_screen: None,
            state: ParserState::Normal,
            utf8_buf: Vec::with_capacity(4),
            pending_replies: Vec::new(),
        }
    }

    /// Drains any pending VT terminal query responses (DA1/DA2/DSR/CPR) to write back to the PTY.
    pub fn drain_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_replies)
    }

    fn push_reply(&mut self, reply: &[u8]) {
        if self.pending_replies.len().saturating_add(reply.len()) <= MAX_PENDING_REPLIES_BYTES {
            self.pending_replies.extend_from_slice(reply);
        }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_col)
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    #[cfg(any(unix, test))]
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    #[cfg(test)]
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn osc7_cwd(&self) -> Option<&Path> {
        self.osc7_cwd.as_deref()
    }

    #[cfg(test)]
    pub fn is_alt_screen(&self) -> bool {
        self.alt_screen.is_some()
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.rows
    }

    /// Returns line `idx` across `[0 .. scrollback_len + rows)` for virtualized rendering.
    pub fn line_at(&self, idx: usize) -> Option<&[TermCell]> {
        let sb_len = self.scrollback.len();
        if idx < sb_len {
            self.scrollback.get(idx).map(Vec::as_slice)
        } else {
            self.grid.get(idx - sb_len).map(Vec::as_slice)
        }
    }

    #[cfg(test)]
    pub fn visible_rows(&self) -> &[Vec<TermCell>] {
        &self.grid
    }

    /// Extracts trimmed plain text of visible row `row` (handy for copy/tests).
    #[cfg(test)]
    pub fn row_text(&self, row: usize) -> String {
        let Some(cells) = self.grid.get(row) else {
            return String::new();
        };
        let s: String = cells.iter().map(|c| c.ch).collect();
        s.trim_end().to_owned()
    }

    /// Extracts all scrollback + visible non-empty text joined by `\n`.
    pub fn all_text(&self) -> String {
        let mut lines = Vec::with_capacity(self.total_lines());
        for line in &self.scrollback {
            let s: String = line.iter().map(|c| c.ch).collect();
            lines.push(s.trim_end().to_owned());
        }
        for line in &self.grid {
            let s: String = line.iter().map(|c| c.ch).collect();
            lines.push(s.trim_end().to_owned());
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// Resizes the visible terminal grid, preserving content and clamping cursor.
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }

        // Adjust row widths
        for row in &mut self.grid {
            row.resize(new_cols, TermCell::default());
        }

        // Adjust row count (push top lines into scrollback if shrinking and cursor would clip)
        if new_rows < self.rows {
            let excess = self.rows - new_rows;
            let drop_top = if self.cursor_row >= new_rows {
                (self.cursor_row + 1 - new_rows).min(excess)
            } else {
                0
            };
            for _ in 0..drop_top {
                if !self.grid.is_empty() {
                    let removed = self.grid.remove(0);
                    if self.alt_screen.is_none() {
                        self.push_scrollback(removed);
                    }
                }
            }
            self.cursor_row = self.cursor_row.saturating_sub(drop_top);
            self.grid.truncate(new_rows);
        } else {
            while self.grid.len() < new_rows {
                self.grid.push(vec![TermCell::default(); new_cols]);
            }
        }

        self.cols = new_cols;
        self.rows = new_rows;
        self.cursor_row = self.cursor_row.min(self.rows - 1);
        self.cursor_col = self.cursor_col.min(self.cols - 1);
        self.saved_cursor = (
            self.saved_cursor.0.min(self.rows - 1),
            self.saved_cursor.1.min(self.cols - 1),
        );
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.pending_wrap = false;
    }

    /// Feeds raw PTY output bytes into the VT100/ANSI state machine.
    pub fn process_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.process_byte(b);
        }
    }

    fn process_byte(&mut self, b: u8) {
        // Flush incomplete UTF-8 sequence if we receive an ASCII control/escape byte
        // or a new UTF-8 lead byte, emitting U+FFFD when in Normal mode.
        if !self.utf8_buf.is_empty() && (b < 0x80 || (b & 0xC0) != 0x80) {
            self.utf8_buf.clear();
            if matches!(self.state, ParserState::Normal) {
                self.put_char('\u{FFFD}');
            }
        }

        match &mut self.state {
            ParserState::Normal => {
                if b < 0x80 {
                    self.process_normal_ascii(b);
                } else {
                    self.utf8_buf.push(b);
                    match std::str::from_utf8(&self.utf8_buf) {
                        Ok(s) => {
                            let ch = s.chars().next();
                            self.utf8_buf.clear();
                            if let Some(ch) = ch {
                                self.put_char(ch);
                            }
                        }
                        Err(e) if e.error_len().is_some() || self.utf8_buf.len() >= 4 => {
                            self.utf8_buf.clear();
                            self.put_char('\u{FFFD}');
                        }
                        Err(_) => {}
                    }
                }
            }
            ParserState::Esc => match b {
                b'[' => {
                    self.state = ParserState::Csi {
                        params: Vec::with_capacity(16),
                    };
                }
                b']' => {
                    self.state = ParserState::Osc {
                        buf: Vec::with_capacity(64),
                        saw_esc: false,
                    };
                }
                b'P' | b'^' | b'_' => {
                    self.state = ParserState::Dcs { saw_esc: false };
                }
                b'(' | b')' | b'*' | b'+' => {
                    self.state = ParserState::EscCharset;
                }
                b'7' => {
                    self.saved_cursor = (self.cursor_row, self.cursor_col);
                    self.state = ParserState::Normal;
                }
                b'8' => {
                    self.cursor_row = self.saved_cursor.0.min(self.rows - 1);
                    self.cursor_col = self.saved_cursor.1.min(self.cols - 1);
                    self.pending_wrap = false;
                    self.state = ParserState::Normal;
                }
                b'D' => {
                    self.line_feed();
                    self.state = ParserState::Normal;
                }
                b'E' => {
                    self.cursor_col = 0;
                    self.pending_wrap = false;
                    self.line_feed();
                    self.state = ParserState::Normal;
                }
                b'M' => {
                    self.reverse_index();
                    self.state = ParserState::Normal;
                }
                b'c' => {
                    self.hard_reset();
                    self.state = ParserState::Normal;
                }
                _ => {
                    self.state = ParserState::Normal;
                }
            },
            ParserState::EscCharset => {
                // Consume charset designator byte (e.g. 'B', '0') and return to Normal.
                self.state = ParserState::Normal;
            }
            ParserState::Csi { params } => {
                if (0x40..=0x7E).contains(&b) {
                    let raw = std::mem::take(params);
                    self.state = ParserState::Normal;
                    self.dispatch_csi(&raw, b);
                } else if b == 0x1B {
                    self.state = ParserState::Esc;
                } else if b == 0x08 || b == 0x0A || b == 0x0D || b == 0x09 {
                    // C0 controls inside CSI execute immediately per VT100 spec
                    self.process_normal_ascii(b);
                } else if params.len() < 128 {
                    params.push(b);
                }
            }
            ParserState::Osc { buf, saw_esc } => {
                if b == 0x07 || (*saw_esc && b == b'\\') {
                    let raw = std::mem::take(buf);
                    self.state = ParserState::Normal;
                    self.dispatch_osc(&raw);
                } else if b == 0x1B {
                    *saw_esc = true;
                } else if *saw_esc {
                    // An unrecognised byte after ESC interrupts the OSC (e.g. `ESC [` starts CSI)
                    // rather than getting swallowed as literal OSC payload.
                    self.state = ParserState::Esc;
                    self.process_byte(b);
                } else if buf.len() < 4096 {
                    buf.push(b);
                }
            }
            ParserState::Dcs { saw_esc } => {
                if (*saw_esc && b == b'\\') || b == 0x07 {
                    self.state = ParserState::Normal;
                } else {
                    *saw_esc = b == 0x1B;
                }
            }
        }
    }

    fn process_normal_ascii(&mut self, b: u8) {
        match b {
            0x1B => {
                self.state = ParserState::Esc;
            }
            b'\r' => {
                self.cursor_col = 0;
                self.pending_wrap = false;
            }
            b'\n' | 0x0B | 0x0C => {
                self.pending_wrap = false;
                self.line_feed();
            }
            0x08 => {
                self.pending_wrap = false;
                self.cursor_col = self.cursor_col.saturating_sub(1);
            }
            b'\t' => {
                self.pending_wrap = false;
                let next_tab = ((self.cursor_col / 8) + 1) * 8;
                self.cursor_col = next_tab.min(self.cols - 1);
            }
            0x07 | 0x00 | 0x0E | 0x0F => {
                // BEL, NUL, SO/SI — ignore silently
            }
            0x20..=0x7E => {
                self.put_char(b as char);
            }
            _ => {}
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.pending_wrap {
            self.pending_wrap = false;
            self.cursor_col = 0;
            self.line_feed();
        }
        if let Some(row) = self.grid.get_mut(self.cursor_row)
            && let Some(cell) = row.get_mut(self.cursor_col)
        {
            cell.ch = ch;
            cell.attrs = self.attrs;
        }
        if self.cursor_col + 1 >= self.cols {
            self.pending_wrap = true;
        } else {
            self.cursor_col += 1;
        }
    }

    fn push_scrollback(&mut self, line: Vec<TermCell>) {
        if self.scrollback_limit == 0 {
            return;
        }
        if self.scrollback.len() >= self.scrollback_limit {
            self.scrollback.pop_front();
        }
        self.scrollback.push_back(line);
    }

    fn line_feed(&mut self) {
        if self.cursor_row == self.scroll_bottom {
            self.scroll_up_region(1);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        if self.cursor_row == self.scroll_top {
            self.scroll_down_region(1);
        } else {
            self.cursor_row = self.cursor_row.saturating_sub(1);
        }
    }

    fn scroll_up_region(&mut self, count: usize) {
        let top = self.scroll_top.min(self.rows - 1);
        let bot = self.scroll_bottom.min(self.rows - 1);
        if top > bot {
            return;
        }
        let region_len = bot - top + 1;
        let n = count.min(region_len);
        let blank = TermCell::blank_with_bg(self.attrs.bg);
        for _ in 0..n {
            let removed = self.grid.remove(top);
            if top == 0 && bot == self.rows - 1 && self.alt_screen.is_none() {
                self.push_scrollback(removed);
            }
            self.grid.insert(bot, vec![blank; self.cols]);
        }
    }

    fn scroll_down_region(&mut self, count: usize) {
        let top = self.scroll_top.min(self.rows - 1);
        let bot = self.scroll_bottom.min(self.rows - 1);
        if top > bot {
            return;
        }
        let region_len = bot - top + 1;
        let n = count.min(region_len);
        let blank = TermCell::blank_with_bg(self.attrs.bg);
        for _ in 0..n {
            self.grid.remove(bot);
            self.grid.insert(top, vec![blank; self.cols]);
        }
    }

    fn hard_reset(&mut self) {
        self.alt_screen = None;
        self.grid = vec![vec![TermCell::default(); self.cols]; self.rows];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.saved_cursor = (0, 0);
        self.cursor_visible = true;
        #[cfg(any(unix, test))]
        {
            self.bracketed_paste = false;
        }
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.attrs = CellAttrs::default();
    }

    fn dispatch_csi(&mut self, raw_params: &[u8], final_byte: u8) {
        // Ignore sequences containing ECMA-48 intermediate bytes (0x20..=0x2F), e.g. DECSCUSR/DECSTR.
        if raw_params.iter().any(|&b| (0x20..=0x2F).contains(&b)) {
            return;
        }
        let Ok(s) = std::str::from_utf8(raw_params) else {
            return;
        };
        let (private_prefix, param_str) = match s.as_bytes().first().copied() {
            Some(b'?') => (Some('?'), &s[1..]),
            Some(b'>') => (Some('>'), &s[1..]),
            Some(b'<') => (Some('<'), &s[1..]),
            Some(b'=') => (Some('='), &s[1..]),
            _ => (None, s),
        };

        let strict_nums: Option<Vec<usize>> = if param_str.is_empty() {
            Some(Vec::new())
        } else {
            param_str
                .split(';')
                .map(|p| {
                    if p.is_empty() {
                        Some(0)
                    } else if p.bytes().all(|b| b.is_ascii_digit()) {
                        p.parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .collect()
        };
        let nums: Vec<usize> = strict_nums.clone().unwrap_or_else(|| {
            if param_str.is_empty() {
                Vec::new()
            } else {
                param_str
                    .split(';')
                    .map(|p| p.parse::<usize>().unwrap_or(0))
                    .collect()
            }
        });
        let p_or = |idx: usize, default: usize| -> usize {
            nums.get(idx).copied().filter(|&v| v > 0).unwrap_or(default)
        };
        let p_raw = |idx: usize| -> usize { nums.get(idx).copied().unwrap_or(0) };

        if private_prefix == Some('?') {
            match final_byte {
                b'h' | b'l' => {
                    let enable = final_byte == b'h';
                    for &mode in &nums {
                        match mode {
                            25 => self.cursor_visible = enable,
                            #[cfg(any(unix, test))]
                            2004 => self.bracketed_paste = enable,
                            47 | 1047 | 1049 => {
                                if enable {
                                    self.enter_alt_screen();
                                } else {
                                    self.leave_alt_screen();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if private_prefix == Some('>') {
            if final_byte == b'c'
                && let Some(ref sp) = strict_nums
                && (sp.is_empty() || (sp.len() == 1 && sp[0] == 0))
            {
                // Secondary Device Attributes (DA2)
                self.push_reply(b"\x1b[>0;276;0c");
            }
            return;
        }

        // Guard remaining ECMA-48 private prefixes (`<`, `=`, e.g. Kitty keyboard / DA3)
        // so they never fall through into standard DA1/DSR/SGR/SCORC handlers.
        if private_prefix.is_some() {
            return;
        }

        match final_byte {
            b'c' => {
                if let Some(ref sp) = strict_nums
                    && (sp.is_empty() || (sp.len() == 1 && sp[0] == 0))
                {
                    // Primary Device Attributes (DA1) — required by fish 4.x and TUIs
                    self.push_reply(b"\x1b[?1;2c");
                }
            }
            b'n' => {
                // Device Status Report (DSR) / Cursor Position Report (CPR)
                if let Some(ref sp) = strict_nums
                    && sp.len() == 1
                {
                    match sp[0] {
                        5 => self.push_reply(b"\x1b[0n"),
                        6 => {
                            let reply =
                                format!("\x1b[{};{}R", self.cursor_row + 1, self.cursor_col + 1);
                            self.push_reply(reply.as_bytes());
                        }
                        _ => {}
                    }
                }
            }
            b'A' => {
                // Cursor Up
                self.pending_wrap = false;
                self.cursor_row = self.cursor_row.saturating_sub(p_or(0, 1));
            }
            b'B' => {
                // Cursor Down
                self.pending_wrap = false;
                self.cursor_row = self.cursor_row.saturating_add(p_or(0, 1)).min(self.rows - 1);
            }
            b'C' => {
                // Cursor Forward
                self.pending_wrap = false;
                self.cursor_col = self.cursor_col.saturating_add(p_or(0, 1)).min(self.cols - 1);
            }
            b'D' => {
                // Cursor Backward
                self.pending_wrap = false;
                self.cursor_col = self.cursor_col.saturating_sub(p_or(0, 1));
            }
            b'E' => {
                // Cursor Next Line
                self.pending_wrap = false;
                self.cursor_row = self.cursor_row.saturating_add(p_or(0, 1)).min(self.rows - 1);
                self.cursor_col = 0;
            }
            b'F' => {
                // Cursor Preceding Line
                self.pending_wrap = false;
                self.cursor_row = self.cursor_row.saturating_sub(p_or(0, 1));
                self.cursor_col = 0;
            }
            b'G' | b'`' => {
                // Cursor Horizontal Absolute (1-based)
                self.pending_wrap = false;
                self.cursor_col = (p_or(0, 1) - 1).min(self.cols - 1);
            }
            b'd' => {
                // Vertical Line Position Absolute (1-based)
                self.pending_wrap = false;
                self.cursor_row = (p_or(0, 1) - 1).min(self.rows - 1);
            }
            b'H' | b'f' => {
                // Cursor Position (1-based row;col)
                self.pending_wrap = false;
                let r = (p_or(0, 1) - 1).min(self.rows - 1);
                let c = (p_or(1, 1) - 1).min(self.cols - 1);
                self.cursor_row = r;
                self.cursor_col = c;
            }
            b'J' => {
                // Erase in Display
                let blank = TermCell::blank_with_bg(self.attrs.bg);
                match p_raw(0) {
                    0 => {
                        // From cursor to end of display
                        for c in self.cursor_col..self.cols {
                            self.grid[self.cursor_row][c] = blank;
                        }
                        for r in (self.cursor_row + 1)..self.rows {
                            self.grid[r].fill(blank);
                        }
                    }
                    1 => {
                        // From start of display to cursor
                        for r in 0..self.cursor_row {
                            self.grid[r].fill(blank);
                        }
                        for c in 0..=self.cursor_col.min(self.cols - 1) {
                            self.grid[self.cursor_row][c] = blank;
                        }
                    }
                    2 => {
                        for r in 0..self.rows {
                            self.grid[r].fill(blank);
                        }
                    }
                    3 => {
                        self.scrollback.clear();
                    }
                    _ => {}
                }
            }
            b'K' => {
                // Erase in Line
                let blank = TermCell::blank_with_bg(self.attrs.bg);
                let row = &mut self.grid[self.cursor_row];
                match p_raw(0) {
                    0 => {
                        for cell in &mut row[self.cursor_col..] {
                            *cell = blank;
                        }
                    }
                    1 => {
                        let end = (self.cursor_col + 1).min(self.cols);
                        for cell in &mut row[..end] {
                            *cell = blank;
                        }
                    }
                    2 => {
                        row.fill(blank);
                    }
                    _ => {}
                }
            }
            b'L' => {
                // Insert Lines
                let n = p_or(0, 1);
                let old_top = self.scroll_top;
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    self.scroll_top = self.cursor_row;
                    self.scroll_down_region(n);
                    self.scroll_top = old_top;
                }
            }
            b'M' => {
                // Delete Lines
                let n = p_or(0, 1);
                let old_top = self.scroll_top;
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    self.scroll_top = self.cursor_row;
                    self.scroll_up_region(n);
                    self.scroll_top = old_top;
                }
            }
            b'@' => {
                // Insert Characters
                let n = p_or(0, 1).min(self.cols - self.cursor_col);
                let blank = TermCell::blank_with_bg(self.attrs.bg);
                let row = &mut self.grid[self.cursor_row];
                for _ in 0..n {
                    row.pop();
                    row.insert(self.cursor_col, blank);
                }
            }
            b'P' => {
                // Delete Characters
                let n = p_or(0, 1).min(self.cols - self.cursor_col);
                let blank = TermCell::blank_with_bg(self.attrs.bg);
                let row = &mut self.grid[self.cursor_row];
                for _ in 0..n {
                    row.remove(self.cursor_col);
                    row.push(blank);
                }
            }
            b'X' => {
                // Erase Characters
                let n = p_or(0, 1).min(self.cols - self.cursor_col);
                let blank = TermCell::blank_with_bg(self.attrs.bg);
                let row = &mut self.grid[self.cursor_row];
                for cell in row.iter_mut().skip(self.cursor_col).take(n) {
                    *cell = blank;
                }
            }
            b'S' => self.scroll_up_region(p_or(0, 1)),
            b'T' => self.scroll_down_region(p_or(0, 1)),
            b'r' => {
                // DECSTBM Set Top and Bottom Margins
                let top = p_or(0, 1).saturating_sub(1).min(self.rows - 1);
                let bot = p_or(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cursor_row = 0;
                self.cursor_col = 0;
                self.pending_wrap = false;
            }
            b's' => {
                self.saved_cursor = (self.cursor_row, self.cursor_col);
            }
            b'u' => {
                self.cursor_row = self.saved_cursor.0.min(self.rows - 1);
                self.cursor_col = self.saved_cursor.1.min(self.cols - 1);
                self.pending_wrap = false;
            }
            b'm' => self.apply_sgr(&nums),
            _ => {}
        }
    }

    fn enter_alt_screen(&mut self) {
        if self.alt_screen.is_some() {
            return;
        }
        self.alt_screen = Some(AltScreenBackup {
            grid: std::mem::replace(
                &mut self.grid,
                vec![vec![TermCell::default(); self.cols]; self.rows],
            ),
            cursor_row: self.cursor_row,
            cursor_col: self.cursor_col,
            attrs: self.attrs,
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
            pending_wrap: self.pending_wrap,
        });
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.pending_wrap = false;
    }

    fn leave_alt_screen(&mut self) {
        let Some(mut backup) = self.alt_screen.take() else {
            return;
        };
        for row in &mut backup.grid {
            row.resize(self.cols, TermCell::default());
        }
        backup.grid.resize(self.rows, vec![TermCell::default(); self.cols]);
        self.grid = backup.grid;
        self.cursor_row = backup.cursor_row.min(self.rows - 1);
        self.cursor_col = backup.cursor_col.min(self.cols - 1);
        self.attrs = backup.attrs;
        self.scroll_top = backup.scroll_top.min(self.rows - 1);
        self.scroll_bottom = backup.scroll_bottom.min(self.rows - 1);
        self.pending_wrap = backup.pending_wrap;
    }

    fn apply_sgr(&mut self, nums: &[usize]) {
        if nums.is_empty() {
            self.attrs = CellAttrs::default();
            return;
        }
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => self.attrs = CellAttrs::default(),
                1 => self.attrs.bold = true,
                2 => self.attrs.dim = true,
                3 => self.attrs.italic = true,
                4 => self.attrs.underline = true,
                7 => self.attrs.inverse = true,
                22 => {
                    self.attrs.bold = false;
                    self.attrs.dim = false;
                }
                23 => self.attrs.italic = false,
                24 => self.attrs.underline = false,
                27 => self.attrs.inverse = false,
                30..=37 => self.attrs.fg = TermColor::Indexed((nums[i] - 30) as u8),
                38 => {
                    if let Some((col, consumed)) = parse_extended_sgr_color(&nums[i + 1..]) {
                        self.attrs.fg = col;
                        i += consumed;
                    }
                }
                39 => self.attrs.fg = TermColor::Default,
                40..=47 => self.attrs.bg = TermColor::Indexed((nums[i] - 40) as u8),
                48 => {
                    if let Some((col, consumed)) = parse_extended_sgr_color(&nums[i + 1..]) {
                        self.attrs.bg = col;
                        i += consumed;
                    }
                }
                49 => self.attrs.bg = TermColor::Default,
                90..=97 => self.attrs.fg = TermColor::Indexed((nums[i] - 90 + 8) as u8),
                100..=107 => self.attrs.bg = TermColor::Indexed((nums[i] - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }

    fn dispatch_osc(&mut self, raw: &[u8]) {
        let Ok(s) = std::str::from_utf8(raw) else {
            return;
        };
        let Some((code, payload)) = s.split_once(';') else {
            return;
        };
        match code {
            "0" | "2" => {
                self.title = payload.to_owned();
            }
            "7" => {
                if let Some(path) = parse_osc7_uri(payload) {
                    self.osc7_cwd = Some(path);
                }
            }
            _ => {}
        }
    }
}

fn parse_extended_sgr_color(rest: &[usize]) -> Option<(TermColor, usize)> {
    match rest.first().copied()? {
        5 => {
            let idx = (*rest.get(1)?).min(255) as u8;
            Some((TermColor::Indexed(idx), 2))
        }
        2 => {
            let r = (*rest.get(1)?).min(255) as u8;
            let g = (*rest.get(2)?).min(255) as u8;
            let b = (*rest.get(3)?).min(255) as u8;
            Some((TermColor::Rgb(r, g, b), 4))
        }
        _ => None,
    }
}

fn local_hostname() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        #[cfg(unix)]
        {
            let mut buf = [0u8; 256];
            let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
            if rc != 0 {
                return None;
            }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = std::str::from_utf8(&buf[..len]).ok()?.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_owned())
            }
        }
        #[cfg(not(unix))]
        {
            std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        }
    })
    .as_deref()
}

fn is_allowed_osc7_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || local_hostname().is_some_and(|local| host.eq_ignore_ascii_case(local))
}

#[cfg(any(windows, test))]
fn strip_windows_uri_leading_slash(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 4
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && b[2] == b':'
        && (b[3] == b'/' || b[3] == b'\\')
    {
        &s[1..]
    } else {
        s
    }
}

/// Parses an OSC-7 `file://[host]/percent-encoded/path` URI into a local `PathBuf`.
pub fn parse_osc7_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !is_allowed_osc7_host(host) {
        return None;
    }
    let encoded_path = &rest[slash..];
    let bytes = encoded_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            decoded.push(v);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    if decoded.is_empty() || decoded.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let s = String::from_utf8(decoded).ok()?;
        #[cfg(windows)]
        let s = strip_windows_uri_leading_slash(&s).to_owned();
        Some(PathBuf::from(s))
    }
}

#[cfg(any(unix, test))]
fn is_fish_shell_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("fish"))
}

pub(crate) fn build_sync_cd_command_for_shell(dir: &Path, is_fish: bool) -> Option<Vec<u8>> {
    #[cfg(unix)]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Borrowed(dir.as_os_str().as_bytes());
    #[cfg(not(unix))]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Owned(dir.to_string_lossy().into_owned().into_bytes());
    let raw = raw_bytes.as_ref();
    if raw.is_empty() || raw.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() + 16);
    out.push(0x15); // Ctrl+U
    out.extend_from_slice(b" cd -- '");
    for &b in raw {
        if is_fish {
            // In fish single-quoted strings, both `\` and `'` are escape-interpreted.
            if b == b'\\' {
                out.extend_from_slice(b"\\\\");
            } else if b == b'\'' {
                out.extend_from_slice(b"\\'");
            } else {
                out.push(b);
            }
        } else if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.extend_from_slice(b"'\n");
    Some(out)
}

/// Builds the idle-prompt `cd` command byte sequence:
/// Ctrl+U (`\x15`) clears any stray prompt text, leading space avoids shell history,
/// and `--` protects paths starting with `-`.
/// Rejects paths containing any ASCII control bytes (`0x00..0x20` or `0x7F`) so legal Linux
/// filenames with embedded Ctrl+U / Ctrl+C / newlines / ESC / DEL can never inject PTY commands.
#[cfg(test)]
pub fn build_sync_cd_command(dir: &Path) -> Option<Vec<u8>> {
    build_sync_cd_command_for_shell(dir, false)
}

/// Translates an `egui::Key` + `egui::Modifiers` into VT100/xterm escape bytes.
pub fn translate_egui_key(key: egui::Key, mods: egui::Modifiers) -> Option<Vec<u8>> {
    // Ctrl+A..Z control codes (excluding Ctrl+Shift shortcuts that UI may reserve)
    if mods.ctrl && !mods.alt {
        let ctrl_byte = match key {
            egui::Key::A => Some(0x01),
            egui::Key::B => Some(0x02),
            egui::Key::C => Some(0x03),
            egui::Key::D => Some(0x04),
            egui::Key::E => Some(0x05),
            egui::Key::F => Some(0x06),
            egui::Key::G => Some(0x07),
            egui::Key::H => Some(0x08),
            egui::Key::I => Some(0x09),
            egui::Key::J => Some(0x0A),
            egui::Key::K => Some(0x0B),
            egui::Key::L => Some(0x0C),
            egui::Key::M => Some(0x0D),
            egui::Key::N => Some(0x0E),
            egui::Key::O => Some(0x0F),
            egui::Key::P => Some(0x10),
            egui::Key::Q => Some(0x11),
            egui::Key::R => Some(0x12),
            egui::Key::S => Some(0x13),
            egui::Key::T => Some(0x14),
            egui::Key::U => Some(0x15),
            egui::Key::V => Some(0x16),
            egui::Key::W => Some(0x17),
            egui::Key::X => Some(0x18),
            egui::Key::Y => Some(0x19),
            egui::Key::Z => Some(0x1A),
            egui::Key::OpenBracket => Some(0x1B),
            egui::Key::Backslash => Some(0x1C),
            egui::Key::CloseBracket => Some(0x1D),
            egui::Key::Space => Some(0x00),
            _ => None,
        };
        if let Some(b) = ctrl_byte {
            return Some(vec![b]);
        }
    }

    let xterm_mod = 1
        + usize::from(mods.shift)
        + 2 * usize::from(mods.alt)
        + 4 * usize::from(mods.ctrl);

    let csi_letter = |letter: u8| -> Vec<u8> {
        if xterm_mod > 1 {
            format!("\x1b[1;{xterm_mod}{}", letter as char).into_bytes()
        } else {
            vec![0x1B, b'[', letter]
        }
    };
    let csi_tilde = |code: u8| -> Vec<u8> {
        if xterm_mod > 1 {
            format!("\x1b[{code};{xterm_mod}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };

    match key {
        egui::Key::Enter => Some(vec![b'\r']),
        egui::Key::Backspace => {
            if mods.alt {
                Some(vec![0x1B, 0x7F])
            } else {
                Some(vec![0x7F])
            }
        }
        egui::Key::Tab => {
            if mods.shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(vec![b'\t'])
            }
        }
        egui::Key::Escape => Some(vec![0x1B]),
        egui::Key::ArrowUp => Some(csi_letter(b'A')),
        egui::Key::ArrowDown => Some(csi_letter(b'B')),
        egui::Key::ArrowRight => Some(csi_letter(b'C')),
        egui::Key::ArrowLeft => Some(csi_letter(b'D')),
        egui::Key::Home => Some(csi_letter(b'H')),
        egui::Key::End => Some(csi_letter(b'F')),
        egui::Key::Insert => Some(csi_tilde(2)),
        egui::Key::Delete => Some(csi_tilde(3)),
        egui::Key::PageUp => Some(csi_tilde(5)),
        egui::Key::PageDown => Some(csi_tilde(6)),
        egui::Key::F1 => Some(b"\x1bOP".to_vec()),
        egui::Key::F2 => Some(b"\x1bOQ".to_vec()),
        egui::Key::F3 => Some(b"\x1bOR".to_vec()),
        egui::Key::F4 => Some(b"\x1bOS".to_vec()),
        egui::Key::F5 => Some(csi_tilde(15)),
        egui::Key::F6 => Some(csi_tilde(17)),
        egui::Key::F7 => Some(csi_tilde(18)),
        egui::Key::F8 => Some(csi_tilde(19)),
        egui::Key::F9 => Some(csi_tilde(20)),
        egui::Key::F10 => Some(csi_tilde(21)),
        egui::Key::F11 => Some(csi_tilde(23)),
        egui::Key::F12 => Some(csi_tilde(24)),
        _ => None,
    }
}

#[cfg(unix)]
fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

#[cfg(unix)]
fn set_nonblock(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn resolve_default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        let trimmed = shell.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return trimmed.to_owned();
        }
    }
    "/bin/sh".to_owned()
}

#[cfg(unix)]
mod unix_panel {
    use super::*;

/// Interactive PTY-backed terminal panel session.
pub struct TerminalPanel {
    screen: Arc<Mutex<TerminalScreen>>,
    master_write: Arc<Mutex<Option<fs::File>>>,
    pub(super) child: Option<Child>,
    pub(super) child_pid: i32,
    is_fish: bool,
    shutdown: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    reader_handle: Option<JoinHandle<()>>,
    last_synced_dir: Option<PathBuf>,
    cols: u16,
    rows: u16,
}

impl TerminalPanel {
    /// Spawns a new interactive shell PTY starting in `start_dir`.
    pub fn spawn(
        start_dir: &Path,
        cols: u16,
        rows: u16,
        repaint_ctx: Option<egui::Context>,
    ) -> Result<Self, String> {
        let shell = resolve_default_shell();
        Self::spawn_program(&shell, &[], start_dir, cols, rows, repaint_ctx)
    }

    /// Spawns a specific shell/program inside a new PTY (useful for tests & custom shells).
    pub fn spawn_program(
        program: &str,
        args: &[&str],
        start_dir: &Path,
        cols: u16,
        rows: u16,
        repaint_ctx: Option<egui::Context>,
    ) -> Result<Self, String> {
        let cols = cols.max(2);
        let rows = rows.max(2);
        let mut master_raw: RawFd = -1;
        let mut slave_raw: RawFd = -1;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        let rc = unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(format!("openpty failed: {}", io::Error::last_os_error()));
        }
        set_cloexec(master_raw);
        set_cloexec(slave_raw);

        let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };

        let dup_cloexec = |fd: RawFd| -> Result<OwnedFd, String> {
            let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
            if duped < 0 {
                return Err(format!("F_DUPFD_CLOEXEC failed: {}", io::Error::last_os_error()));
            }
            Ok(unsafe { OwnedFd::from_raw_fd(duped) })
        };

        let master_read_fd = dup_cloexec(master_fd.as_raw_fd())?;
        set_nonblock(master_read_fd.as_raw_fd());

        let slave_in = dup_cloexec(slave_fd.as_raw_fd())?;
        let slave_out = dup_cloexec(slave_fd.as_raw_fd())?;
        let slave_err = dup_cloexec(slave_fd.as_raw_fd())?;

        let launch_dir = if start_dir.is_dir() {
            start_dir.to_path_buf()
        } else {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        };

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&launch_dir)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn shell '{program}': {e}"))?;
        let child_pid = child.id() as i32;

        // Drop slave_fd in parent so EOF is delivered immediately when child exits.
        drop(slave_fd);

        let screen = Arc::new(Mutex::new(TerminalScreen::new(cols as usize, rows as usize)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));

        let master_write = Arc::new(Mutex::new(Some(fs::File::from(master_fd))));

        let reader_screen = Arc::clone(&screen);
        let reader_write = Arc::clone(&master_write);
        let reader_shutdown = Arc::clone(&shutdown);
        let reader_exited = Arc::clone(&exited);

        let reader_handle = match thread::Builder::new()
            .name("nautix-pty-reader".to_owned())
            .spawn(move || {
                pty_reader_loop(
                    master_read_fd,
                    reader_write,
                    reader_screen,
                    reader_shutdown,
                    reader_exited,
                    repaint_ctx,
                );
            }) {
            Ok(handle) => handle,
            Err(e) => {
                // Kill and reap the just-spawned shell so no orphan/zombie leaks.
                if child_pid > 0 {
                    unsafe {
                        libc::kill(-child_pid, libc::SIGHUP);
                        libc::kill(-child_pid, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed to spawn PTY reader thread: {e}"));
            }
        };

        Ok(Self {
            screen,
            master_write,
            child: Some(child),
            child_pid,
            is_fish: is_fish_shell_program(program),
            shutdown,
            exited,
            reader_handle: Some(reader_handle),
            last_synced_dir: Some(launch_dir),
            cols,
            rows,
        })
    }

    pub fn screen(&self) -> &Arc<Mutex<TerminalScreen>> {
        &self.screen
    }

    #[cfg(test)]
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Returns `true` if the shell process is still alive.
    pub fn is_alive(&mut self) -> bool {
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.exited.store(true, Ordering::Release);
                    self.child = None;
                    self.child_pid = -1;
                    return false;
                }
                Ok(None) => return !self.exited.load(Ordering::Acquire),
                Err(_) => return false,
            }
        }
        false
    }

    /// Resizes the VT100 screen grid before updating the PTY kernel window (`TIOCSWINSZ`)
    /// so any immediate `SIGWINCH` redraw renders against the new dimensions.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(2);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;

        if let Ok(mut scr) = self.screen.lock() {
            scr.resize(cols as usize, rows as usize);
        }
        if let Ok(guard) = self.master_write.lock()
            && let Some(ref writer) = *guard
        {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ, &ws);
            }
        }
    }

    /// Writes raw bytes to the PTY master fd.
    pub fn send_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut guard = self
            .master_write
            .lock()
            .map_err(|_| io::Error::other("PTY write lock poisoned"))?;
        let Some(ref mut writer) = *guard else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY closed"));
        };
        write_all_pty_fd(writer.as_raw_fd(), bytes, &self.shutdown)
    }

    /// Formats clipboard paste text for the PTY.
    /// In bracketed paste mode (`?2004`), strips any `\x1b[201~` end markers (iteratively so
    /// nested markers cannot smuggle an escape out) and wraps with `\x1b[200~...\x1b[201~`.
    /// Otherwise, strips `\x1b` bytes and collapses `\r\n`/`\r`/`\n` to `' '` so pasted
    /// snippets cannot execute shell commands silently without Enter.
    /// Returns `(bytes, sanitized)`.
    #[cfg(any(unix, test))]
    pub(crate) fn format_paste_bytes(text: &str, bracketed: bool) -> (Vec<u8>, bool) {
        if bracketed {
            let mut body = text.to_owned();
            let mut stripped = false;
            loop {
                let next = body.replace("\x1b[201~", "");
                if next.len() == body.len() {
                    break;
                }
                stripped = true;
                body = next;
            }
            let mut out = Vec::with_capacity(body.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(body.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            (out, stripped)
        } else {
            let mut out = Vec::with_capacity(text.len());
            let mut stripped = false;
            let bytes = text.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    0x1B => {
                        stripped = true;
                        i += 1;
                    }
                    b'\r' => {
                        stripped = true;
                        out.push(b' ');
                        if bytes.get(i + 1) == Some(&b'\n') {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    b'\n' => {
                        stripped = true;
                        out.push(b' ');
                        i += 1;
                    }
                    b => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            (out, stripped)
        }
    }

    /// Sends UTF-8 text input to the PTY.
    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.send_bytes(text.as_bytes())
    }

    /// Safely pastes clipboard text respecting DEC private mode `?2004`.
    /// Returns `true` if control/newline bytes or bracketed-paste end markers were stripped.
    pub fn send_paste(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let bracketed = self
            .screen
            .lock()
            .is_ok_and(|s| s.bracketed_paste());
        let (bytes, sanitized) = Self::format_paste_bytes(text, bracketed);
        let _ = self.send_bytes(&bytes);
        sanitized
    }

    /// Translates and sends an `egui::Key` press to the PTY. Returns `true` if handled.
    pub fn send_key(&mut self, key: egui::Key, mods: egui::Modifiers) -> bool {
        let Some(bytes) = translate_egui_key(key, mods) else {
            return false;
        };
        self.send_bytes(&bytes).is_ok()
    }

    /// Returns `true` if the shell is idle at a prompt (no foreground child process running).
    pub fn is_shell_idle(&self) -> bool {
        if self.exited.load(Ordering::Acquire) {
            return false;
        }
        let Ok(guard) = self.master_write.lock() else {
            return false;
        };
        let Some(ref writer) = *guard else {
            return false;
        };

        // 1. Check foreground process group of the PTY via TIOCGPGRP.
        // When a foreground job (vim, htop, sleep, etc.) is active in a job-control shell,
        // fg_pgrp differs from the shell's own PID/PGID.
        let mut fg_pgrp: libc::pid_t = 0;
        let rc = unsafe { libc::ioctl(writer.as_raw_fd(), libc::TIOCGPGRP, &mut fg_pgrp) };
        drop(guard);
        if rc == 0 && fg_pgrp > 0 && fg_pgrp != self.child_pid {
            return false;
        }

        // 2. Also verify via /proc/<pid>/task/<pid>/children (handles non-job-control shells
        // like `/bin/sh` where child processes share the shell's process group).
        let children_path = format!("/proc/{}/task/{}/children", self.child_pid, self.child_pid);
        if let Ok(children) = fs::read_to_string(children_path)
            && !children.trim().is_empty()
        {
            return false;
        }

        // 3. Check /proc/<pid>/stat state is not Zombie/Dead/Stopped.
        if let Some(state) = read_proc_state(self.child_pid)
            && !matches!(state, 'S' | 'I')
        {
            return false;
        }

        true
    }

    /// Records that the shell's observed CWD is now `dir` (e.g. after `PTY -> Pane` follow),
    /// so navigating the file pane back to an earlier folder will cleanly `cd` the PTY back.
    pub fn note_synced_dir(&mut self, dir: &Path) {
        self.last_synced_dir = Some(dir.to_path_buf());
    }

    /// Safely navigates the embedded shell to `dir` ONLY when the shell is idle at a prompt.
    /// Returns `true` if a `cd` command was sent.
    pub fn sync_to_dir(&mut self, dir: &Path) -> bool {
        if !dir.is_dir() || crate::fs_ops::is_gvfs_path(dir) {
            return false;
        }
        if self.last_synced_dir.as_deref() == Some(dir) {
            return false;
        }
        if self.poll_cwd().as_deref() == Some(dir) {
            self.last_synced_dir = Some(dir.to_path_buf());
            return false;
        }
        if !self.is_shell_idle() {
            return false;
        }
        let Some(cmd) = build_sync_cd_command_for_shell(dir, self.is_fish) else {
            return false;
        };
        if self.send_bytes(&cmd).is_ok() {
            self.last_synced_dir = Some(dir.to_path_buf());
            true
        } else {
            false
        }
    }

    /// Polls the current working directory of the embedded shell via `/proc/<pid>/cwd`,
    /// falling back to the last OSC-7 directory reported by the shell.
    pub fn poll_cwd(&self) -> Option<PathBuf> {
        let proc_cwd = PathBuf::from(format!("/proc/{}/cwd", self.child_pid));
        if let Ok(target) = fs::read_link(&proc_cwd)
            && target.is_dir()
        {
            return Some(target);
        }
        self.screen
            .lock()
            .ok()
            .and_then(|s| s.osc7_cwd().map(Path::to_path_buf))
            .filter(|p| p.is_dir())
    }
}

impl Drop for TerminalPanel {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);

        // Check if child already exited & was reaped before sending any signal (avoids PID-reuse SIGHUP).
        if let Some(child) = self.child.as_mut()
            && let Ok(Some(_)) = child.try_wait()
        {
            self.exited.store(true, Ordering::Release);
            self.child = None;
            self.child_pid = -1;
        }

        // Send SIGHUP to the child's entire process group only while the child is still live.
        if self.child_pid > 0 && self.child.is_some() {
            unsafe {
                libc::kill(-self.child_pid, libc::SIGHUP);
            }
        }

        // Drop writer fd first to signal EOF on slave side.
        if let Ok(mut guard) = self.master_write.lock() {
            guard.take();
        }

        // Join reader thread (bounded by 50ms poll timeout -> never deadlocks).
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }

        // Reap child process with bounded wait, escalating to SIGKILL if stuck.
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(300);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        if self.child_pid > 0 {
                            unsafe {
                                libc::kill(-self.child_pid, libc::SIGKILL);
                            }
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            self.child_pid = -1;
        }
    }
}

fn read_proc_state(pid: i32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 2..)?;
    after.chars().next()
}

pub(super) fn write_all_pty_fd(raw_fd: RawFd, data: &[u8], shutdown: &AtomicBool) -> io::Result<()> {
    let deadline = Instant::now() + PTY_WRITE_TIMEOUT;
    let mut written = 0usize;
    while written < data.len() {
        let rc = unsafe {
            libc::write(
                raw_fd,
                data[written..].as_ptr().cast(),
                data.len() - written,
            )
        };
        if rc > 0 {
            written += rc as usize;
        } else if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "PTY write returned 0"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                if shutdown.load(Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "PTY shutting down"));
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "PTY write timed out"));
                };
                if rem.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "PTY write timed out"));
                }
                let timeout_ms = rem.as_millis().clamp(1, 50) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let prc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if prc < 0 {
                    let perr = io::Error::last_os_error();
                    if perr.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(perr);
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PTY closed or errored during write",
                    ));
                }
                if prc == 0 && Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "PTY write timed out"));
                }
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

fn pty_reader_loop(
    master_fd: OwnedFd,
    master_write: Arc<Mutex<Option<fs::File>>>,
    screen: Arc<Mutex<TerminalScreen>>,
    shutdown: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    repaint_ctx: Option<egui::Context>,
) {
    let raw_fd = master_fd.as_raw_fd();
    let mut buf = [0u8; 4096];

    while !shutdown.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if poll_rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if poll_rc == 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let replies = if let Ok(mut scr) = screen.lock() {
                    scr.process_bytes(&buf[..n as usize]);
                    scr.drain_replies()
                } else {
                    Vec::new()
                };
                if !replies.is_empty()
                    && let Ok(guard) = master_write.lock()
                    && let Some(ref writer) = *guard
                {
                    let _ = write_all_pty_fd(writer.as_raw_fd(), &replies, &shutdown);
                }
                if let Some(ref ctx) = repaint_ctx {
                    ctx.request_repaint();
                }
            } else if n == 0 {
                exited.store(true, Ordering::Release);
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                // EIO on Linux PTY master indicates the slave side closed (shell exited).
                exited.store(true, Ordering::Release);
                break;
            }
        }
        if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
            && (pfd.revents & libc::POLLIN) == 0
        {
            exited.store(true, Ordering::Release);
            break;
        }
    }
}
} // mod unix_panel

#[cfg(unix)]
pub use unix_panel::TerminalPanel;

#[cfg(not(unix))]
pub struct TerminalPanel {
    screen: Arc<Mutex<TerminalScreen>>,
    last_synced_dir: Option<PathBuf>,
    cols: u16,
    rows: u16,
}

#[cfg(not(unix))]
impl TerminalPanel {
    pub fn spawn(
        start_dir: &Path,
        cols: u16,
        rows: u16,
        _repaint_ctx: Option<egui::Context>,
    ) -> Result<Self, String> {
        let cols = cols.max(2);
        let rows = rows.max(2);
        let mut scr = TerminalScreen::new(cols as usize, rows as usize);
        scr.process_bytes(
            b"Embedded PTY terminal is available on Linux/Unix.\r\nUse Pop Out (Shift+F4) for Windows Terminal / PowerShell, or use the Command Drawer tab.\r\n",
        );
        Ok(Self {
            screen: Arc::new(Mutex::new(scr)),
            last_synced_dir: Some(start_dir.to_path_buf()),
            cols,
            rows,
        })
    }

    pub fn screen(&self) -> &Arc<Mutex<TerminalScreen>> {
        &self.screen
    }

    pub fn is_alive(&mut self) -> bool {
        true
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(2);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        if let Ok(mut scr) = self.screen.lock() {
            scr.resize(cols as usize, rows as usize);
        }
    }

    pub fn send_bytes(&mut self, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }

    pub fn send_text(&mut self, _text: &str) -> io::Result<()> {
        Ok(())
    }

    pub fn send_paste(&mut self, _text: &str) -> bool {
        false
    }

    pub fn send_key(&mut self, _key: egui::Key, _mods: egui::Modifiers) -> bool {
        false
    }

    pub fn is_shell_idle(&self) -> bool {
        true
    }

    pub fn note_synced_dir(&mut self, dir: &Path) {
        self.last_synced_dir = Some(dir.to_path_buf());
    }

    pub fn sync_to_dir(&mut self, dir: &Path) -> bool {
        self.last_synced_dir = Some(dir.to_path_buf());
        false
    }

    pub fn poll_cwd(&self) -> Option<PathBuf> {
        self.last_synced_dir.clone()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use super::unix_panel::write_all_pty_fd;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-term-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn vt100_sgr_colors_attrs_and_cursor_erase() {
        let mut scr = TerminalScreen::new(20, 4);

        // SGR 16-color, bold, dim, inverse, 256-color, and truecolor
        scr.process_bytes(b"\x1b[1;31mRed\x1b[0m \x1b[38;5;208mOrg\x1b[0m \x1b[48;2;10;20;30;7mRGB\x1b[0m");
        assert_eq!(scr.row_text(0), "Red Org RGB");
        let row0 = &scr.visible_rows()[0];
        assert!(row0[0].attrs.bold);
        assert_eq!(row0[0].attrs.fg, TermColor::Indexed(1));
        assert_eq!(row0[4].attrs.fg, TermColor::Indexed(208));
        assert_eq!(row0[8].attrs.bg, TermColor::Rgb(10, 20, 30));
        assert!(row0[8].attrs.inverse);

        // Cursor movement + erase to end of line (\x1b[K)
        scr.process_bytes(b"\r\nHello World\x1b[6D\x1b[K");
        assert_eq!(scr.row_text(1), "Hello");

        // CR + overwrite + BS + TAB
        scr.process_bytes(b"\r\nAB\x08C\tZ");
        assert_eq!(scr.row_text(2), "AC      Z");

        // Erase entire display (\x1b[2J) + cursor home (\x1b[H)
        scr.process_bytes(b"\x1b[2J\x1b[HClean");
        assert_eq!(scr.row_text(0), "Clean");
        assert_eq!(scr.row_text(1), "");
        assert_eq!(scr.cursor(), (0, 5));
    }

    #[test]
    fn vt100_scrollback_osc_title_osc7_and_alt_screen() {
        let mut scr = TerminalScreen::with_scrollback(20, 2, 3);
        scr.process_bytes(b"line1\r\nline2\r\nline3\r\nline4\r\nline5");
        // Scrollback capped at 3 lines
        assert_eq!(scr.scrollback_len(), 3);
        assert_eq!(scr.row_text(0), "line4");
        assert_eq!(scr.row_text(1), "line5");

        // OSC title and OSC-7 CWD
        scr.process_bytes(b"\x1b]2;My Terminal\x07");
        assert_eq!(scr.title(), "My Terminal");
        scr.process_bytes(b"\x1b]7;file://localhost/tmp/My%20Folder\x1b\\");
        assert_eq!(scr.osc7_cwd(), Some(Path::new("/tmp/My Folder")));

        // Alt screen preserves main grid
        scr.process_bytes(b"\x1b[?1049hVIM_VIEW\x1b[?1049l");
        assert!(!scr.is_alt_screen());
        assert_eq!(scr.row_text(0), "line4");
        assert_eq!(scr.row_text(1), "line5");
    }

    #[test]
    fn single_quote_escaping_and_key_translation() {
        let cmd = build_sync_cd_command(Path::new("/tmp/-weird 'dir'")).unwrap();
        assert_eq!(cmd, b"\x15 cd -- '/tmp/-weird '\\''dir'\\'''\n");
        let cmd_dollar = build_sync_cd_command(Path::new("/tmp/it's a $test")).unwrap();
        assert_eq!(cmd_dollar, b"\x15 cd -- '/tmp/it'\\''s a $test'\n");

        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(translate_egui_key(egui::Key::C, ctrl), Some(vec![0x03]));
        assert_eq!(translate_egui_key(egui::Key::D, ctrl), Some(vec![0x04]));
        assert_eq!(translate_egui_key(egui::Key::L, ctrl), Some(vec![0x0C]));
        assert_eq!(
            translate_egui_key(egui::Key::ArrowUp, egui::Modifiers::NONE),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            translate_egui_key(egui::Key::Home, egui::Modifiers::NONE),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            translate_egui_key(egui::Key::End, egui::Modifiers::NONE),
            Some(b"\x1b[F".to_vec())
        );
    }

    #[test]
    fn pty_smoke_echo_cd_sync_and_clean_drop() {
        let dir = unique_temp_dir("pty");
        let sub = dir.join("sub folder's");
        fs::create_dir_all(&sub).unwrap();
        let canon_sub = fs::canonicalize(&sub).unwrap();

        let mut panel =
            TerminalPanel::spawn_program("/bin/sh", &[], &dir, 80, 24, None).expect("spawn pty");

        // Wait briefly for shell to settle at prompt
        let idle_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < idle_deadline && !panel.is_shell_idle() {
            thread::sleep(Duration::from_millis(20));
        }

        // Echo test
        panel.send_text("echo NAUTIX_PTY_OK\n").expect("send echo");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_echo = false;
        while Instant::now() < deadline {
            let text = panel.screen().lock().unwrap().all_text();
            if text.contains("NAUTIX_PTY_OK") {
                saw_echo = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_echo, "expected PTY output to contain NAUTIX_PTY_OK");

        // Resize test
        panel.resize(100, 30);
        assert_eq!(panel.size(), (100, 30));

        // Bidirectional CWD sync test
        let sync_deadline = Instant::now() + Duration::from_secs(3);
        let mut synced = false;
        while Instant::now() < sync_deadline {
            if panel.sync_to_dir(&canon_sub) {
                synced = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(synced, "sync_to_dir should send cd when shell is idle");

        let cwd_deadline = Instant::now() + Duration::from_secs(3);
        let mut matched_cwd = false;
        while Instant::now() < cwd_deadline {
            if panel.poll_cwd().as_deref() == Some(canon_sub.as_path()) {
                matched_cwd = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            matched_cwd,
            "poll_cwd should observe {:?}, got {:?}",
            canon_sub,
            panel.poll_cwd()
        );

        // Clean drop must return promptly without deadlocking
        let drop_start = Instant::now();
        drop(panel);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "TerminalPanel::drop must not deadlock"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_sync_cd_rejects_control_bytes_and_reaped_child_clears_pid() {
        // Critical #1: every ASCII control byte that could escape quotes in a PTY line discipline
        // (Ctrl+C, Ctrl+U, LF, CR, ESC, DEL, NUL) must be rejected.
        for bad in [
            "/tmp/evil\x03touch /tmp/pwned",
            "/tmp/evil\x15touch /tmp/pwned\n",
            "/tmp/evil\ntouch /tmp/pwned",
            "/tmp/evil\rtouch /tmp/pwned",
            "/tmp/evil\x1b[2J",
            "/tmp/evil\x7fdir",
            "/tmp/evil\0dir",
        ] {
            assert!(
                build_sync_cd_command(Path::new(bad)).is_none(),
                "must reject control-byte path: {:?}",
                bad
            );
        }
        // Safe paths with spaces, quotes, and Unicode remain accepted
        let ok = build_sync_cd_command(Path::new("/tmp/o'brien 日本語/dir")).unwrap();
        assert!(ok.starts_with(b"\x15 cd -- '"));

        // Important #1: once shell exits and is reaped by is_alive(), child & child_pid are cleared
        // so Drop cannot send SIGHUP to a recycled PID.
        let tmp = std::env::temp_dir();
        let mut panel =
            TerminalPanel::spawn_program("/bin/sh", &[], &tmp, 80, 24, None).expect("spawn PTY");
        let idle_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < idle_deadline && !panel.is_shell_idle() {
            thread::sleep(Duration::from_millis(20));
        }
        panel.send_text("exit\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !panel.is_alive() && panel.child.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!panel.is_alive(), "shell should exit after exit command");
        assert!(panel.child.is_none());
        assert_eq!(panel.child_pid, -1);
    }

    #[test]
    fn vt100_device_attribute_and_cursor_status_replies() {
        let mut scr = TerminalScreen::new(80, 24);

        // Primary Device Attributes (CSI c and CSI 0 c)
        scr.process_bytes(b"\x1b[c");
        assert_eq!(scr.drain_replies(), b"\x1b[?1;2c");
        scr.process_bytes(b"\x1b[0c");
        assert_eq!(scr.drain_replies(), b"\x1b[?1;2c");

        // Secondary Device Attributes (CSI > c and CSI > 0 c)
        scr.process_bytes(b"\x1b[>c");
        assert_eq!(scr.drain_replies(), b"\x1b[>0;276;0c");
        scr.process_bytes(b"\x1b[>0c");
        assert_eq!(scr.drain_replies(), b"\x1b[>0;276;0c");

        // Private '>' SGR-like sequences (e.g. modifyOtherKeys CSI > 4;2m) must not mutate attrs
        scr.process_bytes(b"\x1b[>4;2mX");
        assert!(scr.drain_replies().is_empty());
        assert!(!scr.visible_rows()[0][0].attrs.underline);
        assert!(!scr.visible_rows()[0][0].attrs.dim);

        // Device Status Report (CSI 5 n -> OK)
        scr.process_bytes(b"\x1b[5n");
        assert_eq!(scr.drain_replies(), b"\x1b[0n");

        // Cursor Position Report (CSI 6 n -> 1-based row;col)
        scr.process_bytes(b"\x1b[5;10H\x1b[6n");
        assert_eq!(scr.drain_replies(), b"\x1b[5;10R");

        // Private `<` / `=` prefixes (DA3, Kitty keyboard protocol) must NOT trigger DA1 or SCORC
        scr.process_bytes(b"\x1b[=0c\x1b[=c\x1b[=1u\x1b[<u");
        assert!(scr.drain_replies().is_empty());
        assert_eq!(
            scr.cursor(),
            (4, 9),
            "Kitty keyboard CSI =1u / CSI <u must not reset cursor via SCORC"
        );

        // Malformed parameter bytes (`:`), multi-param, and intermediate-byte CSI sequences must NOT emit DA/DSR replies
        scr.process_bytes(b"\x1b[0:1c\x1b[:::c\x1b[0;1c\x1b[5;6n\x1b[0!c\x1b[2 q");
        assert!(scr.drain_replies().is_empty());
        assert_eq!(scr.cursor(), (4, 9));

        // Huge usize::MAX CSI parameters must saturate without overflow-panicking
        scr.process_bytes(b"\x1b[18446744073709551615B");
        assert_eq!(scr.cursor(), (23, 9));
        scr.process_bytes(b"\x1b[18446744073709551615C");
        assert_eq!(scr.cursor(), (23, 79));
        scr.process_bytes(b"\x1b[18446744073709551615E");
        assert_eq!(scr.cursor(), (23, 0));

        // VT query flood must cap pending_replies at MAX_PENDING_REPLIES_BYTES (4096)
        let flood = b"\x1b[c".repeat(1000);
        scr.process_bytes(&flood);
        let drained = scr.drain_replies();
        assert!(!drained.is_empty());
        assert!(
            drained.len() <= MAX_PENDING_REPLIES_BYTES,
            "pending_replies exceeded cap: {}",
            drained.len()
        );
    }

    #[test]
    fn write_all_pty_fd_times_out_cleanly_on_full_nonblocking_pipe() {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_nonblock(write_fd.as_raw_fd());

        // Fill kernel pipe buffer until EAGAIN
        let chunk = [b'x'; 4096];
        loop {
            let rc = unsafe {
                libc::write(write_fd.as_raw_fd(), chunk.as_ptr().cast(), chunk.len())
            };
            if rc <= 0 {
                break;
            }
        }

        let shutdown = AtomicBool::new(false);
        let start = Instant::now();
        let err = write_all_pty_fd(write_fd.as_raw_fd(), b"blocked", &shutdown)
            .expect_err("write to full pipe must time out");
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_secs(1),
            "write_all_pty_fd must return promptly after PTY_WRITE_TIMEOUT, took {elapsed:?}"
        );
        drop(read_fd);
    }

    #[test]
    fn pty_fish_or_sh_vt_query_smoke_and_bidirectional_sync() {
        let dir = unique_temp_dir("fish-sync");
        let sub = dir.join("pty_sub");
        fs::create_dir_all(&sub).unwrap();
        let canon_dir = fs::canonicalize(&dir).unwrap();
        let canon_sub = fs::canonicalize(&sub).unwrap();

        // Exercise real fish if installed on host (catches VT DA1/CPR startup hang), else /bin/sh
        let shell = if Path::new("/usr/bin/fish").is_file() {
            "/usr/bin/fish"
        } else {
            "/bin/sh"
        };
        let mut panel =
            TerminalPanel::spawn_program(shell, &[], &canon_dir, 80, 24, None).expect("spawn shell");

        // Wait for shell to become idle (fish blocks here indefinitely if DA1 isn't answered)
        let idle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < idle_deadline && !panel.is_shell_idle() {
            thread::sleep(Duration::from_millis(25));
        }

        // Verify prompt renders & command executes without hanging
        panel.send_text("echo FISH_PTY_READY_42\n").expect("send cmd");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_marker = false;
        while Instant::now() < deadline {
            if panel.screen().lock().unwrap().all_text().contains("FISH_PTY_READY_42") {
                saw_marker = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            saw_marker,
            "{shell} PTY failed to execute command (possible VT DA1/DSR hang); screen={:?}",
            panel.screen().lock().unwrap().all_text()
        );

        // Regression test for Bug #3: PTY `cd` into subdir -> app calls note_synced_dir(sub)
        // -> navigating Up back to canon_dir MUST send `cd` back instead of skipping as stale!
        panel
            .send_text(&format!("cd '{}'\n", canon_sub.display()))
            .expect("send cd");
        let sub_deadline = Instant::now() + Duration::from_secs(5);
        let mut in_sub = false;
        while Instant::now() < sub_deadline {
            if panel.poll_cwd().as_deref() == Some(canon_sub.as_path()) {
                in_sub = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(in_sub, "shell should cd into {:?}", canon_sub);

        panel.note_synced_dir(&canon_sub);

        let back_deadline = Instant::now() + Duration::from_secs(5);
        let mut sent_back = false;
        while Instant::now() < back_deadline {
            if panel.sync_to_dir(&canon_dir) {
                sent_back = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            sent_back,
            "sync_to_dir back to initial dir must succeed after note_synced_dir"
        );

        let cwd_deadline = Instant::now() + Duration::from_secs(5);
        let mut returned_home = false;
        while Instant::now() < cwd_deadline {
            if panel.poll_cwd().as_deref() == Some(canon_dir.as_path()) {
                returned_home = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            returned_home,
            "PTY should return to {:?}, got {:?}",
            canon_dir,
            panel.poll_cwd()
        );

        drop(panel);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fish_sync_cd_osc7_validation_osc_esc_interrupt_and_truncated_utf8() {
        // Fish single-quote escaping must double `\` and escape `'` as `\'`.
        let fish_cmd =
            build_sync_cd_command_for_shell(Path::new(r"/tmp/a\b'c"), true).unwrap();
        assert_eq!(fish_cmd, br#" cd -- '/tmp/a\\b\'c'"#.iter().copied().fold(vec![0x15], |mut v, b| { v.push(b); v }).into_iter().chain(std::iter::once(b'\n')).collect::<Vec<u8>>());
        assert!(is_fish_shell_program("/usr/bin/fish"));
        assert!(!is_fish_shell_program("/bin/bash"));

        // OSC-7 must reject foreign hosts and malformed `%+1`, while accepting empty/localhost/local host.
        assert_eq!(
            parse_osc7_uri("file:///tmp/dir%20one"),
            Some(PathBuf::from("/tmp/dir one"))
        );
        assert_eq!(
            parse_osc7_uri("file://localhost/tmp/ok"),
            Some(PathBuf::from("/tmp/ok"))
        );
        assert!(parse_osc7_uri("file://evil.example/etc").is_none());
        assert!(parse_osc7_uri("file://localhost/tmp/%+1").is_none());
        if let Some(host) = local_hostname() {
            assert_eq!(
                parse_osc7_uri(&format!("file://{host}/tmp/local")),
                Some(PathBuf::from("/tmp/local"))
            );
        }
        assert_eq!(strip_windows_uri_leading_slash("/C:/Users/me"), "C:/Users/me");
        assert_eq!(strip_windows_uri_leading_slash("/tmp/unix"), "/tmp/unix");

        // OSC interrupted by `ESC [` must dispatch the CSI sequence rather than swallowing it.
        let mut scr = TerminalScreen::new(20, 4);
        scr.process_bytes(b"\x1b]0;title\x1b[31mHi");
        assert_eq!(scr.row_text(0), "Hi");
        assert_eq!(scr.visible_rows()[0][0].attrs.fg, TermColor::Indexed(1));

        // Truncated UTF-8 lead byte followed by ASCII or invalid continuation emits U+FFFD.
        let mut scr2 = TerminalScreen::new(20, 4);
        scr2.process_bytes(&[0xC3, b'A']);
        assert_eq!(scr2.row_text(0), "\u{FFFD}A");
        scr2.process_bytes(&[0xE0, 0x80, b'B']);
        assert_eq!(scr2.row_text(0), "\u{FFFD}A\u{FFFD}B");
    }

    #[test]
    fn vt100_bracketed_paste_mode_and_sanitization() {
        let mut scr = TerminalScreen::new(20, 4);
        assert!(!scr.bracketed_paste());

        scr.process_bytes(b"\x1b[?2004h");
        assert!(scr.bracketed_paste());

        scr.process_bytes(b"\x1b[?2004l");
        assert!(!scr.bracketed_paste());

        scr.process_bytes(b"\x1b[?2004h\x1bc");
        assert!(
            !scr.bracketed_paste(),
            "RIS hard reset must clear DEC private mode ?2004"
        );

        let (wrapped, sanitized) = TerminalPanel::format_paste_bytes("echo hi\n", true);
        assert!(!sanitized);
        assert_eq!(wrapped, b"\x1b[200~echo hi\n\x1b[201~");

        // Strip embedded and nested bracketed-paste end markers so pasted text cannot escape.
        let (safe_nested, stripped_nested) =
            TerminalPanel::format_paste_bytes("a\x1b[\x1b[201~201~b", true);
        assert!(stripped_nested);
        assert_eq!(safe_nested, b"\x1b[200~ab\x1b[201~");

        // Non-bracketed paste strips ESC and collapses CRLF/CR/LF to single spaces.
        let (clean, clean_sanitized) = TerminalPanel::format_paste_bytes("ls -la", false);
        assert!(!clean_sanitized);
        assert_eq!(clean, b"ls -la");

        let (flat, flat_sanitized) =
            TerminalPanel::format_paste_bytes("echo 1\r\necho 2\n\x1b[31mhi\rbye", false);
        assert!(flat_sanitized);
        assert_eq!(flat, b"echo 1 echo 2 [31mhi bye");

        // Cover trailing CR at EOF, empty inputs, and single end-marker edge cases.
        let (trailing_cr, trailing_sanitized) = TerminalPanel::format_paste_bytes("abc\r", false);
        assert!(trailing_sanitized);
        assert_eq!(trailing_cr, b"abc ");
        let (only_lf, lf_sanitized) = TerminalPanel::format_paste_bytes("\n", false);
        assert!(lf_sanitized);
        assert_eq!(only_lf, b" ");
        let (only_esc, esc_sanitized) = TerminalPanel::format_paste_bytes("\x1b", false);
        assert!(esc_sanitized);
        assert_eq!(only_esc, b"");
        let (empty_plain, empty_plain_s) = TerminalPanel::format_paste_bytes("", false);
        assert!(!empty_plain_s);
        assert_eq!(empty_plain, b"");
        let (empty_b, empty_bs) = TerminalPanel::format_paste_bytes("", true);
        assert!(!empty_bs);
        assert_eq!(empty_b, b"\x1b[200~\x1b[201~");
    }

    #[test]
    fn vt100_blank_with_bg_preserves_color_across_erase_edit_and_scroll() {
        let mut scr = TerminalScreen::new(10, 4);
        scr.process_bytes(b"ABCDEFGHIJ\r\n0123456789\r\nabcdefghij\r\n!@#$%^&*()");
        // Set 256-color red background (index 196)
        scr.process_bytes(b"\x1b[48;5;196m");

        // Erase in Line (EL 2) at row 1
        scr.process_bytes(b"\x1b[2;3H\x1b[2K");
        assert!(
            scr.visible_rows()[1]
                .iter()
                .all(|c| c.ch == ' ' && c.attrs.bg == TermColor::Indexed(196)),
            "EL 2 must preserve active background color"
        );

        // Erase in Display (ED 2)
        scr.process_bytes(b"\x1b[2J");
        assert!(
            scr.visible_rows()
                .iter()
                .flat_map(|r| r.iter())
                .all(|c| c.ch == ' ' && c.attrs.bg == TermColor::Indexed(196)),
            "ED 2 must preserve active background color"
        );

        // Insert/Delete/Erase chars and Scroll Up/Down preserve active background color
        scr.process_bytes(b"\x1b[1;1HXY\x1b[1;1H\x1b[1@\x1b[1P\x1b[1X\x1b[1S\x1b[1T");
        assert_eq!(scr.visible_rows()[0][0].attrs.bg, TermColor::Indexed(196));
        assert_eq!(scr.visible_rows()[3][0].attrs.bg, TermColor::Indexed(196));
        assert_eq!(scr.visible_rows()[0][9].attrs.bg, TermColor::Indexed(196));

        // Cover DECSTBM, IL, DL, ED 0/1/3, EL 0/1, resize, alt-screen enter/exit, DCS, and charset ESC.
        scr.process_bytes(b"\x1b[2;3r\x1b[2;1H\x1b[1L\x1b[1M\x1b[r");
        scr.process_bytes(b"\x1b[2;2H\x1b[0K\x1b[1K\x1b[0J\x1b[1J\x1b[3J");
        scr.process_bytes(b"\x1b(B\x1bPq#0;2;0;0;0\x1b\\");
        scr.process_bytes(b"\x1b[?1049hALT\x1b[?1049l");
        scr.resize(6, 3);
        assert_eq!(scr.cols, 6);
        assert_eq!(scr.rows, 3);
        scr.resize(12, 5);
        assert_eq!(scr.cols, 12);
        assert_eq!(scr.rows, 5);
    }
}
