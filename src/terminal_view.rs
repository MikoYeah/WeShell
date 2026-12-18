use crate::backend::{spawn_session, BackendEvent, BackendHandle};
use crate::config::SessionProfile;
use crate::terminal::{
    term_bg_for_theme, term_fg_for_theme, RgbaColor, TermEngine, TerminalSnapshot,
};
use crate::theme::{CursorStyle, ThemeId};
use crate::WeShellApp;
use alacritty_terminal::vte::ansi::Rgb;
use gpui::{
    fill, font, hsla, point, px, size, App, Bounds, ClipboardItem, Element, ElementId,
    ElementInputHandler, Entity, FocusHandle, Font, FontStyle, FontWeight, GlobalElementId,
    Hsla, InspectorElementId, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollEvent, SharedString, Style,
    TextAlign, TextRun, Window,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// First IME registration of this process, for the one debug line in
/// `TerminalCanvasElement::paint` (registration otherwise runs every
/// frame and must stay silent).
static IME_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Connection lifecycle of one pane, driven by backend events. The
/// pane (and its terminal content) survives Reconnecting /
/// Disconnected — only Closed is terminal.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    /// First connect in flight (full-pane connecting overlay).
    Connecting,
    Connected,
    /// Dropped unexpectedly; the backend supervisor is retrying.
    /// `delay_secs` is Some while waiting out the backoff, None
    /// while the attempt is connecting. Old content stays visible
    /// under a banner — never the connecting overlay, never cleared.
    Reconnecting {
        attempt: u32,
        delay_secs: Option<u64>,
        reason: String,
    },
    /// Dropped and not retrying (user cancelled auto-reconnect);
    /// the banner offers a manual 重新连接 button.
    Disconnected { reason: String },
    /// Shell exited / fatal error / local shell ended.
    Closed,
}

pub struct TerminalTab {
    pub id: String,
    pub profile: SessionProfile,
    pub engine: Arc<Mutex<TermEngine>>,
    pub backend: BackendHandle,
    pub rx: Receiver<BackendEvent>,
    pub status: String,
    pub conn_state: ConnState,
    pub closed: bool,
    pub started_at: Instant,
    pub learned_password: Option<String>,
    pub selection: Option<((i32, usize), (i32, usize))>,
    pub selecting: bool,
    pub select_drag_pos: Option<gpui::Point<Pixels>>,
    pub select_autoscroll_at: Option<Instant>,
    pub last_bounds: Arc<Mutex<Option<(Bounds<Pixels>, Pixels, Pixels)>>>,
    /// Active `/pattern` or `?pattern` search term captured while inside an
    /// alternate-screen app (vi / vim / less), so WeShell highlights whole
    /// matched words even on bare servers where `vi` runs with `nohlsearch`.
    pub vi_search_term: Option<String>,
    log_file: Option<std::fs::File>,
}

/// Snapshot of the command currently being typed at a live shell prompt,
/// together with cursor grid geometry for anchoring the autosuggestion popup.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct PromptInputContext {
    pub input: String,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub rows: usize,
    pub cell_w: f32,
    pub cell_h: f32,
}

impl TerminalTab {
    pub fn spawn(
        id: String,
        profile: SessionProfile,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let cols = 100u16;
        let rows = 32u16;
        let engine = Arc::new(Mutex::new(TermEngine::new(cols as usize, rows as usize)));
        let (backend, rx) = spawn_session(profile.clone(), cols, rows, notify);
        Self {
            id,
            profile,
            engine,
            backend,
            rx,
            status: "Connecting...".to_string(),
            conn_state: ConnState::Connecting,
            closed: false,
            started_at: Instant::now(),
            learned_password: None,
            selection: None,
            selecting: false,
            select_drag_pos: None,
            select_autoscroll_at: None,
            last_bounds: Arc::new(Mutex::new(None)),
            vi_search_term: None,
            log_file: None,
        }
    }

    /// True while an SSH pane is establishing its FIRST connection
    /// (TCP / auth / password / opening the session) — the only state
    /// that shows the full-pane connecting overlay. A reconnect keeps
    /// the old content visible under a banner instead. Local shells
    /// are ready immediately, so they are never "connecting".
    pub fn is_connecting(&self) -> bool {
        self.profile.kind == crate::config::SessionKind::Ssh
            && matches!(self.conn_state, ConnState::Connecting)
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.conn_state, ConnState::Connected)
    }

    pub fn is_reconnecting(&self) -> bool {
        matches!(self.conn_state, ConnState::Reconnecting { .. })
    }

    pub fn is_disconnected(&self) -> bool {
        matches!(self.conn_state, ConnState::Disconnected { .. })
    }

    pub fn drain_events(&mut self, theme: ThemeId, session_logging: bool) -> bool {
        if !session_logging && self.log_file.is_some() {
            self.log_file = None;
        }
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                BackendEvent::Output(bytes) => {
                    if session_logging {
                        if self.log_file.is_none() {
                            let dir = crate::config::session_logs_dir();
                            let _ = std::fs::create_dir_all(&dir);
                            let safe_name: String = self
                                .profile
                                .name
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .collect();
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let path = dir.join(format!("{safe_name}_{ts}.log"));
                            self.log_file = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)
                                .ok();
                        }
                        if let Some(f) = self.log_file.as_mut() {
                            use std::io::Write;
                            let _ = f.write_all(&bytes);
                        }
                    }
                    if let Ok(mut eng) = self.engine.lock() {
                        eng.feed_bytes(&bytes);
                    }
                }
                BackendEvent::Status(s) => {
                    if s.starts_with("Connected") {
                        self.conn_state = ConnState::Connected;
                    } else if matches!(self.conn_state, ConnState::Connecting) {
                        // Stage text (TCP / 认证中 / 等待密码…): stay
                        // in Connecting. During a reconnect the banner
                        // state wins — stage text must not knock the
                        // pane back into the connecting overlay.
                    }
                    self.status = s;
                }
                BackendEvent::Reconnecting {
                    attempt,
                    delay_secs,
                    reason,
                } => {
                    self.status = match delay_secs {
                        Some(d) => {
                            format!("连接已断开，{d} 秒后第 {attempt} 次重新连接")
                        }
                        None => format!("正在重新连接（第 {attempt} 次尝试）"),
                    };
                    self.conn_state = ConnState::Reconnecting {
                        attempt,
                        delay_secs,
                        reason,
                    };
                }
                BackendEvent::Reconnected => {
                    self.conn_state = ConnState::Connected;
                }
                BackendEvent::Disconnected { reason } => {
                    self.status = "连接已断开".to_string();
                    self.conn_state = ConnState::Disconnected { reason };
                }
                BackendEvent::Closed(s) => {
                    self.status = s;
                    self.closed = true;
                    self.conn_state = ConnState::Closed;
                }
                BackendEvent::AuthenticatedPassword(pwd) => {
                    self.learned_password = Some(pwd);
                }
            }
        }
        // Answer OSC 10/11/12 color queries with the current theme, so
        // apps that adapt to the terminal background (Claude/CodeBuddy
        // style TUIs) see the real colors instead of assuming dark.
        // Colors are resolved here from the live theme, so a theme switch
        // is reflected in the next answer. Palette queries (0-255) are
        // left unanswered, as before.
        let replies: Vec<String> = if let Ok(mut eng) = self.engine.lock() {
            eng.take_color_requests()
                .into_iter()
                .filter_map(|(index, format)| {
                    let c = match index {
                        256 => term_fg_for_theme(theme), // Foreground
                        257 => term_bg_for_theme(theme), // Background
                        258 => term_fg_for_theme(theme), // Cursor: use fg
                        _ => return None,
                    };
                    Some(format(Rgb {
                        r: c.r,
                        g: c.g,
                        b: c.b,
                    }))
                })
                .collect()
        } else {
            Vec::new()
        };
        for reply in replies {
            self.write_str(&reply);
            changed = true;
        }
        if self.vi_search_term.is_some() {
            let in_alt = self
                .engine
                .lock()
                .map(|e| e.snapshot(theme).alt_screen)
                .unwrap_or(false);
            if !in_alt {
                self.vi_search_term = None;
            }
        }
        changed
    }

    pub fn write_str(&self, s: &str) {
        if !self.closed {
            self.backend.write_bytes(s.as_bytes().to_vec());
        }
    }

    /// Current remote working directory, read from the shell prompt on the
    /// cursor line (`user@host:<path>$`, `~` for home). Returns None when
    /// the cursor line is not a parseable prompt (mid-command, pager,
    /// editor, non-bash prompt, …) — callers must keep the old directory
    /// in that case, never guess.
    pub fn prompt_cwd(&self) -> Option<String> {
        let eng = self.engine.lock().ok()?;
        let snap = eng.snapshot(ThemeId::MacOsLight);
        let row = snap.lines.get(snap.cursor_row)?;
        let text: String = row.runs.iter().map(|r| r.text.as_str()).collect();
        parse_prompt_cwd(&text)
    }

    /// Extract the command currently being typed at the live shell prompt
    /// (returns `None` in `alt_screen` apps like vim/top/less, when scrolled up,
    /// when cursor isn't at end-of-line, or on password prompts).
    pub fn current_prompt_input(&self) -> Option<PromptInputContext> {
        let eng = self.engine.lock().ok()?;
        let snap = eng.snapshot(ThemeId::MacOsLight);
        if snap.alt_screen || snap.display_offset > 0 || !snap.cursor_visible {
            return None;
        }
        let row = snap.lines.get(snap.cursor_row)?;
        // Build cell-aligned text on the cursor row so `cursor_col` slices cleanly.
        let mut line = String::new();
        let mut col = 0usize;
        for run in &row.runs {
            while col < run.start_col {
                line.push(' ');
                col += 1;
            }
            line.push_str(&run.text);
            col += run.cell_count;
        }
        let input = extract_prompt_input(&line, snap.cursor_col)?;
        let (cell_w, cell_h) = self
            .last_bounds
            .lock()
            .ok()
            .and_then(|b| *b)
            .map(|(_, cw, ch)| (f32::from(cw), f32::from(ch)))
            .unwrap_or((8.1, 18.0));
        Some(PromptInputContext {
            input,
            cursor_row: snap.cursor_row,
            cursor_col: snap.cursor_col,
            rows: snap.rows,
            cell_w,
            cell_h,
        })
    }

    /// Extract recent commands run in THIS pane that did NOT immediately fail
    /// on the next line (filters out `Not a directory`, `No such file`,
    /// `command not found`, `Permission denied`, etc.).
    pub fn recent_successful_commands(&self) -> Vec<String> {
        let Ok(eng) = self.engine.lock() else {
            return Vec::new();
        };
        let snap = eng.snapshot(ThemeId::MacOsLight);
        if snap.alt_screen || snap.display_offset > 0 {
            return Vec::new();
        }
        let row_texts: Vec<String> = snap
            .lines
            .iter()
            .take(snap.cursor_row)
            .map(|r| r.runs.iter().map(|run| run.text.as_str()).collect::<String>())
            .collect();

        let mut recent_cmds = Vec::new();
        let mut seen_cmds = std::collections::HashSet::new();

        for i in (0..row_texts.len()).rev() {
            let text = &row_texts[i];
            let Some(cmd) = extract_prompt_input(text, text.chars().count()) else {
                continue;
            };
            if cmd.len() < 2 {
                continue;
            }
            // Check the immediate output line(s) right after this command: if
            // the shell reported an error, never suggest this failed command!
            let failed = row_texts
                .get(i + 1)
                .is_some_and(|next| is_shell_error_line(next));
            if failed {
                continue;
            }
            if seen_cmds.insert(cmd.clone()) {
                recent_cmds.push(cmd);
                if recent_cmds.len() >= 30 {
                    break;
                }
            }
        }
        recent_cmds
    }

    pub fn write_bytes(&self, bytes: Vec<u8>) {
        if !self.closed {
            self.backend.write_bytes(bytes);
        }
    }
}

