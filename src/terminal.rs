use crate::theme::ThemeId;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, GridCell, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct EventProxy {
    pub title: Arc<Mutex<Option<String>>>,
    /// Pending OSC 10/11/12 color queries: (color index, reply formatter).
    /// The formatter turns a theme RGB into the exact response sequence
    /// (it preserves the query's terminator, BEL or ST).
    pub color_requests: Arc<Mutex<Vec<(usize, Arc<dyn Fn(Rgb) -> String + Sync + Send>)>>>,
}

impl EventProxy {
    pub fn new() -> Self {
        Self {
            title: Arc::new(Mutex::new(None)),
            color_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn take_color_requests(
        &self,
    ) -> Vec<(usize, Arc<dyn Fn(Rgb) -> String + Sync + Send>)> {
        self.color_requests
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(t) => {
                if let Ok(mut guard) = self.title.lock() {
                    *guard = Some(t);
                }
            }
            // OSC 10/11/12 queries. Previously these were silently
            // dropped, so apps that ask "is this a dark terminal?"
            // never got an answer and assumed dark — which is why
            // AI TUIs painted dark backgrounds on our light theme.
            Event::ColorRequest(index, format) => {
                if let Ok(mut guard) = self.color_requests.lock() {
                    guard.push((index, format));
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub fn to_u32(self) -> u32 {
        ((self.r as u32) << 24)
            | ((self.g as u32) << 16)
            | ((self.b as u32) << 8)
            | (self.a as u32)
    }
}

#[derive(Clone, Debug)]
pub struct RenderRun {
    pub text: String,
    pub start_col: usize,
    pub cell_count: usize,
    pub fg: RgbaColor,
    pub bg: RgbaColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Debug)]
pub struct RenderRow {
    pub row_idx: usize,
    pub runs: Vec<RenderRun>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermSearchMatch {
    /// Grid line index in alacritty_terminal coordinates:
    /// `-(history_size as i32) .. (rows as i32)`.
    /// Visible screen row = `line + display_offset as i32`.
    pub line: i32,
    /// Inclusive start column.
    pub start_col: usize,
    /// Exclusive end column (width in cells = `end_col - start_col`).
    pub end_col: usize,
}

#[derive(Clone, Debug)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub lines: Vec<RenderRow>,
    pub cursor_col: usize,
    pub cursor_row: usize,
    pub cursor_visible: bool,
    pub display_offset: usize,
    pub app_cursor: bool,
    pub alt_screen: bool,
    pub bracketed_paste: bool,
    pub title: Option<String>,
}

pub struct TermEngine {
    term: Term<EventProxy>,
    processor: Processor,
    proxy: EventProxy,
    cols: usize,
    rows: usize,
    /// Rows pulled back from scrollback into view after a resize reflow.
    /// alacritty anchors the viewport to the bottom, so a column shrink
    /// that wraps a long line pushes the line's first half into history
    /// even when the viewport has empty rows below the cursor — the
    /// table's ─── row then shows only its tail. The pin is a
    /// display_offset that shows those rows again; it is dropped as soon
    /// as new output scrolls the grid, or the user scrolls / types.
    pinned_offset: usize,
}

impl TermEngine {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(10);
        let rows = rows.max(4);
        let proxy = EventProxy::new();
        let config = Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Term::new(config, &TermSize { cols, rows }, proxy.clone());
        Self {
            term,
            processor: Processor::new(),
            proxy,
            cols,
            rows,
            pinned_offset: 0,
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        let history_before = self.term.grid().history_size();
        self.processor.advance(&mut self.term, bytes);
        // New output that scrolls the grid makes the resize pin stale:
        // drop it so the viewport tracks the newest output again.
        if self.pinned_offset > 0 && self.term.grid().history_size() > history_before {
            self.pinned_offset = 0;
            self.term.scroll_display(Scroll::Bottom);
        }
    }

    /// Drain OSC 10/11/12 color queries produced while feeding bytes.
    pub fn take_color_requests(
        &mut self,
    ) -> Vec<(usize, Arc<dyn Fn(Rgb) -> String + Sync + Send>)> {
        self.proxy.take_color_requests()
    }

    pub fn resize(&mut self, cols: usize, rows: usize) -> bool {
        let cols = cols.max(10);
        let rows = rows.max(4);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        let history_before = self.term.grid().history_size();
        self.term.resize(TermSize { cols, rows });
        let history_after = self.term.grid().history_size();
        // Reflow on a shrink can push wrapped lines into scrollback even
        // when the viewport has empty rows below the cursor. Pull those
        // rows back into view, but only as far as the empty rows at the
        // bottom allow — a full screen keeps the old behavior exactly.
        let pushed = history_after.saturating_sub(history_before);
        let empty = self.trailing_empty_rows();
        // The pin must also keep the cursor inside the viewport: the
        // cursor usually sits on the first empty row below the content,
        // so it caps the pin even tighter than the empty-row count.
        let cursor_line = self.term.renderable_content().cursor.point.line.0;
        let room = empty.min((self.rows as i32 - 1 - cursor_line).max(0) as usize);
        self.pinned_offset = self.pinned_offset.min(history_after);
        self.pinned_offset = (self.pinned_offset + pushed).min(room).min(history_after);
        self.apply_pinned_offset();
        true
    }

    /// Visually-empty rows at the bottom of the natural viewport.
    fn trailing_empty_rows(&self) -> usize {
        let grid = self.term.grid();
        let mut n = 0;
        for line in (0..self.rows).rev() {
            let row = &grid[Line(line as i32)];
            let blank = (0..self.cols).all(|c| row[Column(c)].is_empty());
            if blank {
                n += 1;
            } else {
                break;
            }
        }
        n
    }

    fn apply_pinned_offset(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
        if self.pinned_offset > 0 {
            self.term.scroll_display(Scroll::Delta(self.pinned_offset as i32));
        }
    }

    pub fn scroll(&mut self, delta_lines: i32) {
        if delta_lines != 0 {
            // The user took over the scroll position; the resize pin
            // no longer applies.
            self.pinned_offset = 0;
            self.term.scroll_display(Scroll::Delta(delta_lines));
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.pinned_offset = 0;
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Scroll the viewport so `grid_line` (in alacritty grid coordinates,
    /// `-(history_size as i32) .. (rows as i32)`) is centered vertically.
    pub fn scroll_to_grid_line(&mut self, grid_line: i32) {
        let history = self.term.grid().history_size() as i32;
        let target_row = (self.rows / 2) as i32;
        let desired_offset = (target_row - grid_line).clamp(0, history);
        self.pinned_offset = 0;
        self.term.scroll_display(Scroll::Bottom);
        if desired_offset > 0 {
            self.term.scroll_display(Scroll::Delta(desired_offset));
        }
    }

    /// Search the entire terminal buffer (scrollback history + active screen)
    /// for `query`. Returns matches ordered oldest-to-newest (top-to-bottom),
    /// capped at 10,000 matches. Returns `Err` only when `use_regex` is true
    /// and the pattern fails to compile.
    pub fn search_all(
        &self,
        query: &str,
        case_sensitive: bool,
        use_regex: bool,
    ) -> Result<Vec<TermSearchMatch>, String> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = if use_regex {
            query.to_string()
        } else {
            regex::escape(query)
        };
        let re = regex::RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| e.to_string())?;

        const MAX_MATCHES: usize = 10_000;
        let grid = self.term.grid();
        let history = grid.history_size() as i32;
        let mut matches = Vec::new();
        let mut line_text = String::with_capacity(self.cols * 2);
        // Parallel array of (byte_offset, col, cell_width) for each char in `line_text`.
        let mut char_map: Vec<(usize, usize, usize)> = Vec::with_capacity(self.cols);

        for line_idx in -history..(self.rows as i32) {
            let row = &grid[Line(line_idx)];
            line_text.clear();
            char_map.clear();
            let mut last_non_space_byte = 0usize;
            for col in 0..self.cols {
                let cell = &row[Column(col)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                let byte_off = line_text.len();
                let ch = cell.c;
                line_text.push(ch);
                char_map.push((byte_off, col, width));
                if ch != ' ' && ch != '\0' {
                    last_non_space_byte = line_text.len();
                }
            }
            if last_non_space_byte == 0 {
                continue;
            }
            let trimmed = &line_text[..last_non_space_byte];
            for m in re.find_iter(trimmed) {
                if m.start() == m.end() {
                    continue;
                }
                let start_idx = char_map
                    .binary_search_by_key(&m.start(), |&(b, _, _)| b)
                    .unwrap_or_else(|i| i.saturating_sub(1));
                let end_idx = char_map
                    .partition_point(|&(b, _, _)| b < m.end())
                    .saturating_sub(1)
                    .max(start_idx);
                let start_col = char_map[start_idx].1;
                let end_col = char_map[end_idx].1 + char_map[end_idx].2;
                matches.push(TermSearchMatch {
                    line: line_idx,
                    start_col,
                    end_col,
                });
                if matches.len() >= MAX_MATCHES {
                    return Ok(matches);
                }
            }
        }
        Ok(matches)
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn display_offset(&self) -> usize {
        self.term.renderable_content().display_offset
    }

    /// Extract text across an arbitrary `(grid_line, col)` range, spanning
    /// both the scrollback history (`line < 0`) and active viewport (`line >= 0`).
    pub fn extract_text_range(
        &self,
        start_line: i32,
        start_col: usize,
        end_line: i32,
        end_col: usize,
    ) -> String {
        let ((r0, c0), (r1, c1)) = if (start_line, start_col) <= (end_line, end_col) {
            ((start_line, start_col), (end_line, end_col))
        } else {
            ((end_line, end_col), (start_line, start_col))
        };

        let grid = self.term.grid();
        let min_line = -(grid.history_size() as i32);
        let max_line = (self.rows as i32).saturating_sub(1);
        let r0_clamped = r0.clamp(min_line, max_line);
        let r1_clamped = r1.clamp(min_line, max_line);

        let mut out = String::new();
        for row in r0_clamped..=r1_clamped {
            let line = Line(row);
            let col_start = if row == r0 { c0 } else { 0 };
            let col_end = if row == r1 {
                c1.min(self.cols.saturating_sub(1))
            } else {
                self.cols.saturating_sub(1)
            };
            let mut line_str = String::new();
            for col in col_start..=col_end {
                let cell = &grid[Point::new(line, Column(col))];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    line_str.push(cell.c);
                }
            }
            out.push_str(line_str.trim_end());
            if row < r1_clamped {
                out.push('\n');
            }
        }
        out
    }

    pub fn snapshot(&self, theme: ThemeId) -> TerminalSnapshot {
        let content = self.term.renderable_content();
        let display_offset = content.display_offset;
        let mode = content.mode;
        let cursor_point = content.cursor.point;
        let cursor_visible = mode.contains(TermMode::SHOW_CURSOR) && display_offset == 0;
        let cursor_row_i32 = cursor_point.line.0 + display_offset as i32;
        let cursor_row = if cursor_row_i32 >= 0 {
            (cursor_row_i32 as usize).min(self.rows.saturating_sub(1))
        } else {
            0
        };
        let cursor_col = cursor_point.column.0.min(self.cols.saturating_sub(1));

        let mut lines = Vec::with_capacity(self.rows);
        for r in 0..self.rows {
            lines.push(RenderRow {
                row_idx: r,
                runs: Vec::new(),
            });
        }

        let mut current_row: Option<usize> = None;
        let mut cur_run: Option<RenderRun> = None;

        for indexed in content.display_iter {
            let row_i32 = indexed.point.line.0 + display_offset as i32;
            if row_i32 < 0 || row_i32 >= self.rows as i32 {
                continue;
            }
            let row = row_i32 as usize;
            let col = indexed.point.column.0;
            let cell = indexed.cell;

            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }

            let mut fg = resolve_color(cell.fg, true, theme);
            let mut bg = resolve_color(cell.bg, false, theme);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = RgbaColor::rgb(
                    (fg.r as u16 * 2 / 3) as u8,
                    (fg.g as u16 * 2 / 3) as u8,
                    (fg.b as u16 * 2 / 3) as u8,
                );
            }

            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let underline = cell.flags.contains(Flags::UNDERLINE);
            let cell_width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };

            let ch = if cell.c == '\0' { ' ' } else { cell.c };

            // Only merge contiguous plain-ASCII 1-cell characters into a single
            // shaped run. Wide/CJK and non-ASCII fallback glyphs often have a
            // natural font advance narrower than `cell_width * cw` (e.g. PingFang
            // CJK vs Menlo), so shaping them in the same run as following ASCII
            // causes cumulative horizontal drift where the cursor and selection
            // land columns off from the painted characters.
            let is_plain_ascii = cell_width == 1 && ch.is_ascii();
            let can_merge = if let (Some(cr), Some(run)) = (current_row, cur_run.as_ref()) {
                cr == row
                    && is_plain_ascii
                    && run.text.is_ascii()
                    && run.start_col + run.cell_count == col
                    && run.fg == fg
                    && run.bg == bg
                    && run.bold == bold
                    && run.italic == italic
                    && run.underline == underline
            } else {
                false
            };

            if can_merge {
                if let Some(run) = cur_run.as_mut() {
                    run.text.push(ch);
                    run.cell_count += cell_width;
                }
            } else {
                if let (Some(cr), Some(run)) = (current_row, cur_run.take()) {
                    lines[cr].runs.push(run);
                }
                current_row = Some(row);
                let mut text = String::new();
                text.push(ch);
                cur_run = Some(RenderRun {
                    text,
                    start_col: col,
                    cell_count: cell_width,
                    fg,
                    bg,
                    bold,
                    italic,
                    underline,
                });
            }
        }

        if let (Some(cr), Some(run)) = (current_row, cur_run.take()) {
            lines[cr].runs.push(run);
        }

        let title = self.proxy.title.lock().ok().and_then(|g| g.clone());

        TerminalSnapshot {
            cols: self.cols,
            rows: self.rows,
            lines,
            cursor_col,
            cursor_row,
            cursor_visible,
            display_offset,
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            title,
        }
    }
}

pub fn term_bg_for_theme(theme: ThemeId) -> RgbaColor {
    match theme {
        ThemeId::MacOsLight => RgbaColor::rgb(0xff, 0xff, 0xff),
        ThemeId::SlateDark => RgbaColor::rgb(0x1e, 0x1f, 0x24),
        ThemeId::TokyoNight => RgbaColor::rgb(0x1a, 0x1b, 0x26),
        ThemeId::Nord => RgbaColor::rgb(0x2e, 0x34, 0x40),
    }
}

pub fn term_fg_for_theme(theme: ThemeId) -> RgbaColor {
    match theme {
        ThemeId::MacOsLight => RgbaColor::rgb(0x1e, 0x29, 0x3b),
        ThemeId::SlateDark => RgbaColor::rgb(0xe2, 0xe8, 0xf0),
        ThemeId::TokyoNight => RgbaColor::rgb(0xc0, 0xca, 0xf5),
        ThemeId::Nord => RgbaColor::rgb(0xec, 0xef, 0xf4),
    }
}

fn resolve_color(color: Color, is_fg: bool, theme: ThemeId) -> RgbaColor {
    let light_mode = matches!(theme, ThemeId::MacOsLight);
    if !is_fg && light_mode {
        match color {
            Color::Named(NamedColor::Yellow | NamedColor::BrightYellow)
            | Color::Indexed(3 | 11) => {
                // Crisp highlighter yellow for light-mode background highlights
                // (e.g. vim/vi `hlsearch`), while keeping darker readable gold
                // when Yellow is used as foreground text.
                return RgbaColor::rgb(0xfd, 0xe0, 0x47);
            }
            _ => {}
        }
    }
    match color {
        Color::Named(named) => named_color(named, theme),
        Color::Spec(rgb) => RgbaColor::rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(idx) => indexed_color(idx, is_fg, theme),
    }
}

fn named_color(c: NamedColor, theme: ThemeId) -> RgbaColor {
    let light_mode = matches!(theme, ThemeId::MacOsLight);
    if light_mode {
        return match c {
            NamedColor::Black => RgbaColor::rgb(0x1e, 0x29, 0x3b),
            NamedColor::Red => RgbaColor::rgb(0xdc, 0x26, 0x26),
            NamedColor::Green => RgbaColor::rgb(0x16, 0xa3, 0x4a),
            NamedColor::Yellow => RgbaColor::rgb(0xca, 0x8a, 0x04),
            NamedColor::Blue => RgbaColor::rgb(0x25, 0x63, 0xeb),
            NamedColor::Magenta => RgbaColor::rgb(0x93, 0x33, 0xea),
            NamedColor::Cyan => RgbaColor::rgb(0x08, 0x91, 0xb2),
            NamedColor::White => RgbaColor::rgb(0xcb, 0xd5, 0xe1),
            NamedColor::BrightBlack => RgbaColor::rgb(0x64, 0x74, 0x8b),
            NamedColor::BrightRed => RgbaColor::rgb(0xef, 0x44, 0x44),
            NamedColor::BrightGreen => RgbaColor::rgb(0x22, 0xc5, 0x5e),
            NamedColor::BrightYellow => RgbaColor::rgb(0xea, 0xb3, 0x08),
            NamedColor::BrightBlue => RgbaColor::rgb(0x3b, 0x82, 0xf6),
            NamedColor::BrightMagenta => RgbaColor::rgb(0xa8, 0x55, 0xf7),
            NamedColor::BrightCyan => RgbaColor::rgb(0x06, 0xb6, 0xd4),
            NamedColor::BrightWhite => RgbaColor::rgb(0xf8, 0xfa, 0xfc),
            NamedColor::Foreground | NamedColor::BrightForeground => term_fg_for_theme(theme),
            NamedColor::Background => term_bg_for_theme(theme),
            NamedColor::DimBlack => RgbaColor::rgb(0x33, 0x41, 0x55),
            NamedColor::DimRed => RgbaColor::rgb(0xb9, 0x1c, 0x1c),
            NamedColor::DimGreen => RgbaColor::rgb(0x15, 0x80, 0x3d),
            NamedColor::DimYellow => RgbaColor::rgb(0xa1, 0x62, 0x07),
            NamedColor::DimBlue => RgbaColor::rgb(0x1d, 0x4e, 0xd8),
            NamedColor::DimMagenta => RgbaColor::rgb(0x7e, 0x22, 0xce),
            NamedColor::DimCyan => RgbaColor::rgb(0x0e, 0x74, 0x90),
            NamedColor::DimWhite | NamedColor::DimForeground => RgbaColor::rgb(0x64, 0x74, 0x8b),
            NamedColor::Cursor => RgbaColor::rgb(0x00, 0x7a, 0xff),
        };
    }
    match c {
        NamedColor::Black => RgbaColor::rgb(0x1e, 0x29, 0x3b),
        NamedColor::Red => RgbaColor::rgb(0xfb, 0x71, 0x85),
        NamedColor::Green => RgbaColor::rgb(0x4a, 0xde, 0x80),
        NamedColor::Yellow => RgbaColor::rgb(0xfb, 0xbf, 0x24),
        NamedColor::Blue => RgbaColor::rgb(0x60, 0xa5, 0xfa),
        NamedColor::Magenta => RgbaColor::rgb(0xc0, 0x84, 0xfc),
        NamedColor::Cyan => RgbaColor::rgb(0x22, 0xd3, 0xee),
        NamedColor::White => RgbaColor::rgb(0xe2, 0xe8, 0xf0),
        NamedColor::BrightBlack => RgbaColor::rgb(0x47, 0x55, 0x69),
        NamedColor::BrightRed => RgbaColor::rgb(0xfd, 0xa4, 0xaf),
        NamedColor::BrightGreen => RgbaColor::rgb(0x86, 0xef, 0xac),
        NamedColor::BrightYellow => RgbaColor::rgb(0xfd, 0xe0, 0x47),
        NamedColor::BrightBlue => RgbaColor::rgb(0x93, 0xc5, 0xfd),
        NamedColor::BrightMagenta => RgbaColor::rgb(0xd8, 0xb4, 0xfe),
        NamedColor::BrightCyan => RgbaColor::rgb(0x67, 0xe8, 0xf9),
        NamedColor::BrightWhite => RgbaColor::rgb(0xf8, 0xfa, 0xfc),
        NamedColor::Foreground | NamedColor::BrightForeground => term_fg_for_theme(theme),
        NamedColor::Background => term_bg_for_theme(theme),
        NamedColor::DimBlack => RgbaColor::rgb(0x0f, 0x17, 0x2a),
        NamedColor::DimRed => RgbaColor::rgb(0xbe, 0x12, 0x3c),
        NamedColor::DimGreen => RgbaColor::rgb(0x16, 0xa3, 0x4a),
        NamedColor::DimYellow => RgbaColor::rgb(0xb4, 0x53, 0x09),
        NamedColor::DimBlue => RgbaColor::rgb(0x25, 0x63, 0xeb),
        NamedColor::DimMagenta => RgbaColor::rgb(0x7e, 0x22, 0xce),
        NamedColor::DimCyan => RgbaColor::rgb(0x08, 0x91, 0xb2),
        NamedColor::DimWhite | NamedColor::DimForeground => RgbaColor::rgb(0x94, 0xa3, 0xb8),
        NamedColor::Cursor => RgbaColor::rgb(0x38, 0xbd, 0xf8),
    }
}

fn indexed_color(idx: u8, _is_fg: bool, theme: ThemeId) -> RgbaColor {
    match idx {
        0 => named_color(NamedColor::Black, theme),
        1 => named_color(NamedColor::Red, theme),
        2 => named_color(NamedColor::Green, theme),
        3 => named_color(NamedColor::Yellow, theme),
        4 => named_color(NamedColor::Blue, theme),
        5 => named_color(NamedColor::Magenta, theme),
        6 => named_color(NamedColor::Cyan, theme),
        7 => named_color(NamedColor::White, theme),
        8 => named_color(NamedColor::BrightBlack, theme),
        9 => named_color(NamedColor::BrightRed, theme),
        10 => named_color(NamedColor::BrightGreen, theme),
        11 => named_color(NamedColor::BrightYellow, theme),
        12 => named_color(NamedColor::BrightBlue, theme),
        13 => named_color(NamedColor::BrightMagenta, theme),
        14 => named_color(NamedColor::BrightCyan, theme),
        15 => named_color(NamedColor::BrightWhite, theme),
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let scale = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            RgbaColor::rgb(scale(r), scale(g), scale(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            RgbaColor::rgb(v, v, v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_texts(eng: &TermEngine) -> Vec<String> {
        let snap = eng.snapshot(ThemeId::MacOsLight);
        snap.lines
            .iter()
            .map(|row| {
                row.runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn osc11_query_produces_bg_reply() {
        let mut eng = TermEngine::new(80, 24);
        eng.feed_bytes(b"\x1b]11;?\x07");
        let reqs = eng.take_color_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, 257); // Background
        let reply = reqs[0].1(Rgb {
            r: 0xff,
            g: 0xff,
            b: 0xff,
        });
        assert_eq!(reply, "\x1b]11;rgb:ffff/ffff/ffff\x07");
    }

    #[test]
    fn osc10_query_produces_fg_reply_with_st_terminator() {
        let mut eng = TermEngine::new(80, 24);
        eng.feed_bytes(b"\x1b]10;?\x1b\\");
        let reqs = eng.take_color_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, 256); // Foreground
        let reply = reqs[0].1(Rgb {
            r: 0x1e,
            g: 0x29,
            b: 0x3b,
        });
        assert_eq!(reply, "\x1b]10;rgb:1e1e/2929/3b3b\x1b\\");
    }

    /// Long box-drawing lines must survive a shrink/grow resize cycle
    /// through reflow (this is what a table's ─── row does when the
    /// window is dragged narrower and back). Without the resize pin,
    /// the shrink pushes the line's first half into scrollback and the
    /// visible row shows only its tail.
    #[test]
    fn long_rule_line_survives_resize_reflow() {
        let mut eng = TermEngine::new(120, 30);
        let rule = "─".repeat(120);
        eng.feed_bytes(format!("{rule}\r\nhello\r\n").as_bytes());
        let rows = row_texts(&eng);
        assert_eq!(rows[0], rule);
        assert_eq!(rows[1], "hello");

        eng.resize(80, 30);
        let rows = row_texts(&eng);
        assert_eq!(rows[0], "─".repeat(80));
        assert_eq!(rows[1], "─".repeat(40));
        assert_eq!(rows[2], "hello");
        assert_eq!(eng.snapshot(ThemeId::MacOsLight).cursor_row, 3);

        eng.resize(120, 30);
        let rows = row_texts(&eng);
        assert_eq!(rows[0], rule);
        assert_eq!(rows[1], "hello");
    }

    /// Same for a line shorter than the old width (the common table
    /// case: the row is not exactly full-width).
    #[test]
    fn partial_rule_line_survives_shrink() {
        let mut eng = TermEngine::new(120, 30);
        eng.feed_bytes(format!("{}\r\nhello\r\n", "─".repeat(100)).as_bytes());
        eng.resize(80, 30);
        let rows = row_texts(&eng);
        assert_eq!(rows[0], "─".repeat(80));
        assert_eq!(rows[1], "─".repeat(20));
        assert_eq!(rows[2], "hello");
    }

    /// The pin drops as soon as new output scrolls the grid, so the
    /// viewport tracks the newest output again.
    #[test]
    fn resize_pin_drops_when_output_scrolls() {
        let mut eng = TermEngine::new(120, 30);
        eng.feed_bytes(format!("{}\r\nhello\r\n", "─".repeat(120)).as_bytes());
        eng.resize(80, 30);
        assert_eq!(eng.snapshot(ThemeId::MacOsLight).display_offset, 1);
        let filler = "x\r\n".repeat(31);
        eng.feed_bytes(filler.as_bytes());
        let snap = eng.snapshot(ThemeId::MacOsLight);
        assert_eq!(snap.display_offset, 0);
        // The last feed ends with \r\n, so the final row is empty and
        // the last "x" sits one row above it.
        let last_x = snap.lines[snap.rows - 2]
            .runs
            .iter()
            .map(|r| r.text.as_str())
            .collect::<String>();
        assert_eq!(last_x.trim(), "x");
    }

    /// A full screen has no empty rows to absorb the reflow, so the
    /// pin stays off and behavior is unchanged.
    #[test]
    fn full_screen_shrink_has_no_pin() {
        let mut eng = TermEngine::new(120, 30);
        let mut content = String::new();
        for _ in 0..30 {
            content.push_str(&"─".repeat(100));
            content.push_str("\r\n");
        }
        eng.feed_bytes(content.as_bytes());
        eng.resize(80, 30);
        assert_eq!(eng.snapshot(ThemeId::MacOsLight).display_offset, 0);
    }

    #[test]
    fn search_all_spans_scrollback_and_scrolls_to_match() {
        let mut eng = TermEngine::new(80, 10);
        // Push 40 lines so the early ones land in scrollback history.
        for i in 0..40 {
            let line = if i == 3 {
                "2026-12-17 ERROR database timeout and error retry\r\n"
            } else if i == 35 {
                "2026-12-17 error connection reset\r\n"
            } else {
                "2026-12-17 INFO heartbeat ok\r\n"
            };
            eng.feed_bytes(line.as_bytes());
        }

        // Case-insensitive finds 3 matches (2 on line 3 in scrollback, 1 on line 35).
        let ci = eng.search_all("error", false, false).unwrap();
        assert_eq!(ci.len(), 3);
        assert!(ci[0].line < 0, "first match should be in scrollback history");
        assert_eq!(ci[0].line, ci[1].line);
        assert_eq!(ci[0].start_col, 11);
        assert_eq!(ci[0].end_col, 16);

        // Case-sensitive finds only uppercase "ERROR".
        let cs = eng.search_all("ERROR", true, false).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].line, ci[0].line);

        // Regex search finds both timeout and reset.
        let rx = eng.search_all("timeout|reset", false, true).unwrap();
        assert_eq!(rx.len(), 2);

        // Invalid regex returns Err cleanly.
        assert!(eng.search_all("[unclosed", false, true).is_err());

        // Scrolling to the scrollback match brings it into the visible viewport.
        let target_line = ci[0].line;
        eng.scroll_to_grid_line(target_line);
        let snap = eng.snapshot(ThemeId::MacOsLight);
        let screen_row = target_line + snap.display_offset as i32;
        assert!(
            (0..snap.rows as i32).contains(&screen_row),
            "target line {target_line} with offset {} -> row {screen_row} must be visible",
            snap.display_offset
        );
    }
}