pub fn to_hsla(c: RgbaColor) -> Hsla {
    gpui::rgba(c.to_u32()).into()
}

/// Returns true when a shell output line indicates the preceding command failed
/// (so we never record or autosuggest broken commands like `cd /etc/hosts`).
pub fn is_shell_error_line(line: &str) -> bool {
    let l = line.trim().to_ascii_lowercase();
    if l.is_empty() {
        return false;
    }
    l.contains("not a directory")
        || l.contains("no such file or directory")
        || l.contains("is a directory")
        || l.contains("command not found")
        || l.contains("permission denied")
        || l.contains("cannot access")
        || l.contains("invalid option")
        || l.contains("unrecognized option")
        || l.contains("syntax error")
        || l.starts_with("-bash:")
        || l.starts_with("bash:")
        || l.starts_with("zsh:")
        || l.starts_with("sh:")
}

/// Extract the typed command prefix from a shell prompt line at `cursor_col`.
/// Supports standard bash (`user@host:/dir$ cmd`), root (`[root@host ~]# cmd`),
/// macOS zsh (`[user@Mac ~]$ cmd` / `user@host ~ % cmd`), and Starship/OMZ (`❯ cmd`, `➜ cmd`).
/// Rejects password prompts and lines where the cursor is mid-command.
pub fn extract_prompt_input(line: &str, cursor_col: usize) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("password:")
        || lower.contains("passphrase")
        || lower.contains("verification code")
        || lower.contains("otp:")
    {
        return None;
    }

    // Only suggest when cursor is at (or past) the end of non-whitespace text on the row.
    let trimmed_end = line.trim_end();
    if trimmed_end.chars().count() > cursor_col + 1 {
        return None;
    }
    let before_cursor: String = line.chars().take(cursor_col).collect();

    // Find the prompt terminator (`$ `, `# `, `% `, `❯ `, `➜ `).
    // For bash/zsh `[user@host dir]$ cmd` or `user@host:dir$ cmd`, the first `$ ` / `# ` / `% `
    // whose prefix looks like a prompt (not a command) marks the prompt boundary.
    let markers = ["$ ", "# ", "% ", "❯ ", "➜ "];
    let mut best_end: Option<usize> = None;
    for marker in markers {
        if let Some(pos) = before_cursor.find(marker) {
            let prefix = &before_cursor[..pos];
            let looks_like_prompt = match marker {
                "❯ " | "➜ " => true,
                _ => {
                    // Prompt prefixes typically contain `@`, `~`, `/`, `]`, or `:`
                    // and don't start with a command like `echo ` or `export `.
                    !prefix.is_empty()
                        && (prefix.contains('@')
                            || prefix.contains('~')
                            || prefix.contains('/')
                            || prefix.ends_with(']'))
                }
            };
            if looks_like_prompt {
                let end = pos + marker.len();
                best_end = Some(match best_end {
                    Some(prev) => prev.min(end),
                    None => end,
                });
            }
        }
    }

    let start = best_end?;
    let typed = before_cursor.get(start..)?.trim_start();
    if typed.is_empty() {
        return None;
    }
    Some(typed.to_string())
}

/// Extract the working directory from a bash-style prompt line:
/// `user@host:<path>$` or `user@host:<path>#` (root). The path may be `~`
/// (home) or `~/...`. Anything else — a command being typed, program
/// output, a differently shaped prompt — returns None. The path must not
/// contain whitespace, `$` or backticks, so a typed command that happens
/// to end in `$` (e.g. `echo $`) can never be mistaken for a prompt.
fn parse_prompt_cwd(line: &str) -> Option<String> {
    let line = line.trim_end();
    let without_marker = line
        .strip_suffix('$')
        .or_else(|| line.strip_suffix('#'))?;
    let at = without_marker.find('@')?;
    let user = &without_marker[..at];
    if user.is_empty() || user.contains(char::is_whitespace) {
        return None;
    }
    let rest = &without_marker[at + 1..];
    let colon = rest.find(':')?;
    let host = &rest[..colon];
    if host.is_empty() || host.contains(char::is_whitespace) {
        return None;
    }
    let path = rest[colon + 1..].trim();
    if path.is_empty()
        || path.contains(char::is_whitespace)
        || path.contains('$')
        || path.contains('`')
    {
        return None;
    }
    Some(path.to_string())
}

pub struct TerminalCanvasElement {
    pub engine: Arc<Mutex<TermEngine>>,
    pub backend: BackendHandle,
    pub focus_handle: FocusHandle,
    pub selection: Option<((i32, usize), (i32, usize))>,
    pub last_bounds: Arc<Mutex<Option<(Bounds<Pixels>, Pixels, Pixels)>>>,
    pub theme_id: ThemeId,
    pub font_size_px: f32,
    pub font_family: String,
    pub cursor_style: CursorStyle,
    pub is_active_pane: bool,
    /// Blink phase from the app tick (~550ms half-period, macOS
    /// terminal rhythm): the cursor is only painted while this is
    /// true and the pane is focused. Unfocused panes keep their
    /// constant outline cursor.
    #[allow(dead_code)]
    pub cursor_blink_on: bool,
    /// The app entity, so `paint` can register the app's
    /// `EntityInputHandler` (IME) with this canvas' bounds.
    pub app: Entity<WeShellApp>,
    /// Live IME composition text for this pane, if it is the active
    /// pane and is composing. Painted at the cursor cell, underlined.
    /// `None` for inactive panes and when not composing.
    pub marked_text: Option<String>,
    /// Register the IME handler in `paint`: only true for the active
    /// pane while no overlay is open and no input box is active.
    /// When false the canvas paints exactly as before and no handler
    /// is registered, so it can never race an input box's registrar.
    pub ime_enabled: bool,
    /// Active vi/less search term for whole-word match highlighting in alt_screen.
    pub vi_search_term: Option<String>,
    /// Active `⌘F` full-scrollback search matches (rendered when non-empty).
    pub search_matches: Vec<crate::terminal::TermSearchMatch>,
    /// Index into `search_matches` for the currently focused match.
    pub active_search_match: Option<usize>,
    /// Active keyword highlight rules (ERROR / WARN / SUCCESS …).
    pub highlight_rules: Vec<crate::config::HighlightRule>,
    /// Inline ghost-text autosuggestion suffix painted directly after the cursor
    /// (Fish / zsh-autosuggestions / Cursor Tab style).
    pub ghost_suffix: Option<String>,
}

pub struct TerminalPrepaint {
    snapshot: TerminalSnapshot,
    cell_width: Pixels,
    line_height: Pixels,
    font_size: Pixels,
    mono_font: Font,
}

impl Element for TerminalCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = TerminalPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = gpui::relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let font_size = px(self.font_size_px);
        let mono_font = font(self.font_family.clone());
        let measure_run = TextRun {
            len: 1,
            font: mono_font.clone(),
            color: gpui::white(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped_m = window.text_system().shape_line(
            SharedString::from("M"),
            font_size,
            &[measure_run],
            None,
        );
        let cell_width = shaped_m.width.max(px(7.0));
        let line_height = px((self.font_size_px * 1.48).round());

        let pad_x = px(14.0);
        let pad_y = px(10.0);
        let usable_w = (bounds.size.width - pad_x * 2.0).max(cell_width * 10.0);
        let usable_h = (bounds.size.height - pad_y * 2.0).max(line_height * 4.0);
        let cols = (f32::from(usable_w) / f32::from(cell_width)).floor().max(10.0) as usize;
        let rows = (f32::from(usable_h) / f32::from(line_height)).floor().max(4.0) as usize;

        if let Ok(mut lb) = self.last_bounds.lock() {
            *lb = Some((bounds, cell_width, line_height));
        }

        let snapshot = if let Ok(mut eng) = self.engine.lock() {
            if eng.resize(cols, rows) {
                self.backend.resize(cols as u16, rows as u16);
            }
            eng.snapshot(self.theme_id)
        } else {
            TermEngine::new(cols, rows).snapshot(self.theme_id)
        };

        TerminalPrepaint {
            snapshot,
            cell_width,
            line_height,
            font_size,
            mono_font,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // IME: register the app's input handler for this canvas. Only
        // the active pane with no overlay / input box active reaches
        // here (`ime_enabled`, decided at render time), so at most one
        // handler is live per frame. `handle_input` itself only takes
        // effect while the focus handle is focused.
        if self.ime_enabled {
            if !IME_REGISTERED.swap(true, Ordering::Relaxed) {
                eprintln!("[weshell] IME input handler registered for terminal");
            }
            window.handle_input(
                &self.focus_handle,
                ElementInputHandler::new(bounds, self.app.clone()),
                cx,
            );
        }

        let term_bg = term_bg_for_theme(self.theme_id);
        let is_light = matches!(self.theme_id, ThemeId::MacOsLight);
        // Fill terminal background
        window.paint_quad(fill(bounds, to_hsla(term_bg)));

        let pad_x = px(14.0);
        let pad_y = px(10.0);
        let origin_x = bounds.left() + pad_x;
        let origin_y = bounds.top() + pad_y;
        let cw = prepaint.cell_width;
        let lh = prepaint.line_height;

        // Paint selection highlight if active (skip completely empty rows and
        // clamp to each row's last non-whitespace column so dragging across
        // blank terminal space never highlights empty canvas). Selection rows
        // are stored as absolute grid lines (`vis_row - display_offset`) so
        // scrolling never drifts the anchor and multi-screen selection works!
        if let Some((a, b)) = self.selection {
            let ((r0, c0), (r1, c1)) = if a <= b { (a, b) } else { (b, a) };
            let disp_off = prepaint.snapshot.display_offset as i32;
            let sel_bg = if is_light {
                hsla(200.0 / 360.0, 0.98, 0.40, 0.18)
            } else {
                // Same blue family as the dark accent (#0a84ff, 211°).
                hsla(211.0 / 360.0, 0.85, 0.60, 0.28)
            };
            for row in 0..prepaint.snapshot.rows {
                let grid_line = row as i32 - disp_off;
                if grid_line < r0 || grid_line > r1 {
                    continue;
                }
                let Some(line) = prepaint.snapshot.lines.get(row) else {
                    continue;
                };
                let Some(max_col) = row_content_end_col(&line.runs) else {
                    continue;
                };
                let cs = if grid_line == r0 { c0 } else { 0 };
                let raw_ce = if grid_line == r1 {
                    c1
                } else {
                    prepaint.snapshot.cols.saturating_sub(1)
                };
                let ce = raw_ce.min(max_col);
                if ce >= cs {
                    let x = origin_x + cw * cs as f32;
                    let y = origin_y + lh * row as f32;
                    let w = cw * (ce - cs + 1) as f32;
                    window.paint_quad(fill(Bounds::new(point(x, y), size(w, lh)), sel_bg));
                }
            }
        }

        let focused = self.is_active_pane && self.focus_handle.is_focused(window);
        let composing = self.is_active_pane
            && self
                .marked_text
                .as_deref()
                .map(|m| !m.is_empty())
                .unwrap_or(false);
        // In alternate screen apps (vi/vim/less), use a Block cursor unless
        // IME composition is active so the cursor position (e.g. vi `/search`
        // matches when nohlsearch is set) is unmistakable.
        let effective_cursor_style = if composing && focused {
            CursorStyle::Beam
        } else if prepaint.snapshot.alt_screen && focused {
            CursorStyle::Block
        } else {
            self.cursor_style
        };
        // Paint whole-word search highlights in alternate-screen apps (vi/less)
        // when the user searched with `/pattern` or `?pattern`, so matches are
        // highlighted as full words even on bare servers with `nohlsearch`.
        if prepaint.snapshot.alt_screen {
            if let Some(term) = self.vi_search_term.as_deref().filter(|s| !s.is_empty()) {
                let cols = prepaint.snapshot.cols;
                let content_rows = prepaint.snapshot.rows.saturating_sub(1);
                let mut buf = String::new();
                let mut cells: Vec<(usize, usize, usize)> = Vec::new();
                for row in prepaint.snapshot.lines.iter().take(content_rows) {
                    let mut last_non_space_end = 0usize;
                    let mut row_chars: Vec<(usize, usize, char)> = Vec::new();
                    for run in &row.runs {
                        let single_wide = run.cell_count == 2 && run.text.chars().count() == 1;
                        let mut c = run.start_col;
                        for ch in run.text.chars() {
                            let w = if single_wide { 2 } else { 1 };
                            row_chars.push((c, w, ch));
                            if ch != ' ' {
                                last_non_space_end = c + w;
                            }
                            c += w;
                        }
                    }
                    // Keep characters up to the last non-space on this row.
                    // If the row reaches the right edge (soft-wrapped word like
                    // `Excep` + `tion`), don't insert a separator so matches
                    // wrapping across two lines are highlighted seamlessly.
                    for (c, w, ch) in row_chars {
                        if c >= last_non_space_end {
                            break;
                        }
                        buf.push(ch);
                        cells.push((row.row_idx, c, w));
                    }
                    if last_non_space_end < cols {
                        buf.push('\n');
                        cells.push((usize::MAX, 0, 0));
                    }
                }

                let cur_r = prepaint.snapshot.cursor_row;
                let cur_c = prepaint.snapshot.cursor_col;
                let term_char_len = term.chars().count();
                let active_bg = if is_light {
                    hsla(48.0 / 360.0, 0.98, 0.56, 0.92)
                } else {
                    hsla(42.0 / 360.0, 0.92, 0.50, 0.42)
                };
                let other_bg = if is_light {
                    hsla(52.0 / 360.0, 0.96, 0.76, 0.72)
                } else {
                    hsla(48.0 / 360.0, 0.85, 0.48, 0.22)
                };
                let active_bar = if is_light {
                    hsla(32.0 / 360.0, 0.95, 0.48, 0.95)
                } else {
                    hsla(38.0 / 360.0, 0.95, 0.58, 0.95)
                };

                for (byte_start, _) in buf.match_indices(term) {
                    let start_ci = buf[..byte_start].chars().count();
                    let end_ci = (start_ci + term_char_len).min(cells.len());
                    if end_ci <= start_ci {
                        continue;
                    }
                    let slice = &cells[start_ci..end_ci];
                    let is_active = slice
                        .iter()
                        .any(|&(r, c, w)| r == cur_r && cur_c >= c && cur_c < c + w);
                    let fill_col = if is_active { active_bg } else { other_bg };

                    // Merge contiguous cells on the same row into one quad per row.
                    let mut idx = 0;
                    while idx < slice.len() {
                        let (r, c0, w0) = slice[idx];
                        if r == usize::MAX {
                            idx += 1;
                            continue;
                        }
                        let mut end_c = c0 + w0;
                        idx += 1;
                        while idx < slice.len() && slice[idx].0 == r && slice[idx].1 == end_c {
                            end_c += slice[idx].2;
                            idx += 1;
                        }
                        let x = origin_x + cw * c0 as f32;
                        let y = origin_y + lh * r as f32;
                        let w = cw * (end_c - c0) as f32;
                        window.paint_quad(fill(Bounds::new(point(x, y), size(w, lh)), fill_col));
                        if is_active {
                            window.paint_quad(fill(
                                Bounds::new(point(x, y + lh - px(2.0)), size(w, px(2.0))),
                                active_bar,
                            ));
                        }
                    }
                }
            }
        }

        // Paint `⌘F` editor-grade full-scrollback search matches.
        if !self.search_matches.is_empty() {
            let offset = prepaint.snapshot.display_offset as i32;
            let rows_i32 = prepaint.snapshot.rows as i32;
            let cols = prepaint.snapshot.cols;
            let other_bg = if is_light {
                hsla(48.0 / 360.0, 0.96, 0.56, 0.36)
            } else {
                hsla(48.0 / 360.0, 0.90, 0.52, 0.26)
            };
            let active_bg = if is_light {
                hsla(26.0 / 360.0, 0.98, 0.54, 0.58)
            } else {
                hsla(28.0 / 360.0, 0.96, 0.54, 0.54)
            };
            let active_bar = if is_light {
                hsla(20.0 / 360.0, 0.95, 0.45, 0.95)
            } else {
                hsla(32.0 / 360.0, 0.98, 0.62, 0.95)
            };
            for (i, m) in self.search_matches.iter().enumerate() {
                let screen_row = m.line + offset;
                if screen_row < 0 || screen_row >= rows_i32 {
                    continue;
                }
                let start_col = m.start_col.min(cols);
                let end_col = m.end_col.min(cols);
                if end_col <= start_col {
                    continue;
                }
                let is_active = self.active_search_match == Some(i);
                let x = origin_x + cw * start_col as f32;
                let y = origin_y + lh * screen_row as f32;
                let w = cw * (end_col - start_col) as f32;
                window.paint_quad(fill(
                    Bounds::new(point(x, y), size(w, lh)),
                    if is_active { active_bg } else { other_bg },
                ));
                if is_active {
                    window.paint_quad(fill(
                        Bounds::new(point(x, y + lh - px(2.0)), size(w, px(2.0))),
                        active_bar,
                    ));
                }
            }
        }

        // Paint keyword Highlight Sets (ERROR / WARN / SUCCESS …) on default-bg
        // runs so ops logs pop instantly without overriding native ANSI colors.
        if !self.highlight_rules.is_empty() {
            for row in &prepaint.snapshot.lines {
                let y = origin_y + lh * row.row_idx as f32;
                for run in &row.runs {
                    if run.bg != term_bg || !run.text.is_ascii() || run.text.trim().is_empty() {
                        continue;
                    }
                    for rule in &self.highlight_rules {
                        if !rule.enabled || rule.keyword.is_empty() {
                            continue;
                        }
                        let kw = rule.keyword.as_str();
                        if !run.text.contains(kw) {
                            continue;
                        }
                        let bg_col = match rule.color {
                            crate::config::HighlightColor::Red => {
                                if is_light {
                                    hsla(352.0 / 360.0, 0.88, 0.56, 0.16)
                                } else {
                                    hsla(352.0 / 360.0, 0.85, 0.56, 0.25)
                                }
                            }
                            crate::config::HighlightColor::Amber => {
                                if is_light {
                                    hsla(38.0 / 360.0, 0.92, 0.50, 0.18)
                                } else {
                                    hsla(38.0 / 360.0, 0.90, 0.52, 0.24)
                                }
                            }
                            crate::config::HighlightColor::Green => {
                                if is_light {
                                    hsla(142.0 / 360.0, 0.72, 0.44, 0.15)
                                } else {
                                    hsla(142.0 / 360.0, 0.70, 0.46, 0.22)
                                }
                            }
                            crate::config::HighlightColor::Blue => {
                                if is_light {
                                    hsla(211.0 / 360.0, 0.90, 0.52, 0.14)
                                } else {
                                    hsla(211.0 / 360.0, 0.88, 0.58, 0.22)
                                }
                            }
                            crate::config::HighlightColor::Purple => {
                                if is_light {
                                    hsla(270.0 / 360.0, 0.82, 0.56, 0.14)
                                } else {
                                    hsla(270.0 / 360.0, 0.80, 0.62, 0.22)
                                }
                            }
                        };
                        for (byte_pos, _) in run.text.match_indices(kw) {
                            let col_start = run.start_col + byte_pos;
                            let x = origin_x + cw * col_start as f32;
                            let w = cw * kw.len() as f32;
                            window.paint_quad(fill(
                                Bounds::new(point(x, y + px(1.0)), size(w, lh - px(2.0))),
                                bg_col,
                            ));
                        }
                    }
                }
            }
        }

        // Keep the terminal cursor steady (no blinking) so it never disappears
        // while scanning code or logs in vi/less.
        let cursor_visible_now = prepaint.snapshot.cursor_visible;

        // Paint block cursor BEFORE text runs so the character under the
        // cursor remains crisp and readable instead of being covered up.
        if cursor_visible_now && (!focused || matches!(effective_cursor_style, CursorStyle::Block)) {
            let cx_pos = origin_x + cw * prepaint.snapshot.cursor_col as f32;
            let cy_pos = origin_y + lh * prepaint.snapshot.cursor_row as f32;
            let block_bg = if is_light {
                if focused {
                    hsla(211.0 / 360.0, 0.95, 0.52, 0.34)
                } else {
                    hsla(211.0 / 360.0, 0.60, 0.50, 0.22)
                }
            } else if focused {
                hsla(211.0 / 360.0, 0.85, 0.60, 0.42)
            } else {
                hsla(211.0 / 360.0, 0.40, 0.60, 0.24)
            };
            let cursor_bounds = Bounds::new(point(cx_pos, cy_pos + px(1.0)), size(cw, lh - px(2.0)));
            window.paint_quad(fill(cursor_bounds, block_bg));
        }

        // Paint each row's background quads and text runs
        for row in &prepaint.snapshot.lines {
            let y = origin_y + lh * row.row_idx as f32;
            for run in &row.runs {
                let x = origin_x + cw * run.start_col as f32;
                if run.bg != term_bg {
                    let w = cw * run.cell_count as f32;
                    window.paint_quad(fill(
                        Bounds::new(point(x, y), size(w, lh)),
                        to_hsla(run.bg),
                    ));
                }

                if run.text.trim().is_empty() && !run.underline {
                    continue;
                }

                let mut font = prepaint.mono_font.clone();
                if run.bold {
                    font.weight = FontWeight::BOLD;
                }
                if run.italic {
                    font.style = FontStyle::Italic;
                }
                let text: SharedString = run.text.clone().into();
                let text_run = TextRun {
                    len: text.len(),
                    font,
                    color: to_hsla(run.fg),
                    background_color: None,
                    underline: if run.underline {
                        Some(gpui::UnderlineStyle {
                            thickness: px(1.0),
                            color: Some(to_hsla(run.fg)),
                            wavy: false,
                        })
                    } else {
                        None
                    },
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(
                    text,
                    prepaint.font_size,
                    &[text_run],
                    None,
                );
                let draw_x = if run.cell_count == 2 && !run.text.is_ascii() {
                    let box_w = cw * 2.0;
                    x + ((box_w - shaped.width) * 0.5).max(px(0.0))
                } else {
                    x
                };
                let _ = shaped.paint(point(draw_x, y), lh, TextAlign::Left, None, window, cx);
            }
        }

        // Paint inline ghost-text autosuggestion directly after the cursor
        // in the exact terminal monospace font & baseline (Fish / Cursor Tab style).
        if !composing
            && focused
            && cursor_visible_now
            && !prepaint.snapshot.alt_screen
            && prepaint.snapshot.display_offset == 0
        {
            if let Some(ghost) = self.ghost_suffix.as_deref().filter(|g| !g.is_empty()) {
                let x = origin_x + cw * prepaint.snapshot.cursor_col as f32;
                let y = origin_y + lh * prepaint.snapshot.cursor_row as f32;
                let avail = (bounds.right() - x - px(6.0)).max(px(0.0));
                if avail > cw {
                    let ghost_color = if is_light {
                        hsla(0.0, 0.0, 0.48, 0.56)
                    } else {
                        hsla(0.0, 0.0, 0.68, 0.44)
                    };
                    let mut text = ghost.to_string();
                    loop {
                        let text_run = TextRun {
                            len: text.len(),
                            font: prepaint.mono_font.clone(),
                            color: ghost_color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window.text_system().shape_line(
                            SharedString::from(text.as_str()),
                            prepaint.font_size,
                            &[text_run],
                            None,
                        );
                        if shaped.width <= avail || text.is_empty() {
                            if !text.is_empty() {
                                let _ = shaped.paint(
                                    point(x, y),
                                    lh,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                            break;
                        }
                        text.pop();
                    }
                }
            }
        }

        // Paint Beam / Underline cursor (and Block cursor's crisp bottom edge)
        // AFTER text runs so the cursor stays unmistakable even on top of
        // colored cells like vi `hlsearch` matches.
        if cursor_visible_now && focused {
            let cx_pos = origin_x + cw * prepaint.snapshot.cursor_col as f32;
            let cy_pos = origin_y + lh * prepaint.snapshot.cursor_row as f32;
            let cursor_color = if is_light {
                hsla(211.0 / 360.0, 1.0, 0.50, 0.92)
            } else {
                hsla(211.0 / 360.0, 0.88, 0.62, 0.92)
            };
            let cursor_bounds = match effective_cursor_style {
                CursorStyle::Beam => {
                    Bounds::new(point(cx_pos, cy_pos + px(1.0)), size(px(2.2), lh - px(2.0)))
                }
                CursorStyle::Underline => {
                    Bounds::new(point(cx_pos, cy_pos + lh - px(3.0)), size(cw, px(2.2)))
                }
                CursorStyle::Block => {
                    Bounds::new(point(cx_pos, cy_pos + lh - px(2.5)), size(cw, px(2.0)))
                }
            };
            window.paint_quad(fill(cursor_bounds, cursor_color));
        }

        // Paint live IME composition (marked) text at the cursor cell,
        // underlined in the accent blue so it reads as "not yet sent".
        // It is painted after the cursor so it stays on top, never
        // blinks with it, and is truncated to the pane's right edge.
        if composing && prepaint.snapshot.cursor_visible {
            let x = origin_x + cw * prepaint.snapshot.cursor_col as f32;
            let y = origin_y + lh * prepaint.snapshot.cursor_row as f32;
            let avail = (bounds.right() - x - px(2.0)).max(px(0.0));
            let mut text = self.marked_text.clone().unwrap_or_default();
            loop {
                let text_run = TextRun {
                    len: text.len(),
                    font: prepaint.mono_font.clone(),
                    color: to_hsla(term_fg_for_theme(self.theme_id)),
                    background_color: None,
                    underline: Some(gpui::UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(hsla(211.0 / 360.0, 1.0, 0.50, 0.90)),
                        wavy: false,
                    }),
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(
                    SharedString::from(text.as_str()),
                    prepaint.font_size,
                    &[text_run],
                    None,
                );
                if shaped.width <= avail || text.is_empty() {
                    let _ = shaped.paint(point(x, y), lh, TextAlign::Left, None, window, cx);
                    break;
                }
                text.pop();
            }
        }
    }
}

/// Zero-footprint element whose only job is to register the app's
/// input handler for one active custom input box (see
/// `render_input_value` in main.rs). It is mounted only while its box
/// is the active input, so at most one registrar exists per frame and
/// it never races the terminal canvas: the canvas registers only when
/// no input box is active. The 1px width keeps the bounds non-empty
/// (a zero-size element's paint is not guaranteed to run) while staying
/// invisible in the input row; the bounds anchor the IME candidate
/// window at the caret.
pub struct ImeRegistrarElement {
    pub app: Entity<WeShellApp>,
    pub focus_handle: FocusHandle,
}

impl Element for ImeRegistrarElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(1.0).into();
        style.size.height = px(14.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(bounds, self.app.clone()),
            cx,
        );
    }
}

/// GPUI drops Caps Lock when computing `key_char` (its macOS
/// `parse_keystroke` never passes the alphaLock bit to UCKeyTranslate),
/// so letters always arrive lowercase. Re-apply it here: caps XOR shift
/// decides the case of a-z; anything else is untouched.
fn apply_caps_lock(ch: &str, caps_lock: bool, shift: bool) -> String {
    if !caps_lock || ch.chars().count() != 1 {
        return ch.to_string();
    }
    let c = ch.chars().next().unwrap();
    if !c.is_ascii_alphabetic() {
        return ch.to_string();
    }
    if caps_lock ^ shift {
        c.to_ascii_uppercase().to_string()
    } else {
        c.to_ascii_lowercase().to_string()
    }
}

pub fn handle_terminal_key(
    tab: &mut TerminalTab,
    event: &KeyDownEvent,
    caps_lock: bool,
    cx: &mut App,
) -> bool {
    let ks = &event.keystroke;
    let mods = &ks.modifiers;

    // Platform shortcuts (Cmd+C / Cmd+V on macOS)
    if mods.platform {
        match ks.key.as_str() {
            "c" => {
                if let Some(text) = copy_selection_text(tab) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    return true;
                }
                return false;
            }
            "v" => {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(text) = item.text() {
                        paste_clipboard_to_tab(tab, &text);
                    }
                }
                return true;
            }
            "backspace" => {
                // Cmd+Backspace: clear to start of line (Ctrl+U), matching macOS terminals
                tab.write_bytes(vec![0x15]);
                return true;
            }
            "k" => {
                // Cmd+K: clear screen & redraw prompt (Ctrl+L)
                tab.write_bytes(vec![0x0c]);
                return true;
            }
            _ => return false,
        }
    }

    if let Ok(mut eng) = tab.engine.lock() {
        eng.scroll_to_bottom();
    }

    let app_cursor = tab
        .engine
        .lock()
        .map(|e| e.snapshot(ThemeId::MacOsLight).app_cursor)
        .unwrap_or(false);

    // Ctrl + key
    if mods.control && !mods.alt {
        let k = ks.key.as_str();
        if k.len() == 1 {
            let ch = k.chars().next().unwrap().to_ascii_lowercase();
            if ('a'..='z').contains(&ch) {
                let ctrl_byte = (ch as u8) - b'a' + 1;
                tab.write_bytes(vec![ctrl_byte]);
                return true;
            }
        }
        match k {
            "[" => {
                tab.write_bytes(vec![0x1b]);
                return true;
            }
            "\\" => {
                tab.write_bytes(vec![0x1c]);
                return true;
            }
            "]" => {
                tab.write_bytes(vec![0x1d]);
                return true;
            }
            "6" | "^" => {
                tab.write_bytes(vec![0x1e]);
                return true;
            }
            "-" | "_" => {
                tab.write_bytes(vec![0x1f]);
                return true;
            }
            "space" => {
                tab.write_bytes(vec![0x00]);
                return true;
            }
            _ => {}
        }
    }

    if ks.key.as_str() == "enter" {
        if let Ok(eng) = tab.engine.lock() {
            let snap = eng.snapshot(ThemeId::MacOsLight);
            if snap.alt_screen && snap.rows > 0 && snap.cursor_row == snap.rows - 1 {
                let mut cmd_line = String::new();
                if let Some(row) = snap.lines.get(snap.rows - 1) {
                    for run in &row.runs {
                        cmd_line.push_str(&run.text);
                    }
                }
                let trimmed = cmd_line.trim_end();
                if let Some(rest) = trimmed
                    .strip_prefix('/')
                    .or_else(|| trimmed.strip_prefix('?'))
                {
                    let pattern = rest.trim_end();
                    if !pattern.is_empty() {
                        tab.vi_search_term = Some(pattern.to_string());
                    }
                } else if trimmed.starts_with(":noh") {
                    tab.vi_search_term = None;
                }
            }
        }
    }

    let seq: Option<&'static str> = match ks.key.as_str() {
        "enter" => Some("\r"),
        "backspace" => Some(if mods.alt { "\x1b\x7f" } else { "\x7f" }),
        "tab" => Some(if mods.shift { "\x1b[Z" } else { "\t" }),
        "escape" => Some("\x1b"),
        "up" => Some(if app_cursor { "\x1bOA" } else { "\x1b[A" }),
        "down" => Some(if app_cursor { "\x1bOB" } else { "\x1b[B" }),
        "right" => Some(if mods.alt {
            "\x1bf"
        } else if app_cursor {
            "\x1bOC"
        } else {
            "\x1b[C"
        }),
        "left" => Some(if mods.alt {
            "\x1bb"
        } else if app_cursor {
            "\x1bOD"
        } else {
            "\x1b[D"
        }),
        "home" => Some(if app_cursor { "\x1bOH" } else { "\x1b[H" }),
        "end" => Some(if app_cursor { "\x1bOF" } else { "\x1b[F" }),
        "pageup" => Some("\x1b[5~"),
        "pagedown" => Some("\x1b[6~"),
        "delete" => Some("\x1b[3~"),
        "insert" => Some("\x1b[2~"),
        "f1" => Some("\x1bOP"),
        "f2" => Some("\x1bOQ"),
        "f3" => Some("\x1bOR"),
        "f4" => Some("\x1bOS"),
        "f5" => Some("\x1b[15~"),
        "f6" => Some("\x1b[17~"),
        "f7" => Some("\x1b[18~"),
        "f8" => Some("\x1b[19~"),
        "f9" => Some("\x1b[20~"),
        "f10" => Some("\x1b[21~"),
        "f11" => Some("\x1b[23~"),
        "f12" => Some("\x1b[24~"),
        _ => None,
    };

    if let Some(s) = seq {
        tab.write_str(s);
        return true;
    }

    if let Some(ch) = &ks.key_char {
        if mods.alt {
            let mut bytes = vec![0x1b];
            bytes.extend_from_slice(ch.as_bytes());
            tab.write_bytes(bytes);
        } else {
            tab.write_str(&apply_caps_lock(ch, caps_lock, mods.shift));
        }
        return true;
    }

    false
}

pub fn pixel_to_cell(
    tab: &TerminalTab,
    pos: gpui::Point<Pixels>,
) -> Option<(usize, usize)> {
    let guard = tab.last_bounds.lock().ok()?;
    let (bounds, cw, lh) = (*guard)?;
    let pad_x = px(14.0);
    let pad_y = px(10.0);
    let rel_x = (pos.x - bounds.left() - pad_x).max(px(0.0));
    let rel_y = (pos.y - bounds.top() - pad_y).max(px(0.0));
    let col = (f32::from(rel_x) / f32::from(cw)).floor() as usize;
    let max_row = tab
        .engine
        .lock()
        .ok()
        .map(|e| e.rows().saturating_sub(1))
        .unwrap_or(usize::MAX);
    let row = ((f32::from(rel_y) / f32::from(lh)).floor() as usize).min(max_row);
    Some((row, col))
}

fn pixel_to_grid_cell(tab: &TerminalTab, pos: gpui::Point<Pixels>) -> Option<(i32, usize)> {
    let (vis_row, col) = pixel_to_cell(tab, pos)?;
    let offset = tab
        .engine
        .lock()
        .ok()
        .map(|e| e.display_offset() as i32)
        .unwrap_or(0);
    Some((vis_row as i32 - offset, col))
}

pub fn copy_selection_text(tab: &TerminalTab) -> Option<String> {
    let (a, b) = tab.selection?;
    let eng = tab.engine.lock().ok()?;
    let text = eng.extract_text_range(a.0, a.1, b.0, b.1);
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

pub fn paste_clipboard_to_tab(tab: &mut TerminalTab, text: &str) {
    if text.is_empty() {
        return;
    }
    // Only wrap multi-line pastes in bracketed paste sequences so bash/zsh
    // won't accidentally execute embedded newlines; single-line pastes go
    // through cleanly without triggering bash's reverse-video highlight box.
    let is_multiline = text.contains('\n') || text.contains('\r');
    let bracketed = is_multiline
        && tab
            .engine
            .lock()
            .map(|e| e.snapshot(ThemeId::MacOsLight).bracketed_paste)
            .unwrap_or(false);
    if bracketed {
        let mut payload = b"\x1b[200~".to_vec();
        payload.extend_from_slice(text.as_bytes());
        payload.extend_from_slice(b"\x1b[201~");
        tab.write_bytes(payload);
    } else {
        tab.write_str(text);
    }
}

pub fn select_all_visible(tab: &mut TerminalTab) {
    let Ok(eng) = tab.engine.lock() else { return };
    let snap = eng.snapshot(ThemeId::MacOsLight);
    let mut first_row: Option<usize> = None;
    let mut last_row: Option<(usize, usize)> = None;
    for (r, line) in snap.lines.iter().enumerate() {
        if let Some(end_col) = row_content_end_col(&line.runs) {
            if first_row.is_none() {
                first_row = Some(r);
            }
            last_row = Some((r, end_col));
        }
    }
    if let (Some(r0), Some((r1, c1))) = (first_row, last_row) {
        let offset = snap.display_offset as i32;
        tab.selection = Some(((r0 as i32 - offset, 0), (r1 as i32 - offset, c1)));
        tab.selecting = false;
    }
}

pub fn open_url_in_browser(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn row_plain_chars(runs: &[crate::terminal::RenderRun]) -> Vec<(usize, usize, char)> {
    let mut out = Vec::new();
    for run in runs {
        let single_wide = run.cell_count == 2 && run.text.chars().count() == 1;
        let mut col = run.start_col;
        for ch in run.text.chars() {
            let w: usize = if single_wide { 2 } else { 1 };
            out.push((col, w, ch));
            col += w;
        }
    }
    out
}

fn is_word_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !matches!(
            ch,
            '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | '|'
        )
}

/// Find word/token column range `(start_col, end_col)` containing `target_col`
/// (supports file paths, IPs, URLs, and identifiers, like iTerm2 / Terminal.app).
fn word_bounds_at_col(runs: &[crate::terminal::RenderRun], target_col: usize) -> Option<(usize, usize)> {
    let cells = row_plain_chars(runs);
    let idx = cells
        .iter()
        .position(|&(c, w, _)| target_col >= c && target_col < c + w)?;
    if !is_word_char(cells[idx].2) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_word_char(cells[start - 1].2) {
        // Stop if there is a gap of missing cells
        let (prev_c, prev_w, _) = cells[start - 1];
        if prev_c + prev_w != cells[start].0 {
            break;
        }
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < cells.len() && is_word_char(cells[end + 1].2) {
        let (cur_c, cur_w, _) = cells[end];
        if cur_c + cur_w != cells[end + 1].0 {
            break;
        }
        end += 1;
    }
    let start_col = cells[start].0;
    let end_col = cells[end].0 + cells[end].1.saturating_sub(1);
    Some((start_col, end_col))
}

/// Extract an `http://` or `https://` URL covering `target_col` on a row.
fn url_at_col(runs: &[crate::terminal::RenderRun], target_col: usize) -> Option<String> {
    let cells = row_plain_chars(runs);
    if cells.is_empty() {
        return None;
    }
    // Build contiguous text & map char index -> column range
    let mut text = String::new();
    let mut col_map: Vec<(usize, usize)> = Vec::new();
    let mut prev_end: Option<usize> = None;
    for &(c, w, ch) in &cells {
        if let Some(pe) = prev_end {
            for gap_c in pe..c {
                text.push(' ');
                col_map.push((gap_c, gap_c));
            }
        }
        text.push(ch);
        col_map.push((c, c + w.saturating_sub(1)));
        prev_end = Some(c + w);
    }

    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        if rest.starts_with("https://") || rest.starts_with("http://") {
            let mut j = i;
            while j < chars.len()
                && !chars[j].is_whitespace()
                && !matches!(chars[j], '"' | '\'' | '<' | '>' | '`')
            {
                j += 1;
            }
            // Strip trailing punctuation like `.`, `,`, `)`, `]`, `;`
            while j > i
                && matches!(chars[j - 1], '.' | ',' | ')' | ']' | '}' | ';' | ':' | '!' | '?')
            {
                j -= 1;
            }
            let start_c = col_map[i].0;
            let end_c = col_map[j - 1].1;
            if target_col >= start_c && target_col <= end_c {
                let url: String = chars[i..j].iter().collect();
                if url.len() > 8 {
                    return Some(url);
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

pub fn url_at_position(tab: &TerminalTab, pos: gpui::Point<Pixels>) -> Option<String> {
    let (row, col) = pixel_to_cell(tab, pos)?;
    let eng = tab.engine.lock().ok()?;
    let snap = eng.snapshot(ThemeId::MacOsLight);
    let line = snap.lines.get(row)?;
    url_at_col(&line.runs, col)
}

pub fn handle_mouse_down(tab: &mut TerminalTab, event: &MouseDownEvent) {
    if event.button == MouseButton::Left {
        // Cmd+Click (macOS) / Ctrl+Click (Win/Linux) on a URL opens it in browser.
        let open_mod = if cfg!(target_os = "macos") {
            event.modifiers.platform
        } else {
            event.modifiers.control
        };
        if open_mod {
            if let Some(url) = url_at_position(tab, event.position) {
                open_url_in_browser(&url);
                tab.selecting = false;
                return;
            }
        }
        if let Some((row, col)) = pixel_to_cell(tab, event.position) {
            let offset = tab
                .engine
                .lock()
                .ok()
                .map(|e| e.display_offset() as i32)
                .unwrap_or(0);
            let grid_line = row as i32 - offset;
            if event.click_count >= 3 {
                // Triple-click: select entire non-empty line.
                if let Ok(eng) = tab.engine.lock() {
                    let snap = eng.snapshot(ThemeId::MacOsLight);
                    if let Some(end_col) = snap
                        .lines
                        .get(row)
                        .and_then(|l| row_content_end_col(&l.runs))
                    {
                        tab.selection = Some(((grid_line, 0), (grid_line, end_col)));
                        tab.selecting = false;
                        tab.select_drag_pos = None;
                        return;
                    }
                }
                tab.selection = None;
                tab.selecting = false;
                tab.select_drag_pos = None;
                return;
            }
            if event.click_count == 2 {
                // Double-click: select word/token under cursor.
                if let Ok(eng) = tab.engine.lock() {
                    let snap = eng.snapshot(ThemeId::MacOsLight);
                    if let Some((c0, c1)) = snap
                        .lines
                        .get(row)
                        .and_then(|l| word_bounds_at_col(&l.runs, col))
                    {
                        tab.selection = Some(((grid_line, c0), (grid_line, c1)));
                        tab.selecting = false;
                        tab.select_drag_pos = None;
                        return;
                    }
                }
                tab.selection = None;
                tab.selecting = false;
                tab.select_drag_pos = None;
                return;
            }
            tab.selection = Some(((grid_line, col), (grid_line, col)));
            tab.selecting = true;
            tab.select_drag_pos = Some(event.position);
            tab.select_autoscroll_at = None;
        }
    }
}

pub fn handle_mouse_move(tab: &mut TerminalTab, event: &MouseMoveEvent) {
    if tab.selecting {
        if event.pressed_button != Some(MouseButton::Left) {
            tab.selecting = false;
            tab.select_drag_pos = None;
            return;
        }
        tab.select_drag_pos = Some(event.position);
        if let Some(cell) = pixel_to_grid_cell(tab, event.position) {
            if let Some((start, _)) = tab.selection {
                tab.selection = Some((start, cell));
            }
        }
    }
}

pub fn handle_mouse_up(tab: &mut TerminalTab, _event: &MouseUpEvent) {
    tab.selecting = false;
    tab.select_drag_pos = None;
    tab.select_autoscroll_at = None;
    if let Some((a, b)) = tab.selection {
        if a == b {
            tab.selection = None;
        }
    }
}

/// Auto-scroll the terminal viewport when the user drags a text selection past
/// the top or bottom edge of the pane (iTerm2 / Ghostty / VS Code behavior).
/// Returns `true` when the viewport scrolled and the selection endpoint moved.
pub fn auto_scroll_selection(tab: &mut TerminalTab) -> bool {
    if !tab.selecting {
        return false;
    }
    let Some(pos) = tab.select_drag_pos else {
        return false;
    };
    let Some((bounds, _, lh)) = tab.last_bounds.lock().ok().and_then(|g| *g) else {
        return false;
    };
    let y = f32::from(pos.y);
    let top = f32::from(bounds.top()) + 8.0;
    let bottom = f32::from(bounds.bottom()) - 8.0;
    let delta_lines = if y < top {
        let over = (top - y) / f32::from(lh).max(12.0);
        (over.ceil() as i32).clamp(1, 5)
    } else if y > bottom {
        let over = (y - bottom) / f32::from(lh).max(12.0);
        -((over.ceil() as i32).clamp(1, 5))
    } else {
        return false;
    };

    if let Some(at) = tab.select_autoscroll_at {
        if at.elapsed() < std::time::Duration::from_millis(45) {
            return false;
        }
    }
    tab.select_autoscroll_at = Some(Instant::now());

    if let Ok(mut eng) = tab.engine.lock() {
        let before = eng.display_offset();
        eng.scroll(delta_lines);
        let after = eng.display_offset();
        if before == after {
            return false;
        }
    } else {
        return false;
    }

    if let Some(cell) = pixel_to_grid_cell(tab, pos) {
        if let Some((start, _)) = tab.selection {
            tab.selection = Some((start, cell));
        }
    }
    true
}

pub fn handle_scroll_wheel(tab: &mut TerminalTab, event: &ScrollEvent) {
    let delta_lines = match event.delta {
        ScrollDelta::Lines(p) => p.y.round() as i32,
        ScrollDelta::Pixels(p) => (f32::from(p.y) / 20.0).round() as i32,
    };
    if delta_lines != 0 {
        let (alt_screen, app_cursor) = tab
            .engine
            .lock()
            .map(|e| {
                let s = e.snapshot(ThemeId::MacOsLight);
                (s.alt_screen, s.app_cursor)
            })
            .unwrap_or((false, false));
        if alt_screen {
            // In alternate-screen apps (vi/vim/less), translate wheel scroll
            // into Up/Down cursor keys so trackpad/mouse scrolling works.
            let steps = delta_lines.unsigned_abs().min(6) as usize;
            let seq = if delta_lines > 0 {
                if app_cursor { "\x1bOA" } else { "\x1b[A" }
            } else if app_cursor {
                "\x1bOB"
            } else {
                "\x1b[B"
            };
            let mut out = String::with_capacity(seq.len() * steps);
            for _ in 0..steps {
                out.push_str(seq);
            }
            tab.write_str(&out);
        } else if let Ok(mut eng) = tab.engine.lock() {
            eng.scroll(delta_lines);
        }
        // If user is actively drag-selecting while scrolling with wheel/trackpad,
        // keep extending the selection endpoint to stay under the cursor.
        if tab.selecting {
            tab.select_drag_pos = Some(event.position);
            if let Some(cell) = pixel_to_grid_cell(tab, event.position) {
                if let Some((start, _)) = tab.selection {
                    tab.selection = Some((start, cell));
                }
            }
        }
    }
}

/// Return the 0-based inclusive end column of the rightmost non-whitespace
/// character on a terminal row, or `None` if the row is completely blank.
fn row_content_end_col(runs: &[crate::terminal::RenderRun]) -> Option<usize> {
    let mut last_end: Option<usize> = None;
    for run in runs {
        let single_wide = run.cell_count == 2 && run.text.chars().count() == 1;
        let mut col = run.start_col;
        for ch in run.text.chars() {
            let w: usize = if single_wide { 2 } else { 1 };
            if !ch.is_whitespace() && ch != '\0' {
                let end = col + w.saturating_sub(1);
                last_end = Some(last_end.map_or(end, |prev| prev.max(end)));
            }
            col += w;
        }
    }
    last_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_cwd_bash_home_and_absolute() {
        assert_eq!(parse_prompt_cwd("user@myhost:~$"), Some("~".into()));
        assert_eq!(
            parse_prompt_cwd("root@dev82:/etc/nginx$"),
            Some("/etc/nginx".into())
        );
        assert_eq!(
            parse_prompt_cwd("user@myhost:~/Developer$"),
            Some("~/Developer".into())
        );
        assert_eq!(
            parse_prompt_cwd("root@host:/tmp#"),
            Some("/tmp".into())
        );
    }

    #[test]
    fn prompt_cwd_rejects_non_prompts() {
        // Command being typed: line does not end with $ / #.
        assert_eq!(parse_prompt_cwd("user@myhost:~$ cd /foo"), None);
        // Command that happens to end in $: path would contain spaces.
        assert_eq!(parse_prompt_cwd("user@myhost:~$ echo $"), None);
        // Plain output, editor, zsh-style prompt.
        assert_eq!(parse_prompt_cwd("total 123"), None);
        assert_eq!(parse_prompt_cwd("user@myhost ~ %"), None);
        assert_eq!(parse_prompt_cwd(""), None);
    }

    #[test]
    fn extract_prompt_input_handles_bash_zsh_and_rejects_passwords() {
        let line1 = "znroot@company-desktop:/home$ cd /opt/blu";
        assert_eq!(
            extract_prompt_input(line1, line1.chars().count()),
            Some("cd /opt/blu".into())
        );
        let line2 = "[root@no1 ~]# docker ps";
        assert_eq!(
            extract_prompt_input(line2, line2.chars().count()),
            Some("docker ps".into())
        );
        let line3 = "[zhinian@MacBookPro ~]$ git st";
        assert_eq!(
            extract_prompt_input(line3, line3.chars().count()),
            Some("git st".into())
        );
        let line4 = "❯ kubectl get";
        assert_eq!(
            extract_prompt_input(line4, line4.chars().count()),
            Some("kubectl get".into())
        );
        let pwd = "znroot@10.144.144.6's password: mysecret";
        assert_eq!(extract_prompt_input(pwd, pwd.chars().count()), None);
        let empty = "znroot@company-desktop:~$ ";
        assert_eq!(extract_prompt_input(empty, empty.chars().count()), None);
        assert!(is_shell_error_line("-bash: cd: /etc/hosts: Not a directory"));
        assert!(is_shell_error_line("zsh: command not found: foo"));
        assert!(!is_shell_error_line("apollo  Developer  lab-deploy"));
    }

    #[test]
    fn caps_lock_xor_shift_for_letters() {
        assert_eq!(apply_caps_lock("a", true, false), "A");
        assert_eq!(apply_caps_lock("a", true, true), "a");
        assert_eq!(apply_caps_lock("A", true, true), "a");
        assert_eq!(apply_caps_lock("A", true, false), "A");
        // Caps off: untouched (Shift is already applied by GPUI).
        assert_eq!(apply_caps_lock("a", false, false), "a");
        assert_eq!(apply_caps_lock("A", false, true), "A");
        // Non-letters untouched.
        assert_eq!(apply_caps_lock("1", true, false), "1");
        assert_eq!(apply_caps_lock(";", true, true), ";");
        assert_eq!(apply_caps_lock("ab", true, false), "ab");
    }

    #[test]
    fn selection_bounds_skip_empty_rows_and_trailing_space() {
        use crate::terminal::{RenderRun, RgbaColor};
        let black = RgbaColor { r: 0, g: 0, b: 0, a: 255 };
        let mk = |start_col: usize, text: &str, cell_count: usize| RenderRun {
            start_col,
            text: text.to_string(),
            cell_count,
            fg: black,
            bg: black,
            bold: false,
            italic: false,
            underline: false,
        };
        assert_eq!(row_content_end_col(&[]), None);
        assert_eq!(row_content_end_col(&[mk(0, "     ", 5)]), None);
        assert_eq!(row_content_end_col(&[mk(0, "ls -la   ", 9)]), Some(5));
        assert_eq!(row_content_end_col(&[mk(0, "中", 2)]), Some(1));
    }

    #[test]
    fn word_and_url_detection_on_terminal_row() {
        use crate::terminal::{RenderRun, RgbaColor};
        let black = RgbaColor { r: 0, g: 0, b: 0, a: 255 };
        let run = RenderRun {
            start_col: 0,
            text: "visit https://github.com/MikoYeah/WeShell, or /etc/nginx.conf".to_string(),
            cell_count: 61,
            fg: black,
            bg: black,
            bold: false,
            italic: false,
            underline: false,
        };
        assert_eq!(word_bounds_at_col(&[run.clone()], 1), Some((0, 4)));
        assert_eq!(word_bounds_at_col(&[run.clone()], 50), Some((46, 60)));
        assert_eq!(
            url_at_col(&[run.clone()], 12).as_deref(),
            Some("https://github.com/MikoYeah/WeShell")
        );
        assert_eq!(url_at_col(&[run], 1), None);
    }
}
