#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;
mod icons;
mod ime;
mod portal;
mod terminal;
mod terminal_view;
mod theme;
mod update;

use backend::{
    spawn_fetch_stats, spawn_sftp_download, spawn_sftp_download_dir, spawn_sftp_edit_remote,
    spawn_sftp_list, spawn_sftp_mkdir, spawn_sftp_relay, spawn_sftp_relay_dir, spawn_sftp_remove,
    spawn_sftp_upload, RemoteEntry, ServerStats, TransferControl, TransferDirection,
    TransferProgress, TransferRecord, TransferState,
};
use config::{
    clear_known_hosts, default_context_menu_items, delete_profile_secret, format_host,
    format_port_forward_specs, import_ssh_config, load_command_history_map, load_known_hosts,
    load_preferences, load_profiles, load_snippets, load_transfer_history,
    parse_port_forward_specs, save_command_history_map, save_preferences, save_profiles,
    save_snippets, save_transfer_history, session_logs_dir, AuthMethod, ContextMenuAction,
    ContextMenuItemPref, DrawerPosition, HighlightRule, Preferences, RightClickMode, SessionKind,
    SessionProfile, UserSnippet,
};
use gpui::{
    div, point, prelude::*, px, rgba, size, svg, AnimationExt, App, Bounds, ClipboardItem, Context,
    DragMoveEvent, Entity, EntityInputHandler, ExternalPaths, FileDropEvent, FocusHandle,
    FontWeight, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathPromptOptions, PinchEvent, Pixels, Point, Render, ScrollEvent, ScrollHandle,
    SharedString, SpringAnimation, SpringConfig, TitlebarOptions, TouchPhase, UTF16Selection,
    Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;
use icons::{file_icon_for, WeShellAssets};
use ime::{utf16_len, utf16_replace, utf16_substring, ImeState};
use portal::PortalVortexElement;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use terminal_view::{
    auto_scroll_selection, copy_selection_text, handle_mouse_down, handle_mouse_move,
    handle_mouse_up, handle_scroll_wheel, handle_terminal_key, open_url_in_browser,
    paste_clipboard_to_tab, select_all_visible, url_at_position, ConnState, ImeRegistrarElement,
    TerminalCanvasElement, TerminalTab,
};
use theme::{all_themes, theme_for, AppTheme, CursorStyle, IpDisplayMode, ThemeId};
use update::{ReleaseEntry, UpdateCheckOutcome, UpdateInfo, CURRENT_VERSION};
use uuid::Uuid;

fn c(hex_rgba: u32) -> Hsla {
    rgba(hex_rgba).into()
}

/// Make an overlay backdrop (or dialog card) consume every mouse
/// event, not just clicks. GPUI dispatches mouse down / move / up /
/// scroll to every element under the cursor unless a handler calls
/// `stop_propagation`, so a backdrop that only handles `on_click`
/// still lets a press-drag leak through to the terminal pane below
/// and paint a text selection behind the modal. Children are hit
/// first, so controls inside the overlay keep working; only the
/// fall-through to elements underneath is stopped.
fn swallow_mouse_events(el: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    el.occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
}

/// Slide spring for the tab strip / sidebar / drawer (~200 ms settle,
/// critically damped: fast attack, no overshoot — an ease-out feel).
/// `with_spring` keeps the velocity when retargeted mid-flight, so the
/// strip glides instead of jumping when fullscreen flips twice quickly.
const SLIDE_SPRING: SpringConfig = SpringConfig::new(400.0, 40.0, 1.0);

/// Linear interpolation between two theme colors, for spring-driven
/// color transitions (e.g. the settings switch track). Hue takes the
/// short way around the wheel so blue -> gray does not swing through
/// unrelated hues.
fn lerp_hsla(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let mut dh = b.h - a.h;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    Hsla {
        h: (a.h + dh * t).rem_euclid(1.0),
        s: a.s + (b.s - a.s) * t,
        l: a.l + (b.l - a.l) * t,
        a: a.a + (b.a - a.a) * t,
    }
}
/// Tab-strip left padding: clears the traffic lights when windowed;
/// hugs the edge in fullscreen, where macOS hides the traffic lights.
#[cfg(target_os = "macos")]
const TAB_PAD_WINDOWED: f32 = 78.0;
const TAB_PAD_FULLSCREEN: f32 = 12.0;
const SIDEBAR_WIDTH: f32 = 252.0;
const DRAWER_WIDTH: f32 = 340.0;
const BOTTOM_PANEL_HEIGHT: f32 = 300.0;

/// Target left padding of the tab strip for the current window state.
fn tab_strip_padding_px(fullscreen: bool) -> f32 {
    #[cfg(target_os = "macos")]
    {
        if fullscreen {
            TAB_PAD_FULLSCREEN
        } else {
            TAB_PAD_WINDOWED
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = fullscreen;
        TAB_PAD_FULLSCREEN
    }
}

/// Target width of the sidebar for its open/closed state (animated by
/// the spring in `render_sidebar`; 0 keeps it mounted but invisible).
fn sidebar_width_px(open: bool) -> f32 {
    if open {
        SIDEBAR_WIDTH
    } else {
        0.0
    }
}

fn icon(path: &'static str, size_px: f32, color: Hsla) -> impl IntoElement {
    svg().path(path).size(px(size_px)).text_color(color)
}

/// What a custom input box needs for IME: the app entity + focus
/// handle to register its handler, and the live marked text to render
/// after the value (underlined). Built by `WeShellApp::input_ime`;
/// `None` when the box is not the active input, so no registrar is
/// mounted and the terminal keeps its handler.
struct InputIme {
    app: Entity<WeShellApp>,
    focus_handle: FocusHandle,
    marked: String,
    selected_all: bool,
    sel_range: Option<(usize, usize)>,
}

fn render_input_value(
    val: &str,
    placeholder: &str,
    active: bool,
    masked: bool,
    blink_on: bool,
    p: AppTheme,
    ime: Option<InputIme>,
) -> impl IntoElement {
    let caret = div()
        .w(px(1.5))
        .h(px(14.0))
        .bg(p.accent)
        .rounded(px(1.0))
        .flex_shrink_0()
        // Cursor blink (~550ms half-period, driven by the tick loop):
        // the caret hides during the off-phase while its field is
        // focused. Static when blink_on is true at every call site
        // that cannot see the phase (none today — all sites pass the
        // app phase).
        .opacity(if blink_on { 1.0 } else { 0.0 });

    // Live IME composition for this box, if it is the active input:
    // rendered right after the value, underlined in the accent color.
    // Masked (password) boxes show bullets for the marked text too,
    // so the composing password never leaks in plain sight.
    let marked_shown = match ime.as_ref().map(|i| i.marked.as_str()) {
        Some(m) if !m.is_empty() => {
            if masked {
                "•".repeat(m.chars().count())
            } else {
                m.to_string()
            }
        }
        _ => String::new(),
    };
    let selected_all = ime.as_ref().map(|i| i.selected_all).unwrap_or(false);
    let sel_range = ime.as_ref().and_then(|i| i.sel_range);
    let registrar = ime.map(|i| ImeRegistrarElement {
        app: i.app,
        focus_handle: i.focus_handle,
    });

    if val.is_empty() && marked_shown.is_empty() {
        div()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .when(active, |el| el.child(caret))
            .child(div().text_color(p.text_muted).child(placeholder.to_string()))
            .when_some(registrar, |el, r| el.child(r))
    } else {
        let shown = if masked {
            "•".repeat(val.chars().count())
        } else {
            val.to_string()
        };
        let char_len = shown.chars().count();
        let eff_sel = if active && selected_all && char_len > 0 {
            Some((0, char_len))
        } else if active {
            sel_range.and_then(|(a, b)| {
                let s = a.min(b).min(char_len);
                let e = a.max(b).min(char_len);
                (e > s).then_some((s, e))
            })
        } else {
            None
        };
        let has_sel = eff_sel.is_some();
        let text_el = if let Some((s, e)) = eff_sel {
            let before: String = shown.chars().take(s).collect();
            let mid: String = shown.chars().skip(s).take(e - s).collect();
            let after: String = shown.chars().skip(e).collect();
            div()
                .flex()
                .items_center()
                .when(!before.is_empty(), |el| {
                    el.child(div().text_color(p.text_primary).child(before))
                })
                .child(
                    div()
                        .rounded(px(3.0))
                        .bg(p.accent)
                        .text_color(p.on_accent)
                        .child(mid),
                )
                .when(!after.is_empty(), |el| {
                    el.child(div().text_color(p.text_primary).child(after))
                })
        } else {
            div().text_color(p.text_primary).child(shown)
        };
        div()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .child(text_el)
            .when(!marked_shown.is_empty(), |el| {
                el.child(
                    div()
                        .text_color(p.text_primary)
                        .border_b_1()
                        .border_color(p.accent)
                        .child(marked_shown),
                )
            })
            .when(active && !has_sel, |el| el.child(caret))
            .when_some(registrar, |el, r| el.child(r))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitDir {
    Horizontal, // side-by-side (left | right)
    Vertical,   // stacked (top / bottom)
}

enum PaneNode {
    Leaf(TerminalTab),
    Split {
        dir: SplitDir,
        /// Fraction `[0.15, 0.85]` allocated to `first`; `second` takes the rest.
        ratio: f32,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
    Empty,
}

#[derive(Clone)]
struct SplitResizeState {
    tab_idx: usize,
    path: Vec<bool>,
    dir: SplitDir,
    start_pos: f32,
    start_ratio: f32,
    extent_px: f32,
}

impl PaneNode {
    fn count(&self) -> usize {
        match self {
            PaneNode::Leaf(_) => 1,
            PaneNode::Split { first, second, .. } => first.count() + second.count(),
            PaneNode::Empty => 0,
        }
    }

    fn any_connecting(&self) -> bool {
        match self {
            // Reconnecting counts too: the banner spinner must keep
            // animating while the supervisor retries.
            PaneNode::Leaf(t) => t.is_connecting() || t.is_reconnecting(),
            PaneNode::Split { first, second, .. } => {
                first.any_connecting() || second.any_connecting()
            }
            PaneNode::Empty => false,
        }
    }

    /// How many live panes run the given profile (panes hold a cloned
    /// profile, so a deleted host's sessions are found this way).
    fn count_profile(&self, profile_id: &str) -> usize {
        match self {
            PaneNode::Leaf(t) => (t.profile.id == profile_id) as usize,
            PaneNode::Split { first, second, .. } => {
                first.count_profile(profile_id) + second.count_profile(profile_id)
            }
            PaneNode::Empty => 0,
        }
    }

    fn first_id(&self) -> &str {
        match self {
            PaneNode::Leaf(t) => &t.id,
            PaneNode::Split { first, .. } => first.first_id(),
            PaneNode::Empty => "",
        }
    }

    fn other_id(&self, exclude: &str) -> Option<String> {
        match self {
            PaneNode::Leaf(t) => (t.id != exclude).then(|| t.id.clone()),
            PaneNode::Split { first, second, .. } => {
                first.other_id(exclude).or_else(|| second.other_id(exclude))
            }
            PaneNode::Empty => None,
        }
    }

    fn collect_ssh_panes(&self, out: &mut Vec<(String, SessionProfile)>) {
        match self {
            PaneNode::Leaf(t) => {
                if t.profile.kind == SessionKind::Ssh && t.is_connected() {
                    let mut prof = t.profile.clone();
                    if let Some(pwd) = &t.learned_password {
                        prof.password = Some(pwd.clone());
                    }
                    out.push((t.id.clone(), prof));
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.collect_ssh_panes(out);
                second.collect_ssh_panes(out);
            }
            PaneNode::Empty => {}
        }
    }

    fn find(&self, id: &str) -> Option<&TerminalTab> {
        match self {
            PaneNode::Leaf(t) => (t.id == id).then_some(t),
            PaneNode::Split { first, second, .. } => first.find(id).or_else(|| second.find(id)),
            PaneNode::Empty => None,
        }
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut TerminalTab> {
        match self {
            PaneNode::Leaf(t) => (t.id == id).then_some(t),
            PaneNode::Split { first, second, .. } => {
                first.find_mut(id).or_else(|| second.find_mut(id))
            }
            PaneNode::Empty => None,
        }
    }

    fn drain_all(
        &mut self,
        theme: ThemeId,
        session_logging: bool,
        learned: &mut Vec<(String, String)>,
    ) -> bool {
        match self {
            PaneNode::Leaf(t) => {
                let ch = t.drain_events(theme, session_logging);
                if let Some(pwd) = t.learned_password.take() {
                    t.profile.auth_method = AuthMethod::Password;
                    t.profile.password = Some(pwd.clone());
                    learned.push((t.profile.id.clone(), pwd));
                }
                ch
            }
            PaneNode::Split { first, second, .. } => {
                first.drain_all(theme, session_logging, learned)
                    | second.drain_all(theme, session_logging, learned)
            }
            PaneNode::Empty => false,
        }
    }

    /// Broadcast a text payload to every connected leaf pane in this tree.
    fn broadcast_str(&mut self, text: &str) -> usize {
        match self {
            PaneNode::Leaf(t) => {
                if !t.closed && t.is_connected() {
                    t.write_str(text);
                    1
                } else {
                    0
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.broadcast_str(text) + second.broadcast_str(text)
            }
            PaneNode::Empty => 0,
        }
    }

    fn connected_count(&self) -> usize {
        match self {
            PaneNode::Leaf(t) => (!t.closed && t.is_connected()) as usize,
            PaneNode::Split { first, second, .. } => {
                first.connected_count() + second.connected_count()
            }
            PaneNode::Empty => 0,
        }
    }

    fn close_all(self) {
        match self {
            PaneNode::Leaf(t) => t.backend.close(),
            PaneNode::Split { first, second, .. } => {
                first.close_all();
                second.close_all();
            }
            PaneNode::Empty => {}
        }
    }

    fn split_leaf(
        &mut self,
        target_id: &str,
        dir: SplitDir,
        new_tab: TerminalTab,
        new_first: bool,
    ) -> Option<TerminalTab> {
        match self {
            PaneNode::Leaf(t) if t.id == target_id => {
                let old_node = std::mem::replace(self, PaneNode::Empty);
                let (first, second) = if new_first {
                    (
                        Box::new(PaneNode::Leaf(new_tab)),
                        Box::new(old_node),
                    )
                } else {
                    (
                        Box::new(old_node),
                        Box::new(PaneNode::Leaf(new_tab)),
                    )
                };
                *self = PaneNode::Split {
                    dir,
                    ratio: 0.5,
                    first,
                    second,
                };
                None
            }
            PaneNode::Leaf(_) | PaneNode::Empty => Some(new_tab),
            PaneNode::Split { first, second, .. } => {
                if let Some(nt) = first.split_leaf(target_id, dir, new_tab, new_first) {
                    second.split_leaf(target_id, dir, nt, new_first)
                } else {
                    None
                }
            }
        }
    }

    /// Swap the positions of two leaves, keeping the split tree shape.
    /// Used by pane drag-and-drop. Returns false when either id is
    /// missing or both ids are the same (nothing moves).
    fn swap_leaves(&mut self, a: &str, b: &str) -> bool {
        if a == b {
            return false;
        }
        let mut tabs: Vec<TerminalTab> = Vec::new();
        self.collect_leaves(&mut tabs);
        let (Some(ai), Some(bi)) = (
            tabs.iter().position(|t| t.id == a),
            tabs.iter().position(|t| t.id == b),
        ) else {
            self.restore_leaves(&mut tabs.into_iter());
            return false;
        };
        tabs.swap(ai, bi);
        self.restore_leaves(&mut tabs.into_iter());
        true
    }

    /// Take every leaf out (in display order), leaving Empty nodes
    /// behind for [`PaneNode::restore_leaves`]. The tree shape is
    /// preserved by the matching restore walk.
    fn collect_leaves(&mut self, out: &mut Vec<TerminalTab>) {
        match self {
            PaneNode::Leaf(_) => {
                if let PaneNode::Leaf(t) = std::mem::replace(self, PaneNode::Empty) {
                    out.push(t);
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
            PaneNode::Empty => {}
        }
    }

    fn restore_leaves(&mut self, iter: &mut std::vec::IntoIter<TerminalTab>) {
        match self {
            PaneNode::Empty => {
                if let Some(t) = iter.next() {
                    *self = PaneNode::Leaf(t);
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.restore_leaves(iter);
                second.restore_leaves(iter);
            }
            PaneNode::Leaf(_) => {}
        }
    }

    /// Remove `target_id` WITHOUT closing its session, collapsing the
    /// split around it. Used when a pane moves (tab dragged to split):
    /// unlike [`PaneNode::remove_leaf`], the backend keeps running and
    /// the tab is returned to the caller. Returns
    /// `(remaining_node_or_none, taken_tab_or_none)`.
    fn take_leaf(self, target_id: &str) -> (Option<PaneNode>, Option<TerminalTab>) {
        match self {
            PaneNode::Leaf(t) => {
                if t.id == target_id {
                    (None, Some(t))
                } else {
                    (Some(PaneNode::Leaf(t)), None)
                }
            }
            PaneNode::Empty => (None, None),
            PaneNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let (f_rem, f_taken) = first.take_leaf(target_id);
                if f_taken.is_some() {
                    return match f_rem {
                        Some(f) => (
                            Some(PaneNode::Split {
                                dir,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            f_taken,
                        ),
                        None => (Some(*second), f_taken),
                    };
                }
                let first_box = f_rem.map(Box::new).unwrap();
                let (s_rem, s_taken) = second.take_leaf(target_id);
                if s_taken.is_some() {
                    return match s_rem {
                        Some(s) => (
                            Some(PaneNode::Split {
                                dir,
                                ratio,
                                first: first_box,
                                second: Box::new(s),
                            }),
                            s_taken,
                        ),
                        None => (Some(*first_box), s_taken),
                    };
                }
                (
                    Some(PaneNode::Split {
                        dir,
                        ratio,
                        first: first_box,
                        second: s_rem.map(Box::new).unwrap(),
                    }),
                    None,
                )
            }
        }
    }

    /// Close and remove every leaf whose profile id is in `deleted_ids`,
    /// collapsing splits whose children become empty.
    fn remove_profiles(self, deleted_ids: &BTreeSet<String>) -> Option<PaneNode> {
        match self {
            PaneNode::Leaf(t) => {
                if deleted_ids.contains(&t.profile.id) {
                    t.backend.close();
                    None
                } else {
                    Some(PaneNode::Leaf(t))
                }
            }
            PaneNode::Empty => None,
            PaneNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                match (
                    first.remove_profiles(deleted_ids),
                    second.remove_profiles(deleted_ids),
                ) {
                    (Some(f), Some(s)) => Some(PaneNode::Split {
                        dir,
                        ratio,
                        first: Box::new(f),
                        second: Box::new(s),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }

    /// Update the split ratio at `path` (sequence of `false` = first, `true` = second).
    fn set_split_ratio(&mut self, path: &[bool], new_ratio: f32) -> bool {
        match (self, path.split_first()) {
            (PaneNode::Split { ratio, .. }, None) => {
                *ratio = new_ratio.clamp(0.15, 0.85);
                true
            }
            (PaneNode::Split { first, second, .. }, Some((go_second, rest))) => {
                if *go_second {
                    second.set_split_ratio(rest, new_ratio)
                } else {
                    first.set_split_ratio(rest, new_ratio)
                }
            }
            _ => false,
        }
    }

    /// Removes `target_id` if present. Returns `(remaining_node_or_none, removed_bool)`.
    fn remove_leaf(self, target_id: &str) -> (Option<PaneNode>, bool) {
        match self {
            PaneNode::Leaf(t) => {
                if t.id == target_id {
                    t.backend.close();
                    (None, true)
                } else {
                    (Some(PaneNode::Leaf(t)), false)
                }
            }
            PaneNode::Empty => (None, false),
            PaneNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let (f_rem, f_removed) = first.remove_leaf(target_id);
                if f_removed {
                    return match f_rem {
                        Some(f) => (
                            Some(PaneNode::Split {
                                dir,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            true,
                        ),
                        None => (Some(*second), true),
                    };
                }
                let first_box = f_rem.map(Box::new).unwrap();
                let (s_rem, s_removed) = second.remove_leaf(target_id);
                if s_removed {
                    return match s_rem {
                        Some(s) => (
                            Some(PaneNode::Split {
                                dir,
                                ratio,
                                first: first_box,
                                second: Box::new(s),
                            }),
                            true,
                        ),
                        None => (Some(*first_box), true),
                    };
                }
                (
                    Some(PaneNode::Split {
                        dir,
                        ratio,
                        first: first_box,
                        second: s_rem.map(Box::new).unwrap(),
                    }),
                    false,
                )
            }
        }
    }
}

#[derive(Clone)]
struct DragHost {
    id: String,
    name: String,
}

impl Render for DragHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2p5()
            .py_1()
            .rounded(px(6.0))
            .bg(c(0x25282ee8))
            .border_1()
            .border_color(c(0x38bdf888))
            .shadow_md()
            .text_size(px(12.0))
            .text_color(c(0xf4f5f8ff))
            .child(self.name.clone())
    }
}

struct TabGroup {
    id: String,
    pinned: bool,
    root: PaneNode,
    active_pane_id: String,
}

impl TabGroup {
    fn active_pane(&self) -> Option<&TerminalTab> {
        self.root.find(&self.active_pane_id)
    }

    fn active_pane_mut(&mut self) -> Option<&mut TerminalTab> {
        self.root.find_mut(&self.active_pane_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarTab {
    Sessions,
    Snippets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    Search,
    QuickTarget,
    QuickPassword,
    FormName,
    FormHost,
    FormPort,
    FormUser,
    FormPassword,
    FormProxyJump,
    FormPortForwards,
    ComposeInput,
    PaletteQuery,
    SftpPath,
    SftpNewFolder,
    SftpUploadLocal,
    RenameGroup,
    RenameHost,
    NewFolder,
    DownloadDir,
    SnippetTitle,
    SnippetCommand,
    TermSearch,
}

/// Sections of the settings sheet (sidebar navigation).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Appearance,
    Terminal,
    FileManager,
    Transfer,
    Shortcuts,
    About,
}

/// In-app update state (Settings → 关于）. Checking also runs silently
/// once at startup; downloading/installing only ever starts from an
/// explicit click.
#[derive(Clone)]
enum UpdateUiState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Downloading { info: UpdateInfo, done: u64, total: u64 },
    ReadyToRestart { version: String },
    Failed(String),
}

enum UpdateEvent {
    Checked {
        result: Result<UpdateCheckOutcome, String>,
        manual: bool,
    },
    Progress(u64, u64),
    Installed(Result<(), String>),
}

#[derive(Clone)]
enum ContextTarget {
    Host(String),
    Group(String),
    Tab(String),
    SidebarBlank,
    TerminalPane {
        tab_idx: usize,
        pane_id: String,
        has_selection: bool,
        clicked_url: Option<String>,
        multi_pane: bool,
    },
    FinderFile {
        pane_id: String,
        name: String,
        full_path: String,
        is_dir: bool,
        is_local: bool,
    },
}

struct ContextMenuState {
    target: ContextTarget,
    x: Pixels,
    y: Pixels,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BroadcastScope {
    CurrentTabSplits,
    AllConnectedTabs,
}

struct NewSshForm {
    open: bool,
    editing_id: Option<String>,
    kind: SessionKind,
    name: String,
    host: String,
    port: String,
    user: String,
    password: String,
    proxy_jump: String,
    port_forwards: String,
}

impl Default for NewSshForm {
    fn default() -> Self {
        Self {
            open: false,
            editing_id: None,
            kind: SessionKind::Ssh,
            name: String::new(),
            host: String::new(),
            port: "22".to_string(),
            user: "root".to_string(),
            password: String::new(),
            proxy_jump: String::new(),
            port_forwards: String::new(),
        }
    }
}

/// Owner execute bit of an `ls -l` permission string ("-rwxr-xr-x").
/// Used to pick the terminal icon for runnable files with no known type.
fn remote_is_exec(perms: &str) -> bool {
    perms.as_bytes().get(3) == Some(&b'x')
}

/// Where an external file drag is currently hovering.
#[derive(Clone, PartialEq, Eq)]
enum DropTarget {
    Sftp,
    Terminal(String),     // pane id
    FinderLocal(String),  // pane id
    FinderRemote(String), // pane id
}

/// A remote file being dragged out of a Remote Finder pane onto a Local pane
/// (download) or another Remote SSH pane (server-to-server direct transfer).
#[derive(Clone)]
struct DragRemoteFile {
    source_pane_id: String,
    remote_path: String,
    name: String,
    is_dir: bool,
    is_light: bool,
}

/// A local file being dragged out of the drawer (onto a terminal pane or
/// the server listing) to upload it.
#[derive(Clone)]
struct DragLocalFile {
    path: PathBuf,
    name: String,
    is_dir: bool,
    /// Theme at drag start (see DragPane).
    is_light: bool,
}

/// A split pane being dragged by its title bar, to swap positions
/// with another pane in the same tab.
#[derive(Clone)]
struct DragPane {
    pane_id: String,
    title: String,
    /// Theme at drag start: the ghost is rendered by `Render` with no
    /// theme access, so the payload carries it.
    is_light: bool,
}

/// A tab being dragged out of the tab bar, to split a pane: dropping
/// it on a pane edge opens the tab's session in a new pane there.
#[allow(dead_code)]
#[derive(Clone)]
struct DragTab {
    group_idx: usize,
    pane_id: String,
    title: String,
    /// Theme at drag start (see DragPane).
    is_light: bool,
}

/// Which part of a pane a dragged tab is hovering: an edge splits the
/// pane there, the center does nothing (never silently replaces or
/// closes the session under the cursor).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DropZone {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

/// Drag ghost container, theme-aware: the old hardcoded dark pill
/// (bg 0x25282ee8, sky border) was near-invisible on a dark background
/// and wrong on a light one. Light: white pill, system-blue border,
/// dark text. Dark: deep-base pill, macOS dark-blue border, light text.
fn drag_ghost_base(is_light: bool) -> gpui::Div {
    div()
        .px_2p5()
        .py_1()
        .rounded(px(6.0))
        .bg(if is_light {
            c(0xffffffe8)
        } else {
            c(0x1e1f24e8)
        })
        .border_1()
        .border_color(if is_light {
            c(0x007aff88)
        } else {
            c(0x0a84ff88)
        })
        .shadow_md()
        .flex()
        .items_center()
        .gap_1p5()
        .text_size(px(12.0))
        .text_color(if is_light {
            c(0x1d1d1fff)
        } else {
            c(0xf4f5f8ff)
        })
}

fn drag_ghost(label: String, is_light: bool) -> impl IntoElement {
    drag_ghost_base(is_light).child(label)
}

impl Render for DragPane {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        drag_ghost(format!("⇄ {}", self.title), self.is_light)
    }
}

impl Render for DragTab {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        drag_ghost(format!("⤢ {}", self.title), self.is_light)
    }
}

impl Render for DragLocalFile {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        drag_ghost_base(self.is_light)
            .child(icon(
                file_icon_for(&self.name, self.is_dir, false),
                13.0,
                if self.is_light {
                    c(0x1d1d1fff)
                } else {
                    c(0xf4f5f8ff)
                },
            ))
            .child(self.name.clone())
    }
}

impl Render for DragRemoteFile {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        drag_ghost_base(self.is_light)
            .child(icon(
                file_icon_for(&self.name, self.is_dir, false),
                13.0,
                if self.is_light {
                    c(0x1d1d1fff)
                } else {
                    c(0xf4f5f8ff)
                },
            ))
            .child(self.name.clone())
    }
}

/// One SFTP transfer shown in the drawer (and summarized in the status bar).
struct TransferItem {
    id: u64,
    direction: TransferDirection,
    name: String,
    local_path: String,
    remote_path: String,
    transferred: u64,
    total: Option<u64>,
    speed_bps: u64,
    eta_secs: Option<u64>,
    state: TransferState,
    error: Option<String>,
    control: TransferControl,
    rx: Receiver<TransferProgress>,
    started_epoch: u64,
    /// Wrote via `sudo -n` (remote file is root-owned).
    elevated: bool,
    /// Failed: unwritable dir and sudo needs a password.
    admin_denied: bool,
    /// Session profile id, so a failed record can be retried.
    profile_id: String,
}

impl TransferItem {
    /// Snapshot this transfer as a finished history record. Only call
    /// once the transfer has reached a terminal state.
    fn to_record(&self) -> TransferRecord {
        let finished = now_epoch();
        TransferRecord {
            id: self.id,
            direction: self.direction,
            name: self.name.clone(),
            local_path: self.local_path.clone(),
            remote_path: self.remote_path.clone(),
            transferred: self.transferred,
            total: self.total,
            state: self.state,
            error: self.error.clone(),
            started_at: self.started_epoch,
            finished_at: finished,
            duration_secs: finished.saturating_sub(self.started_epoch),
            elevated: self.elevated,
            admin_denied: self.admin_denied,
            profile_id: Some(self.profile_id.clone()),
        }
    }
}

/// Status line for one finished history record.
/// One finished history record row, kept compact on purpose: a single
/// line (name + status + size + time) with "open in Finder" and
/// dismiss actions. No progress bar, no speed/ETA, no
/// "server x → local y" path line — a finished transfer is done.
/// A failed record shows its FULL error underneath, wrapping onto
/// multiple lines, so the reason (e.g. "Permission denied") is never
/// hidden behind a truncation.
fn history_row(p: AppTheme, cx: &mut Context<WeShellApp>, r: &TransferRecord) -> impl IntoElement {
    let id = r.id;
    let arrow = match r.direction {
        TransferDirection::Download => "↓",
        TransferDirection::Upload => "↑",
    };
    let (status_text, status_color) = match r.state {
        TransferState::Done => ("已完成", c(0x16a34aff)),
        TransferState::Failed => ("失败", c(0xef4444ff)),
        TransferState::Cancelled => ("已取消", p.text_muted),
        TransferState::Running => ("进行中", p.text_muted),
    };
    let size = match r.total {
        Some(tot) if tot > 0 => human_size(tot),
        _ => human_size(r.transferred),
    };
    let local_path = r.local_path.clone();
    let error_text = if matches!(r.state, TransferState::Failed) {
        Some(
            r.error
                .clone()
                .unwrap_or_else(|| "未知错误".to_string()),
        )
    } else {
        None
    };
    div()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(p.border_subtle)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(p.text_primary)
                        .child(format!("{arrow} {}", r.name)),
                )
                .child(
                    div()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(p.bg_elevated)
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(status_color)
                        .child(status_text),
                )
                // Admin uploads land root-owned: say so on the record,
                // so the user is never surprised by the owner later.
                .when(r.elevated, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(p.accent_soft)
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent)
                            .child("管理员上传"),
                    )
                })
                .child(
                    div()
                        .font_family("Menlo")
                        .text_size(px(10.0))
                        .text_color(p.text_muted)
                        .child(format!("{size} · {}", format_time(r.finished_at))),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("history-reveal-{id}")))
                        .p_1()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(p.bg_hover))
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            reveal_in_finder(&local_path);
                            cx.notify();
                        }))
                        .child(icon("icons/folder-open.svg", 12.0, p.text_muted)),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("history-dismiss-{id}")))
                        .p_1()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(p.bg_hover))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sftp.history.retain(|x| x.id != id);
                            let _ = save_transfer_history(&this.sftp.history);
                            cx.notify();
                        }))
                        .child(icon("icons/x.svg", 11.0, p.text_muted)),
                ),
        )
        .when(error_text.is_some(), |el| {
            el.child(
                div()
                    .font_family("Menlo")
                    .text_size(px(10.5))
                    .text_color(c(0xef4444ff))
                    .child(error_text.unwrap_or_default()),
            )
        })
        // Failed for lack of permission while sudo needs a password:
        // one tap retries as admin, or retargets the same file into
        // the remote home directory. Only when the record still knows
        // which session it came from.
        .when(
            matches!(r.state, TransferState::Failed)
                && r.admin_denied
                && r.profile_id.is_some(),
            |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id(SharedString::from(format!("history-retry-admin-{id}")))
                                .px_2()
                                .py_1()
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(p.accent)
                                .text_size(px(11.0))
                                .text_color(p.accent)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.retry_failed_upload(id, true);
                                    cx.notify();
                                }))
                                .child("用管理员身份重试"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("history-retry-home-{id}")))
                                .px_2()
                                .py_1()
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(p.border_strong)
                                .text_size(px(11.0))
                                .text_color(p.text_secondary)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.retry_failed_upload_to_home(id);
                                    cx.notify();
                                }))
                                .child("改传到家目录"),
                        ),
                )
            },
        )
}

/// One entry in the local file browser (read straight from the Mac's
/// filesystem via std::fs, no SSH involved).
#[allow(dead_code)]
#[derive(Clone)]
struct LocalEntry {
    name: String,
    is_dir: bool,
    size: u64,
    executable: bool,
    /// Modification time, Unix seconds (0 = unknown).
    modified: u64,
    /// Unix permission string, e.g. "drwxr-xr-x" / "-rw-r--r--".
    perms: String,
}

struct LocalBrowserState {
    current_path: PathBuf,
    entries: Vec<LocalEntry>,
}

fn load_local_entries(path: &PathBuf) -> Vec<LocalEntry> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let (is_dir, size, executable, modified, perms) = e.metadata().map(|m| {
                // Unix mode bits where available; Windows has no mode,
                // so synthesize one from the readonly flag (the perms
                // column stays informative, executable detection falls
                // back to the file extension below).
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    m.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode: u32 = if m.is_dir() {
                    0o40755
                } else if m.permissions().readonly() {
                    0o100444
                } else {
                    0o100644
                };
                let kind = if m.is_dir() {
                    'd'
                } else if m.file_type().is_symlink() {
                    'l'
                } else {
                    '-'
                };
                let mut s = String::with_capacity(10);
                s.push(kind);
                for shift in [6, 3, 0] {
                    let bits = (mode >> shift) & 0o7;
                    s.push(if bits & 0o4 != 0 { 'r' } else { '-' });
                    s.push(if bits & 0o2 != 0 { 'w' } else { '-' });
                    s.push(if bits & 0o1 != 0 { 'x' } else { '-' });
                }
                (
                    m.is_dir(),
                    if m.is_file() { m.len() } else { 0 },
                    !m.is_dir()
                        && (mode & 0o111 != 0
                            || matches!(
                                name.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref(),
                                Some("exe" | "bat" | "cmd" | "com")
                            )),
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    s,
                )
            })
            .unwrap_or((false, 0, false, 0, "----------".to_string()));
            out.push(LocalEntry {
                name,
                is_dir,
                size,
                executable,
                modified,
                perms,
            });
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

impl Default for LocalBrowserState {
    fn default() -> Self {
        let start = dirs::download_dir()
            .filter(|p| p.is_dir())
            .or_else(|| dirs::home_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        let entries = load_local_entries(&start);
        Self {
            current_path: start,
            entries,
        }
    }
}

/// Which file tab is showing in the drawer (服务器 / 本地).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileTab {
    Server,
    Local,
}

/// Which drawer sections are folded (session-only, not persisted).
/// Folded sections free their space for the remaining ones.
/// (The files area used to have its own fold arrow; it was removed in
/// round 10 — the 服务器/本地 tabs already switch it, so a second
/// collapse control was redundant.)
struct SftpCollapsed {
    transfers: bool,
}

impl Default for SftpCollapsed {
    fn default() -> Self {
        Self { transfers: true }
    }
}

/// A single-shot SFTP operation in flight (mkdir / delete). Uploads go
/// through the transfer list instead and have their own progress rows.
#[derive(Clone, PartialEq, Eq)]
enum SftpOp {
    Mkdir,
    Delete(String), // full remote path
}

/// Braille spinner frame, shared by the connecting panel and the SFTP
/// operation indicators. Driven by `spinner_frame` (16ms tick).
fn spinner_char(frame: u64) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(frame % 10) as usize]
}

/// A remote delete waiting for the user to confirm it in the modal.
#[derive(Clone)]
struct PendingDelete {
    path: String,
    name: String,
    is_dir: bool,
    /// When triggered from a specific Finder pane (even an inactive split pane),
    /// delete on THAT pane's SSH server rather than `active_ssh_profile()`.
    pane_id: Option<String>,
}

/// A sidebar host / folder delete waiting for the user to confirm it
/// in the modal. Same overlay contract as the SFTP delete
/// confirmation: backdrop click / Esc / Enter cancel (cancel is the
/// default); only the red 删除 button deletes. Running sessions are
/// never closed by a delete — the dialog says so explicitly, and the
/// panes keep their cloned profile until the user closes them.
#[derive(Clone)]
enum PendingHostDelete {
    Host {
        id: String,
        name: String,
        addr: String,
        running: usize,
    },
    Folder {
        name: String,
        host_count: usize,
        running: usize,
    },
}

struct SftpState {
    open: bool,
    current_path: String,
    /// Directory the currently displayed entries were listed from.
    /// Row clicks (open / download / delete) join onto this, not the
    /// live current_path: cd-sync may already have moved current_path
    /// while the old entries are still on screen, which used to send
    /// the click to a path that does not exist.
    listed_path: String,
    entries: Vec<RemoteEntry>,
    loading: bool,
    status_msg: Option<String>,
    new_folder_open: bool,
    new_folder_name: String,
    upload_open: bool,
    upload_local_path: String,
    list_rx: Option<Receiver<anyhow::Result<(String, Vec<RemoteEntry>)>>>,
    op_rx: Option<Receiver<anyhow::Result<String>>>,
    edit_rxs: Vec<Receiver<anyhow::Result<String>>>,
    /// Remote home directory, learned from the first listing (the shell
    /// reports `pwd`); used to expand `~` from the prompt so the cd-sync
    /// comparison never flip-flops between `~` and `/home/<user>`.
    remote_home: Option<String>,
    /// Normalized path of the listing currently in flight, if any, and
    /// when it started — lets refresh_sftp dedup and the tick loop time
    /// out a listing whose channel never delivers.
    list_in_flight: Option<String>,
    list_started_at: Option<Instant>,
    transfers: Vec<TransferItem>,
    /// Finished transfers, newest first; loaded from disk at startup and
    /// persisted on every finish / dismiss / clear (max 50).
    history: Vec<TransferRecord>,
    local: LocalBrowserState,
    collapsed: SftpCollapsed,
    /// Which transfer tab is showing (↑ 上传 / ↓ 下载). Starting a
    /// transfer switches to its direction so the running row is visible.
    transfer_tab: TransferDirection,
    /// Which file tab is showing in the drawer (服务器 / 本地).
    file_tab: FileTab,
    /// The ⋮ drawer menu (position / show-local shortcuts) is open.
    menu_open: bool,
    confirm_delete: Option<PendingDelete>,
    /// Single-shot op (mkdir / delete) currently running, if any.
    /// While set, its button shows a spinner and repeat clicks are ignored.
    op_busy: Option<SftpOp>,
    /// Id of the pane the server area is currently showing. The drawer
    /// is global state, so without this it kept showing the previous
    /// session's listing after the tab was closed or the active pane
    /// became a local terminal. `sync_drawer_session` (16ms tick) keeps
    /// this in step with the active pane and clears the server area
    /// whenever the pane changes to one with no SSH session.
    drawer_pane_id: Option<String>,
    /// Shared horizontal scroll handle for the file table: the header
    /// row and the body rows are separate scrollable divs, synced in
    /// the tick loop so the columns stay aligned.
    files_scroll: ScrollHandle,
    /// Header's own handle: the header must follow the body's x offset
    /// but never its y offset, so the two divs cannot share one handle.
    files_header_scroll: ScrollHandle,
    /// Last x offset applied to the header, so the tick loop only
    /// writes when it actually changed.
    files_scroll_x_last: f32,
}

impl Default for SftpState {
    fn default() -> Self {
        Self {
            open: false,
            current_path: ".".to_string(),
            listed_path: ".".to_string(),
            entries: Vec::new(),
            loading: false,
            status_msg: None,
            new_folder_open: false,
            new_folder_name: String::new(),
            upload_open: false,
            upload_local_path: String::new(),
            list_rx: None,
            op_rx: None,
            edit_rxs: Vec::new(),
            remote_home: None,
            list_in_flight: None,
            list_started_at: None,
            transfers: Vec::new(),
            history: Vec::new(),
            local: LocalBrowserState::default(),
            collapsed: SftpCollapsed::default(),
            transfer_tab: TransferDirection::Download,
            file_tab: FileTab::Server,
            menu_open: false,
            confirm_delete: None,
            op_busy: None,
            drawer_pane_id: None,
            files_scroll: ScrollHandle::new(),
            files_header_scroll: ScrollHandle::new(),
            files_scroll_x_last: 0.0,
        }
    }
}

enum PendingOverwrite {
    Upload {
        profile: SessionProfile,
        files: Vec<(PathBuf, String)>,
        conflict_names: Vec<String>,
    },
    Download {
        profile: SessionProfile,
        remote_path: String,
        local_path: PathBuf,
        name: String,
    },
    Relay {
        src_profile: SessionProfile,
        src_remote_path: String,
        dst_profile: SessionProfile,
        dst_dir: String,
        dst_pane_id: String,
        name: String,
    },
}

fn append_unique_suffix(name: &str, n: usize) -> String {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if !stem.is_empty() {
            return format!("{stem} ({n}).{ext}");
        }
    }
    format!("{name} ({n})")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FinderViewMode {
    Grid,
    List,
}

struct PaneFinderState {
    is_local: bool,
    path: String,
    listed_path: String,
    entries: Vec<RemoteEntry>,
    loading: bool,
    rx: Option<Receiver<anyhow::Result<(String, Vec<RemoteEntry>)>>>,
    view_mode: FinderViewMode,
    selected_name: Option<String>,
}

fn local_entries_as_remote(path: &PathBuf) -> Vec<RemoteEntry> {
    load_local_entries(path)
        .into_iter()
        .map(|e| RemoteEntry {
            name: e.name,
            is_dir: e.is_dir,
            size: e.size,
            perms: e.perms,
            owner: String::new(),
            modified: e.modified.to_string(),
        })
        .collect()
}

struct MonitorState {
    open: bool,
    stats: Option<ServerStats>,
    last_fetch: Option<Instant>,
    rx: Option<Receiver<anyhow::Result<ServerStats>>>,
    /// Per-pane live stats when multiple SSH panes are split side-by-side.
    pane_stats: BTreeMap<String, ServerStats>,
    pane_rxs: BTreeMap<String, Receiver<anyhow::Result<ServerStats>>>,
    pane_last_fetch: BTreeMap<String, Instant>,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            open: false,
            stats: None,
            last_fetch: None,
            rx: None,
            pane_stats: BTreeMap::new(),
            pane_rxs: BTreeMap::new(),
            pane_last_fetch: BTreeMap::new(),
        }
    }
}

pub(crate) struct WeShellApp {
    profiles: Vec<SessionProfile>,
    snippets: Vec<UserSnippet>,
    new_snippet_open: bool,
    new_snippet_title: String,
    new_snippet_cmd: String,
    tabs: Vec<TabGroup>,
    active_tab: usize,
    sidebar_open: bool,
    sidebar_tab: SidebarTab,
    theme_id: ThemeId,
    font_size_px: f32,
    font_family: String,
    pinch_accum: f32,
    highlight_enabled: bool,
    highlight_rules: Vec<HighlightRule>,
    session_logging: bool,
    strict_host_key: bool,
    copy_on_select: bool,
    autosuggest_enabled: bool,
    command_history: BTreeMap<String, Vec<String>>,
    suggest_selected: usize,
    suggest_dismissed_input: Option<String>,
    suggest_last_input: String,
    right_click_mode: RightClickMode,
    context_menu_items: Vec<ContextMenuItemPref>,
    compose_open: bool,
    compose_input: String,
    compose_scope: BroadcastScope,
    cursor_style: CursorStyle,
    settings_open: bool,
    /// Settings is fading out: still mounted (and still swallowing
    /// mouse events) until `settings_close_at`, then unmounted by
    /// the tick loop. Reopening mid-fade just retargets the spring.
    settings_closing: bool,
    settings_close_at: Option<Instant>,
    /// Which section of the settings window is showing.
    settings_section: SettingsSection,
    /// In-app update state + worker event channel.
    update_state: UpdateUiState,
    /// Cumulative published release notes (newest-first) fetched from GitHub Releases.
    update_releases: Vec<ReleaseEntry>,
    update_tx: std::sync::mpsc::Sender<UpdateEvent>,
    update_rx: Receiver<UpdateEvent>,
    /// The "恢复默认设置" two-step confirmation dialog is open.
    reset_prefs_confirm: bool,
    /// A sidebar host / folder delete is waiting for confirmation.
    /// None means no delete confirmation is open.
    confirm_delete_host: Option<PendingHostDelete>,
    ip_mode: IpDisplayMode,
    /// Show the 本地 tab in the file manager (settings, persisted).
    show_local_files: bool,
    /// Where the file manager docks (settings, persisted).
    drawer_position: DrawerPosition,
    /// Download target directory (settings, persisted). `None` means
    /// "ask every time" — a folder picker pops up on each download.
    download_dir: Option<String>,
    /// Editable text of the download-directory setting in the modal.
    download_dir_text: String,
    search_query: String,
    quick_target: String,
    quick_password: String,
    palette_open: bool,
    palette_query: String,
    collapsed_groups: BTreeSet<String>,
    extra_folders: Vec<String>,
    new_folder_open: bool,
    new_folder_name: String,
    renaming_group: Option<String>,
    renaming_group_text: String,
    renaming_host: Option<String>,
    renaming_host_text: String,
    context_menu: Option<ContextMenuState>,
    active_input: Option<ActiveField>,
    /// True when the user pressed ⌘A or double-clicked inside the active input box.
    input_selected_all: bool,
    /// Optional character-range selection `(start, end)` from mouse dragging inside an input box.
    input_sel_range: Option<(usize, usize)>,
    /// Live mouse drag selection state for any text input box in the app.
    input_drag_field: Option<ActiveField>,
    input_drag_start_x: f32,
    /// Password visibility toggles ("小眼睛") for SSH form & Quick Connect.
    show_form_password: bool,
    show_quick_password: bool,
    /// Live IME composition state (terminal pane / active input box).
    /// See `ime.rs`: the terminal side remembers its pane, so a
    /// switch drops a stale composition instead of committing it in
    /// the wrong pane.
    ime: ImeState,
    focus_handle: FocusHandle,
    ssh_form: NewSshForm,
    sftp: SftpState,
    monitor: MonitorState,
    spinner_frame: u64,
    /// Cursor-blink phase (true = caret/cursor visible). Computed in
    /// the 16ms tick from `blink_epoch` (~550ms half-period, macOS
    /// terminal rhythm); only phase flips notify, so the repaint cost
    /// is ~2 frames/second, not 60.
    cursor_blink_on: bool,
    /// App start, the blink clock's epoch.
    blink_epoch: Instant,
    toast_msg: Option<String>,
    toast_at: Option<Instant>,
    /// Floating borderless zoom HUD timer (auto-dismisses after ~2.5s).
    zoom_hud_at: Option<Instant>,
    /// Standalone "检查更新" modal triggered by clicking the status-bar version.
    update_modal_open: bool,
    drop_hover: Option<DropTarget>,
    /// Live local cursor position inside the hovered file-drop target (drives
    /// the cursor-tracking spacetime portal vortex).
    drop_cursor_pos: Option<Point<Pixels>>,
    /// Brief (~420ms) post-drop implosion + shockwave burst at the drop point.
    portal_burst: Option<(DropTarget, Option<Point<Pixels>>, Instant)>,
    /// (Pane id, drop zone) currently hovered by a pane drag (swap or re-split).
    pane_drop_target: Option<(String, DropZone)>,
    /// Last live-reflow action applied during an active pane drag (prevents jitter).
    pane_drag_last_move: Option<(String, DropZone)>,
    /// Cooldown timestamp + cursor point after a live pane reflow to prevent flicker.
    pane_drag_cooldown: Option<(Instant, Point<Pixels>)>,
    /// (Pane id, edge zone) currently hovered by a tab drag (split target).
    tab_drop_target: Option<(String, DropZone)>,
    /// Tab index currently hovered while reordering tabs in the top tab bar.
    tab_bar_drop_idx: Option<usize>,
    /// Live split-divider drag state for resizing adjacent split panes.
    split_resize: Option<SplitResizeState>,
    /// True when dragging a split pane (`DragPane`) up onto the top tab bar to
    /// detach it back into its own top-level tab.
    tab_strip_pane_drop: bool,
    /// Anti-flicker cooldown for live tab bar reordering.
    tab_reorder_cooldown: Option<Instant>,
    /// Overwrite confirmation modal for same-name file upload/download.
    confirm_overwrite: Option<PendingOverwrite>,
    /// Editor-grade `⌘F` full-scrollback terminal log search state.
    term_search_open: bool,
    term_search_query: String,
    term_search_case: bool,
    term_search_regex: bool,
    term_search_regex_err: bool,
    term_search_matches: Vec<crate::terminal::TermSearchMatch>,
    term_search_idx: usize,
    /// Per-pane macOS Finder file mode state (keyed by pane_id so right-clicking
    /// the left pane ONLY flips the left pane, never touching sibling panes).
    pane_finders: BTreeMap<String, PaneFinderState>,
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}秒")
    } else if secs < 3600 {
        format!("{}分{}秒", secs / 60, secs % 60)
    } else {
        format!("{}小时{}分", secs / 3600, (secs % 3600) / 60)
    }
}

/// Current time as epoch seconds (for transfer history timestamps).
fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Local wall-clock time of an epoch timestamp, "MM-DD HH:MM".
fn format_time(epoch: u64) -> String {
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    match time::OffsetDateTime::from_unix_timestamp(epoch as i64) {
        Ok(dt) => {
            let dt = dt.to_offset(offset);
            format!(
                "{:02}-{:02} {:02}:{:02}",
                u8::from(dt.month()),
                dt.day(),
                dt.hour(),
                dt.minute()
            )
        }
        Err(_) => String::new(),
    }
}

/// Shorten a local path by replacing the home directory with `~`.
/// Expand a leading `~/` against the user's home directory.
fn expand_tilde_path(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(s)
}

/// Resolve the configured download directory: `None` (or a blank
/// string) means "ask every time" — the caller must pop a folder
/// picker instead of downloading.
fn resolve_download_dir(pref: &Option<String>) -> Option<PathBuf> {
    match pref {
        Some(s) if !s.trim().is_empty() => Some(expand_tilde_path(s.trim())),
        _ => None,
    }
}

/// Display form of the download-directory setting for the footer and
/// the settings row.
fn download_dir_display(pref: &Option<String>) -> String {
    match resolve_download_dir(pref) {
        Some(p) => shorten_home(&p.to_string_lossy()),
        None => "未配置（每次下载时选择）".to_string(),
    }
}

/// The text shown inside the download-directory input box: the raw
/// configured string, or empty when unconfigured.
fn download_dir_text_value(pref: &Option<String>) -> String {
    match pref {
        Some(s) => s.clone(),
        None => String::new(),
    }
}

/// Make sure a download target directory exists and is writable.
/// Creates it when missing. Returns a human-readable reason on failure
/// so the UI can refuse the download BEFORE starting it.
fn download_dir_writable(dir: &PathBuf) -> Result<(), String> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err(format!(
            "下载目录无法创建：{}（{}）",
            dir.display(),
            e
        ));
    }
    match std::fs::metadata(dir) {
        Ok(m) => {
            if !m.is_dir() {
                return Err(format!("下载目录不是目录：{}", dir.display()));
            }
            if m.permissions().readonly() {
                return Err(format!("下载目录不可写：{}", dir.display()));
            }
            Ok(())
        }
        Err(e) => Err(format!("下载目录不可用：{}（{}）", dir.display(), e)),
    }
}

/// Reveal a local file in the platform file manager (Finder
/// `open -R` on macOS, Explorer `/select,` on Windows, `xdg-open` of
/// the parent on Linux); fall back to opening the parent directory
/// when the file itself is gone.
fn reveal_in_finder(path: &str) {
    let target = expand_tilde_path(path);
    let parent = target.parent().map(|p| p.to_path_buf());
    #[cfg(target_os = "macos")]
    {
        if target.exists() {
            let _ = std::process::Command::new("open")
                .args(["-R", &target.to_string_lossy()])
                .spawn();
            return;
        }
    }
    #[cfg(target_os = "windows")]
    {
        if target.exists() {
            let _ = std::process::Command::new("explorer")
                .arg(format!("/select,{}", target.to_string_lossy()))
                .spawn();
            return;
        }
    }
    if let Some(parent) = parent {
        if parent.exists() {
            #[cfg(target_os = "macos")]
            let _ = std::process::Command::new("open").arg(&parent).spawn();
            #[cfg(target_os = "windows")]
            let _ = std::process::Command::new("explorer").arg(&parent).spawn();
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            let _ = std::process::Command::new("xdg-open").arg(&parent).spawn();
        }
    }
}

fn shorten_home(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let h = home.to_string_lossy();
        if let Some(rest) = path.strip_prefix(h.as_ref()) {
            if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
                return format!("~{}", rest.replace('\\', "/"));
            }
        }
    }
    path.to_string()
}

/// Display form of a remote path: absolute paths as-is, relative ones
/// (uploads to the remote home land as bare names) as `~/...`.
fn display_remote_path(p: &str) -> String {
    let t = p.trim();
    if t.is_empty() {
        return "~".to_string();
    }
    if t.starts_with('/') || t.starts_with('~') {
        t.to_string()
    } else {
        format!("~/{t}")
    }
}

/// Truncate a string in the middle, keeping both ends visible.
fn truncate_middle(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    if max_chars < 8 {
        return chars.into_iter().take(max_chars).collect();
    }
    let head = (max_chars - 1) / 2;
    let tail = max_chars - 1 - head;
    format!(
        "{}…{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}

/// One path line for a transfer row: both ends always visible.
fn transfer_path_line(direction: TransferDirection, local_path: &str, remote_path: &str) -> String {
    let local = truncate_middle(&shorten_home(local_path), 30);
    let remote = truncate_middle(&display_remote_path(remote_path), 30);
    match direction {
        TransferDirection::Download => format!("服务器 {remote} → 本地 {local}"),
        TransferDirection::Upload => format!("本地 {local} → 服务器 {remote}"),
    }
}

/// Expand a dropped path into (local file, remote path) pairs, recursing
/// into directories. Empty directories contribute nothing.
fn collect_upload_files(local: &PathBuf, remote_path: &str, out: &mut Vec<(PathBuf, String)>) {
    if local.is_dir() {
        if let Ok(rd) = std::fs::read_dir(local) {
            for entry in rd.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let child_remote = WeShellApp::remote_join(remote_path, &name);
                collect_upload_files(&path, &child_remote, out);
            }
        }
    } else if local.is_file() {
        out.push((local.to_path_buf(), remote_path.to_string()));
    }
}

static NEXT_UI_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

/// Status line for one transfer row in the drawer.
fn transfer_status_line(t: &TransferItem) -> String {
    match t.state {
        TransferState::Running => {
            if t.control.is_paused() {
                // Frozen, but still informative: percent + amounts, no
                // speed/ETA (the backend already reports speed 0).
                let pct = match t.total {
                    Some(tot) if tot > 0 => {
                        format!("{:.0}%", t.transferred as f64 / tot as f64 * 100.0)
                    }
                    _ => "…".to_string(),
                };
                return format!(
                    "已暂停 · {} · {} / {}",
                    pct,
                    human_size(t.transferred),
                    t.total.map(human_size).unwrap_or_else(|| "?".to_string())
                );
            }
            let pct = match t.total {
                Some(tot) if tot > 0 => {
                    format!("{:.0}%", t.transferred as f64 / tot as f64 * 100.0)
                }
                _ => "…".to_string(),
            };
            let mut s = format!(
                "{} · {} / {} · {}/s",
                pct,
                human_size(t.transferred),
                t.total.map(human_size).unwrap_or_else(|| "?".to_string()),
                human_size(t.speed_bps)
            );
            if let Some(eta) = t.eta_secs {
                s.push_str(&format!(" · 剩余 {}", format_eta(eta)));
            }
            if t.elevated {
                s.push_str(" · 以管理员身份上传");
            }
            s
        }
        TransferState::Done => {
            if t.elevated {
                "已完成 · 以管理员身份上传（文件属主 root）".to_string()
            } else {
                "已完成".to_string()
            }
        }
        TransferState::Cancelled => "已取消".to_string(),
        TransferState::Failed => format!(
            "失败：{}",
            t.error.clone().unwrap_or_else(|| "未知错误".to_string())
        ),
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct TermSuggestion {
    full_text: String,
    suffix: String,
    source: &'static str,
    detail: Option<String>,
}

const BUILTIN_OPS_COMMANDS: &[&str] = &[
    "ls -lah",
    "ls -lt",
    "pwd",
    "clear",
    "top",
    "htop",
    "df -h",
    "du -sh *",
    "free -h",
    "uptime",
    "uname -a",
    "whoami",
    "ps aux | grep ",
    "ss -tulnp",
    "netstat -tulnp",
    "lsof -i :",
    "ip addr",
    "ping -c 4 ",
    "curl -I ",
    "curl -sS ",
    "nc -zv ",
    "tail -f ",
    "tail -n 100 ",
    "head -n 50 ",
    "grep -rn ",
    "find . -name ",
    "chmod +x ",
    "chown -R ",
    "tar -zxvf ",
    "tar -zcvf ",
    "rsync -avz --progress ",
    "scp -r ",
    "kill -9 ",
    "systemctl status ",
    "systemctl restart ",
    "systemctl reload ",
    "systemctl start ",
    "systemctl stop ",
    "journalctl -u ",
    "journalctl -n 100 --no-pager",
    "journalctl -f -n 100",
    "nginx -t && systemctl reload nginx",
    "docker ps -a",
    "docker images",
    "docker logs -f --tail 100 ",
    "docker exec -it ",
    "docker compose up -d",
    "docker compose down",
    "docker compose logs -f",
    "docker compose ps",
    "docker stats",
    "kubectl get pods -A",
    "kubectl get nodes -o wide",
    "kubectl logs -f ",
    "kubectl describe pod ",
    "kubectl exec -it ",
    "git status",
    "git pull",
    "git push",
    "git log --oneline -n 20",
    "git diff",
    "git branch -a",
    "git checkout -b ",
    "ssh-keygen -t ed25519",
];

impl WeShellApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = load_profiles();
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        // Load persisted transfer history; keep new transfer ids above any
        // id already stored on disk so rows stay unique.
        let mut history = load_transfer_history();
        history.truncate(50);
        let max_hist_id = history.iter().map(|r| r.id).max().unwrap_or(0);
        NEXT_UI_TRANSFER_ID.store(max_hist_id + 1, Ordering::SeqCst);

        // Preferences (theme, font, drawer, …); missing file/fields fall
        // back to defaults, so old installs keep working.
        let prefs = load_preferences();

        let (update_tx, update_rx) = mpsc::channel::<UpdateEvent>();
        // Silent update check at startup: failures are swallowed,
        // a newer published release only surfaces as a toast plus
        // the 关于 section state — never a modal, never a download.
        {
            let tx = update_tx.clone();
            std::thread::spawn(move || {
                let result = update::check_for_update_with_history();
                let _ = tx.send(UpdateEvent::Checked {
                    result,
                    manual: false,
                });
            });
        }

        let app = Self {
            profiles,
            snippets: load_snippets(),
            new_snippet_open: false,
            new_snippet_title: String::new(),
            new_snippet_cmd: String::new(),
            tabs: Vec::new(),
            active_tab: 0,
            sidebar_open: true,
            sidebar_tab: SidebarTab::Sessions,
            theme_id: prefs.theme,
            font_size_px: prefs.font_size_px,
            font_family: prefs.font_family,
            pinch_accum: 0.0,
            highlight_enabled: prefs.highlight_enabled,
            highlight_rules: prefs.highlight_rules,
            session_logging: prefs.session_logging,
            strict_host_key: prefs.strict_host_key,
            copy_on_select: prefs.copy_on_select,
            autosuggest_enabled: prefs.autosuggest_enabled,
            command_history: load_command_history_map(),
            suggest_selected: 0,
            suggest_dismissed_input: None,
            suggest_last_input: String::new(),
            right_click_mode: prefs.right_click_mode,
            context_menu_items: if prefs.context_menu_items.is_empty() {
                default_context_menu_items()
            } else {
                prefs.context_menu_items
            },
            compose_open: false,
            compose_input: String::new(),
            compose_scope: BroadcastScope::CurrentTabSplits,
            cursor_style: prefs.cursor_style,
            settings_open: false,
            settings_closing: false,
            settings_close_at: None,
            settings_section: SettingsSection::Appearance,
            update_state: UpdateUiState::Idle,
            update_releases: Vec::new(),
            update_tx,
            update_rx,
            reset_prefs_confirm: false,
            confirm_delete_host: None,
            ip_mode: prefs.ip_mode,
            show_local_files: prefs.show_local_files,
            drawer_position: prefs.drawer_position,
            download_dir_text: download_dir_text_value(&prefs.download_dir),
            download_dir: prefs.download_dir,
            search_query: String::new(),
            quick_target: String::new(),
            quick_password: String::new(),
            palette_open: false,
            palette_query: String::new(),
            collapsed_groups: BTreeSet::new(),
            extra_folders: Vec::new(),
            new_folder_open: false,
            new_folder_name: String::new(),
            renaming_group: None,
            renaming_group_text: String::new(),
            renaming_host: None,
            renaming_host_text: String::new(),
            context_menu: None,
            active_input: None,
            input_selected_all: false,
            input_sel_range: None,
            input_drag_field: None,
            input_drag_start_x: 0.0,
            show_form_password: false,
            show_quick_password: false,
            ime: ImeState::new(),
            focus_handle,
            ssh_form: NewSshForm::default(),
            sftp: SftpState {
                history,
                ..Default::default()
            },
            monitor: MonitorState::default(),
            spinner_frame: 0,
            cursor_blink_on: true,
            blink_epoch: Instant::now(),
            toast_msg: None,
            toast_at: None,
            zoom_hud_at: None,
            update_modal_open: false,
            drop_hover: None,
            drop_cursor_pos: None,
            portal_burst: None,
            pane_drop_target: None,
            pane_drag_last_move: None,
            pane_drag_cooldown: None,
            tab_drop_target: None,
            split_resize: None,
            tab_bar_drop_idx: None,
            tab_strip_pane_drop: false,
            tab_reorder_cooldown: None,
            confirm_overwrite: None,
            term_search_open: false,
            term_search_query: String::new(),
            term_search_case: false,
            term_search_regex: false,
            term_search_regex_err: false,
            term_search_matches: Vec::new(),
            term_search_idx: 0,
            pane_finders: BTreeMap::new(),
        };

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let res = this.update(cx, |app, cx| {
                let mut any_changed = false;

                // Settings fade-out finished: unmount the modal.
                if app.settings_closing
                    && app
                        .settings_close_at
                        .is_some_and(|at| Instant::now() >= at)
                {
                    app.settings_open = false;
                    app.settings_closing = false;
                    app.settings_close_at = None;
                    any_changed = true;
                }
                let mut learned = Vec::new();

                // IME: drop a stale composition — one left behind by
                // a pane/tab switch, an overlay opened mid-composition
                // (⌘P / ⌘, / right-click / ⋮ menu), or an input box
                // that is no longer active. A live composition is only
                // valid while its owner still owns the IME; anything
                // else would paint or commit in the wrong place.
                // (The explicit clears at the switch points cover the
                // common paths; this is the backstop for the rest.)
                if app.active_input.is_some() {
                    if app.ime.term_marked.is_some() {
                        app.ime.clear_term();
                        any_changed = true;
                    }
                } else {
                    let term_stale = app.ime.term_marked.is_some()
                        && (!app.terminal_ime_allowed()
                            || app.term_marked_for_active_pane().is_none());
                    if term_stale {
                        app.ime.clear_term();
                        any_changed = true;
                    }
                    if app.ime.input_marked.is_some() {
                        app.ime.clear_input();
                        any_changed = true;
                    }
                }

                let session_logging = app.session_logging;
                let mut term_output_changed = false;
                for group in &mut app.tabs {
                    if group.root.drain_all(app.theme_id, session_logging, &mut learned) {
                        any_changed = true;
                        term_output_changed = true;
                    }
                }
                if term_output_changed && app.term_search_open && !app.term_search_query.is_empty() {
                    app.recompute_term_search(false);
                }
                if !learned.is_empty() {
                    for (pid, pwd) in learned {
                        if let Some(prof) = app.profiles.iter_mut().find(|p| p.id == pid) {
                            prof.auth_method = AuthMethod::Password;
                            prof.password = Some(pwd);
                        }
                    }
                    let _ = save_profiles(&app.profiles);
                    any_changed = true;
                }

                // Drain SFTP list. The channel can also die silently
                // (sender dropped) or never deliver (hung connection), so
                // both are handled here: the spinner must always resolve.
                let list_recv = app.sftp.list_rx.as_ref().map(|rx| rx.try_recv());
                match list_recv {
                    Some(Ok(res)) => {
                        let in_flight = app.sftp.list_in_flight.take();
                        app.sftp.loading = false;
                        app.sftp.list_rx = None;
                        app.sftp.list_started_at = None;
                        match res {
                            Ok((path, entries)) => {
                                // A listing requested for `~`/`.` reports
                                // the absolute home: learn it so the
                                // prompt-based cd-sync can expand `~`
                                // instead of flip-flopping.
                                if matches!(in_flight.as_deref(), Some("~") | Some(".")) {
                                    app.sftp.remote_home = Some(path.clone());
                                }
                                app.sftp.listed_path = path.clone();
                                app.sftp.current_path = path;
                                app.sftp.entries = entries;
                                app.sftp.status_msg = None;
                            }
                            Err(e) => {
                                app.sftp.status_msg =
                                    Some(format!("加载远程目录失败：{e}"));
                            }
                        }
                        any_changed = true;
                    }
                    Some(Err(TryRecvError::Disconnected)) => {
                        app.sftp.loading = false;
                        app.sftp.list_rx = None;
                        app.sftp.list_in_flight = None;
                        app.sftp.list_started_at = None;
                        app.sftp.status_msg =
                            Some("加载远程目录失败：连接已断开".to_string());
                        any_changed = true;
                    }
                    Some(Err(TryRecvError::Empty)) => {
                        // Watchdog: the backend times out at 20s, but
                        // never trust the channel to deliver at all.
                        if let Some(started) = app.sftp.list_started_at {
                            if started.elapsed() > Duration::from_secs(25) {
                                app.sftp.loading = false;
                                app.sftp.list_rx = None;
                                app.sftp.list_in_flight = None;
                                app.sftp.list_started_at = None;
                                app.sftp.status_msg = Some(
                                    "加载远程目录超时（25s），请检查网络后重试".to_string(),
                                );
                                any_changed = true;
                            }
                        }
                    }
                    None => {}
                }

                // Drain SFTP op (same never-hang rule as the listing).
                let op_recv = app.sftp.op_rx.as_ref().map(|rx| rx.try_recv());
                match op_recv {
                    Some(Ok(res)) => {
                        app.sftp.op_rx = None;
                        app.sftp.op_busy = None;
                        match res {
                            Ok(msg) => {
                                app.sftp.status_msg = Some(msg.clone());
                                app.show_toast(msg);
                                app.refresh_sftp();
                                app.refresh_all_pane_finders();
                            }
                            Err(e) => {
                                let err_msg = format!("操作失败: {e}");
                                app.sftp.status_msg = Some(err_msg.clone());
                                app.show_toast(err_msg);
                            }
                        }
                        any_changed = true;
                    }
                    Some(Err(TryRecvError::Disconnected)) => {
                        app.sftp.op_rx = None;
                        app.sftp.op_busy = None;
                        app.sftp.status_msg = Some("操作失败：连接已断开".to_string());
                        any_changed = true;
                    }
                    _ => {}
                }

                // Drain live remote-edit watchers (auto-upload notifications).
                let mut edit_toasts: Vec<String> = Vec::new();
                app.sftp.edit_rxs.retain(|rx| loop {
                    match rx.try_recv() {
                        Ok(Ok(msg)) => edit_toasts.push(msg),
                        Ok(Err(e)) => edit_toasts.push(format!("{e}")),
                        Err(TryRecvError::Empty) => return true,
                        Err(TryRecvError::Disconnected) => return false,
                    }
                });
                let any_edit_msg = !edit_toasts.is_empty();
                for msg in edit_toasts {
                    app.sftp.status_msg = Some(msg.clone());
                    app.show_toast(msg);
                    any_changed = true;
                }
                if any_edit_msg {
                    app.refresh_all_pane_finders();
                }

                // Drain SFTP transfer progress
                let mut refresh_after_upload = false;
                let mut refresh_after_download = false;
                let mut transfer_toasts: Vec<String> = Vec::new();
                let mut finished_records: Vec<TransferRecord> = Vec::new();
                for t in &mut app.sftp.transfers {
                    while let Ok(p) = t.rx.try_recv() {
                        let prev = t.state;
                        if prev != TransferState::Done && p.state == TransferState::Done {
                            match p.direction {
                                TransferDirection::Upload => refresh_after_upload = true,
                                TransferDirection::Download => refresh_after_download = true,
                            }
                            transfer_toasts.push(format!("传输完成：{}", t.name));
                        } else if prev != TransferState::Failed && p.state == TransferState::Failed
                        {
                            let detail = p
                                .error
                                .as_deref()
                                .map(|e| format!("传输失败：{}（{e}）", t.name))
                                .unwrap_or_else(|| format!("传输失败：{}", t.name));
                            transfer_toasts.push(detail);
                        }
                        t.transferred = p.transferred;
                        t.total = p.total;
                        t.speed_bps = p.speed_bps;
                        t.eta_secs = p.eta_secs;
                        t.state = p.state;
                        t.error = p.error;
                        t.elevated = p.elevated;
                        t.admin_denied = p.admin_denied;
                        if matches!(prev, TransferState::Running)
                            && !matches!(p.state, TransferState::Running)
                        {
                            finished_records.push(t.to_record());
                        }
                        any_changed = true;
                    }
                }
                for msg in transfer_toasts {
                    app.show_toast(msg);
                }
                if refresh_after_upload {
                    app.refresh_sftp();
                }
                if refresh_after_download {
                    app.refresh_local();
                }
                if refresh_after_upload || refresh_after_download {
                    app.refresh_all_pane_finders();
                }
                // Finished transfers leave the live list and become
                // persisted history (newest first, max 50).
                if !finished_records.is_empty() {
                    for r in finished_records {
                        app.sftp.history.insert(0, r);
                    }
                    app.sftp.history.truncate(50);
                    let _ = save_transfer_history(&app.sftp.history);
                    app.sftp
                        .transfers
                        .retain(|t| matches!(t.state, TransferState::Running));
                }

                // The drawer server area follows the active pane
                // (welcome page / local terminal / SSH session): sync
                // here every tick so tab/pane switches refresh within
                // one frame; structural changes call it directly too.
                app.sync_drawer_session();

                // Follow the remote cwd: if the active SSH pane's prompt
                // shows a different directory, move the SFTP drawer there
                // (and refresh the listing, but only while the drawer is
                // open). The directory itself is updated even with the
                // drawer closed so it is current when it opens.
                let mut new_cwd: Option<String> = None;
                if let Some(group) = app.tabs.get_mut(app.active_tab) {
                    if let Some(pane) = group.active_pane_mut() {
                        if pane.profile.kind == SessionKind::Ssh && pane.is_connected() {
                            new_cwd = pane.prompt_cwd();
                        }
                    }
                }
                if let Some(cwd) = new_cwd {
                    // Compare expanded forms: the prompt shows `~` while
                    // listings resolve to `/home/<user>` — without this
                    // the two spellings flip-flopped and re-triggered a
                    // listing (and its spinner) on every tick.
                    let expanded =
                        normalize_remote_path(&cwd, app.sftp.remote_home.as_deref());
                    let current = normalize_remote_path(
                        &app.sftp.current_path,
                        app.sftp.remote_home.as_deref(),
                    );
                    if expanded != current {
                        app.sftp.current_path = expanded;
                        if app.sftp.open {
                            app.refresh_sftp();
                        }
                        any_changed = true;
                    }
                }

                // Expire the post-drop portal implosion shockwave after 420ms.
                if app
                    .portal_burst
                    .as_ref()
                    .is_some_and(|(_, _, at)| at.elapsed().as_millis() >= 420)
                {
                    app.portal_burst = None;
                    any_changed = true;
                }

                // Advance the spinner / progress animation while anything is
                // connecting, transferring, listing, or running a single-shot
                // op, so the UI keeps repainting. Paused transfers are
                // excluded: a paused row must freeze — its spinner, bar,
                // and speed/ETA all stop the moment it pauses.
                let animating = app.tabs.iter().any(|g| g.root.any_connecting())
                    || app.sftp.transfers.iter().any(|t| {
                        matches!(t.state, TransferState::Running) && !t.control.is_paused()
                    })
                    || app.sftp.loading
                    || app.sftp.op_busy.is_some()
                    || app.drop_hover.is_some()
                    || app.portal_burst.is_some()
                    || matches!(
                        app.update_state,
                        UpdateUiState::Checking | UpdateUiState::Downloading { .. }
                    );
                if animating {
                    app.spinner_frame = app.spinner_frame.wrapping_add(1);
                    any_changed = true;
                }

                // Cursor blink (~550ms half-period, macOS terminal
                // rhythm): only phase flips notify, so the repaint cost
                // stays at ~2 frames/second. The tick loop is the only
                // place that advances it, so blink and terminal output
                // refreshes never fight — both go through the same
                // `any_changed` repaint.
                let blink_phase = app.blink_epoch.elapsed().as_millis() / 550 % 2 == 0;
                if blink_phase != app.cursor_blink_on {
                    app.cursor_blink_on = blink_phase;
                    any_changed = true;
                }

                // Keep the file-table header aligned with the body rows:
                // the body is the scroll leader (its handle holds x + y),
                // the header follows x only. Either side can be the wheel
                // target, so sync both directions.
                let body_x = f32::from(app.sftp.files_scroll.offset().x);
                let head_x = f32::from(app.sftp.files_header_scroll.offset().x);
                if (body_x - app.sftp.files_scroll_x_last).abs() > 0.5 {
                    app.sftp.files_scroll_x_last = body_x;
                    app.sftp
                        .files_header_scroll
                        .set_offset(point(px(body_x), px(0.0)));
                    any_changed = true;
                } else if (head_x - body_x).abs() > 0.5 {
                    app.sftp.files_scroll_x_last = head_x;
                    let body_y = f32::from(app.sftp.files_scroll.offset().y);
                    app.sftp
                        .files_scroll
                        .set_offset(point(px(head_x), px(body_y)));
                    any_changed = true;
                }

                // Auto-scroll active terminal pane when drag-selecting past the
                // top or bottom edge so multi-screen log selection works smoothly.
                if let Some(group) = app.tabs.get_mut(app.active_tab) {
                    if let Some(pane) = group.active_pane_mut() {
                        if auto_scroll_selection(pane) {
                            any_changed = true;
                        }
                    }
                }

                // In-app update worker events.
                while let Ok(ev) = app.update_rx.try_recv() {
                    match ev {
                        UpdateEvent::Checked { result, manual } => match result {
                            Ok(outcome) => {
                                if !outcome.releases.is_empty() {
                                    app.update_releases = outcome.releases;
                                }
                                match outcome.update {
                                    Some(info) => {
                                        if !manual {
                                            app.show_toast(format!(
                                                "发现新版本 v{}，在设置 → 关于里升级",
                                                info.version
                                            ));
                                        }
                                        app.update_state = UpdateUiState::Available(info);
                                    }
                                    None => {
                                        app.update_state = UpdateUiState::UpToDate;
                                        if manual {
                                            app.show_toast("已是最新版本".to_string());
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                // Startup check failures are silent.
                                if manual {
                                    app.update_state = UpdateUiState::Failed(e);
                                } else if matches!(app.update_state, UpdateUiState::Checking) {
                                    app.update_state = UpdateUiState::Idle;
                                }
                            }
                        },
                        UpdateEvent::Progress(done, total) => {
                            if let UpdateUiState::Downloading {
                                done: d, total: t, ..
                            } = &mut app.update_state
                            {
                                *d = done;
                                *t = total;
                            }
                        }
                        UpdateEvent::Installed(Ok(())) => {
                            let version = match &app.update_state {
                                UpdateUiState::Downloading { info, .. } => {
                                    info.version.clone()
                                }
                                _ => String::new(),
                            };
                            app.update_state =
                                UpdateUiState::ReadyToRestart { version };
                            app.show_toast("升级完成，重启后生效".to_string());
                        }
                        UpdateEvent::Installed(Err(e)) => {
                            app.update_state = UpdateUiState::Failed(e);
                        }
                    }
                    any_changed = true;
                }

                // Auto-dismiss the toast after 4s.
                if let Some(at) = app.toast_at {
                    if at.elapsed() >= Duration::from_secs(4) {
                        app.toast_msg = None;
                        app.toast_at = None;
                        any_changed = true;
                    }
                }
                // Auto-dismiss the zoom HUD after 2.5s.
                if let Some(at) = app.zoom_hud_at {
                    if at.elapsed() >= Duration::from_millis(2500) {
                        app.zoom_hud_at = None;
                        any_changed = true;
                    }
                }

                // A drag that ends without a drop (released over empty
                // space) fires no drop handler, so its highlight would
                // stick: clear stale drop targets once no drag is
                // active any more.
                if !cx.has_active_drag()
                    && (app.pane_drop_target.is_some()
                        || app.pane_drag_last_move.is_some()
                        || app.pane_drag_cooldown.is_some()
                        || app.tab_drop_target.is_some()
                        || app.tab_bar_drop_idx.is_some()
                        || app.tab_strip_pane_drop)
                {
                    app.pane_drop_target = None;
                    app.pane_drag_last_move = None;
                    app.pane_drag_cooldown = None;
                    app.tab_drop_target = None;
                    app.tab_bar_drop_idx = None;
                    app.tab_strip_pane_drop = false;
                    app.tab_reorder_cooldown = None;
                    any_changed = true;
                }

                // Drain per-pane Finder SFTP listing results
                let mut finished_finders = Vec::new();
                for (pid, st) in &app.pane_finders {
                    if let Some(rx) = &st.rx {
                        if let Ok(res) = rx.try_recv() {
                            finished_finders.push((pid.clone(), res));
                        }
                    }
                }
                for (pid, res) in finished_finders {
                    if let Some(st) = app.pane_finders.get_mut(&pid) {
                        st.loading = false;
                        st.rx = None;
                        match res {
                            Ok((resolved_path, entries)) => {
                                st.path = resolved_path.clone();
                                st.listed_path = resolved_path;
                                st.entries = entries;
                            }
                            Err(e) => {
                                app.show_toast(format!("目录读取失败：{e}"));
                            }
                        }
                        any_changed = true;
                    }
                }

                // Drain per-pane Monitor stats + periodic poll every 4s for all SSH panes
                let mut finished_pane_rxs = Vec::new();
                for (pid, rx) in &app.monitor.pane_rxs {
                    if let Ok(res) = rx.try_recv() {
                        finished_pane_rxs.push((pid.clone(), res));
                    }
                }
                for (pid, res) in finished_pane_rxs {
                    app.monitor.pane_rxs.remove(&pid);
                    if let Ok(stats) = res {
                        app.monitor.pane_stats.insert(pid, stats);
                        any_changed = true;
                    }
                }
                if app.monitor.open {
                    let mut ssh_panes = Vec::new();
                    if let Some(g) = app.tabs.get(app.active_tab) {
                        g.root.collect_ssh_panes(&mut ssh_panes);
                    }
                    let live_ids: BTreeSet<String> =
                        ssh_panes.iter().map(|(id, _)| id.clone()).collect();
                    app.monitor.pane_stats.retain(|id, _| live_ids.contains(id));
                    app.monitor.pane_last_fetch.retain(|id, _| live_ids.contains(id));
                    for (pid, prof) in ssh_panes {
                        if app.monitor.pane_rxs.contains_key(&pid) {
                            continue;
                        }
                        let due = app
                            .monitor
                            .pane_last_fetch
                            .get(&pid)
                            .map(|t| t.elapsed() >= Duration::from_secs(4))
                            .unwrap_or(true);
                        if due {
                            let (tx, rx) = mpsc::channel();
                            app.monitor.pane_rxs.insert(pid.clone(), rx);
                            app.monitor.pane_last_fetch.insert(pid, Instant::now());
                            spawn_fetch_stats(prof, tx);
                        }
                    }
                }

                // Drain Monitor stats + periodic poll every 4s
                if let Some(rx) = &app.monitor.rx {
                    if let Ok(res) = rx.try_recv() {
                        app.monitor.rx = None;
                        if let Ok(stats) = res {
                            app.monitor.stats = Some(stats);
                            any_changed = true;
                        }
                    }
                }
                if app.monitor.open && app.monitor.rx.is_none() {
                    let due = app
                        .monitor
                        .last_fetch
                        .map(|t| t.elapsed() >= Duration::from_secs(4))
                        .unwrap_or(true);
                    if due {
                        app.trigger_monitor_fetch();
                    }
                }

                if any_changed {
                    cx.notify();
                }
            });
            if res.is_err() {
                break;
            }
        })
        .detach();

        app
    }

    fn theme(&self) -> AppTheme {
        theme_for(self.theme_id)
    }

    /// The active pane's SSH profile, but only while it is actually
    /// CONNECTED. A reconnecting / disconnected / closed pane has no
    /// usable session: the drawer, monitor, uploads and drops must
    /// all treat it as "no session" instead of acting on a corpse
    /// (or showing its stale listing as if still connected).
    fn active_ssh_profile(&self) -> Option<SessionProfile> {
        self.tabs
            .get(self.active_tab)
            .and_then(|g| g.active_pane())
            .filter(|p| p.profile.kind == SessionKind::Ssh && p.is_connected())
            .map(|p| p.profile.clone())
    }

    /// Human message for "no usable SSH session right now", matching
    /// why: welcome page, local terminal, reconnecting, disconnected,
    /// still connecting, or exited.
    fn no_ssh_message(&self) -> &'static str {
        match self.tabs.get(self.active_tab).and_then(|g| g.active_pane()) {
            None => "未连接任何会话，请先打开一个会话",
            Some(p) if p.profile.kind == SessionKind::LocalShell => {
                "当前为本地终端，请先连接 SSH 主机"
            }
            Some(p) => match &p.conn_state {
                ConnState::Reconnecting { .. } => "连接已断开，正在重新连接，稍后再试",
                ConnState::Disconnected { .. } => "连接已断开，请先重新连接",
                ConnState::Connecting => "正在连接，连接成功后再试",
                ConnState::Closed => "会话已退出，请重新打开会话",
                ConnState::Connected => "当前为本地终端，请先连接 SSH 主机",
            },
        }
    }

    fn trigger_monitor_fetch(&mut self) {
        if let Some(profile) = self.active_ssh_profile() {
            let (tx, rx) = mpsc::channel();
            self.monitor.rx = Some(rx);
            self.monitor.last_fetch = Some(Instant::now());
            spawn_fetch_stats(profile, tx);
        }
    }

    fn refresh_sftp(&mut self) {
        let Some(profile) = self.active_ssh_profile() else {
            self.sftp.status_msg = Some(self.no_ssh_message().to_string());
            return;
        };
        let requested = normalize_remote_path(
            &self.sftp.current_path,
            self.sftp.remote_home.as_deref(),
        );
        // A listing for this exact directory is already in flight: do not
        // orphan it with a duplicate connection (that used to re-arm the
        // spinner on every tick while the cd-sync flip-flopped).
        if self.sftp.list_in_flight.as_deref() == Some(requested.as_str()) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.sftp.loading = true;
        self.sftp.list_rx = Some(rx);
        self.sftp.list_in_flight = Some(requested.clone());
        self.sftp.list_started_at = Some(Instant::now());
        spawn_sftp_list(profile, requested, tx);
    }

    /// Drop every piece of server-side drawer state: entries, paths,
    /// loading, in-flight list/op receivers, home, status, and the
    /// new-folder/upload inputs. Local browsing, transfers, and history
    /// are NOT touched — they do not depend on any session. Dropping
    /// `list_rx` also discards any late delivery from the old listing,
    /// so it can never land in a fresh channel.
    fn clear_remote_state(&mut self) {
        self.sftp.current_path = ".".to_string();
        self.sftp.listed_path = ".".to_string();
        self.sftp.entries.clear();
        self.sftp.loading = false;
        self.sftp.status_msg = None;
        self.sftp.new_folder_open = false;
        self.sftp.new_folder_name.clear();
        self.sftp.upload_open = false;
        self.sftp.upload_local_path.clear();
        self.sftp.list_rx = None;
        self.sftp.op_rx = None;
        self.sftp.remote_home = None;
        self.sftp.list_in_flight = None;
        self.sftp.list_started_at = None;
        self.sftp.confirm_delete = None;
        self.sftp.op_busy = None;
        self.sftp.drawer_pane_id = None;
    }

    /// Keep the server area in step with the active pane — the one rule
    /// for the whole drawer: welcome page (no tabs) → empty state
    /// "未连接任何会话"; local terminal pane → empty state "当前为本地
    /// 终端，请先连接 SSH 主机"; SSH pane → that session's own listing.
    /// Called every tick (before cd-sync) and from tab/pane close and
    /// move handlers, so a stale listing never flashes or lingers.
    /// The file tab is deliberately NOT auto-switched: the user owns it,
    /// and the server tab shows the empty state when the active pane is
    /// local. Monitor stats are cleared together with the listing.
    fn sync_drawer_session(&mut self) {
        // Only a CONNECTED SSH pane owns the drawer. When it drops
        // (reconnecting / disconnected / closed) `active` becomes
        // None, the old listing is cleared, and the empty state says
        // why; when the reconnect lands, the next tick sees the pane
        // connected again and refreshes the listing by itself.
        let active = self
            .tabs
            .get(self.active_tab)
            .and_then(|g| g.active_pane())
            .filter(|p| p.profile.kind == SessionKind::Ssh && p.is_connected())
            .map(|p| p.id.clone());
        if active == self.sftp.drawer_pane_id {
            return;
        }
        self.clear_remote_state();
        if let Some(id) = active {
            self.sftp.drawer_pane_id = Some(id);
            self.sftp.current_path = ".".to_string();
            if self.sftp.open {
                self.refresh_sftp();
            }
        } else {
            self.monitor.stats = None;
            self.monitor.rx = None;
            self.monitor.last_fetch = None;
        }
    }

    /// Persist the current preferences (theme, font, drawer, …) to disk.
    fn save_prefs(&self) {
        let _ = save_preferences(&Preferences {
            theme: self.theme_id,
            font_size_px: self.font_size_px,
            font_family: self.font_family.clone(),
            cursor_style: self.cursor_style,
            ip_mode: self.ip_mode,
            show_local_files: self.show_local_files,
            drawer_position: self.drawer_position,
            download_dir: self.download_dir.clone(),
            highlight_enabled: self.highlight_enabled,
            highlight_rules: self.highlight_rules.clone(),
            session_logging: self.session_logging,
            strict_host_key: self.strict_host_key,
            copy_on_select: self.copy_on_select,
            right_click_mode: self.right_click_mode,
            context_menu_items: self.context_menu_items.clone(),
            autosuggest_enabled: self.autosuggest_enabled,
        });
    }

    /// Commit the download-directory text box into the preference
    /// (blank = unconfigured = ask on every download) and persist it.
    fn commit_download_dir_text(&mut self) {
        let t = self.download_dir_text.trim().to_string();
        self.download_dir = if t.is_empty() { None } else { Some(t) };
        self.save_prefs();
    }

    /// Close the preferences window, committing any half-typed
    /// download-directory text first so it is never silently lost.
    fn open_settings(&mut self) {
        self.settings_open = true;
        self.settings_closing = false;
        self.settings_close_at = None;
    }

    /// Start closing: commit any half-typed download-directory text,
    /// then fade out over ~180 ms before unmounting (the tick loop
    /// performs the unmount at `settings_close_at`). The modal stays
    /// mounted and mouse-swallowing for the whole fade, so nothing
    /// leaks to the terminal underneath mid-animation.
    fn close_settings(&mut self) {
        if !self.settings_open || self.settings_closing {
            return;
        }
        self.commit_download_dir_text();
        self.settings_closing = true;
        self.settings_close_at = Some(Instant::now() + Duration::from_millis(180));
        self.reset_prefs_confirm = false;
        self.active_input = None;
    }

    /// Reset every preference to its default and persist. Used by the
    /// "恢复默认设置" button in the preferences sidebar.
    fn reset_prefs(&mut self) {
        let d = Preferences::default();
        self.theme_id = d.theme;
        self.font_size_px = d.font_size_px;
        self.font_family = d.font_family;
        self.cursor_style = d.cursor_style;
        self.ip_mode = d.ip_mode;
        self.show_local_files = d.show_local_files;
        self.drawer_position = d.drawer_position;
        self.download_dir_text = download_dir_text_value(&d.download_dir);
        self.download_dir = d.download_dir;
        self.highlight_enabled = d.highlight_enabled;
        self.highlight_rules = d.highlight_rules;
        self.session_logging = d.session_logging;
        self.strict_host_key = d.strict_host_key;
        self.copy_on_select = d.copy_on_select;
        self.autosuggest_enabled = d.autosuggest_enabled;
        self.right_click_mode = d.right_click_mode;
        self.context_menu_items = d.context_menu_items;
        self.save_prefs();
    }

    fn set_font_size(&mut self, next: f32) {
        let clamped = (next.clamp(10.0, 28.0) * 2.0).round() / 2.0;
        if (clamped - self.font_size_px).abs() < 0.05 {
            self.zoom_hud_at = Some(Instant::now());
            return;
        }
        self.font_size_px = clamped;
        self.save_prefs();
        self.zoom_hud_at = Some(Instant::now());
    }

    fn show_toast(&mut self, msg: String) {
        self.toast_msg = Some(msg);
        self.toast_at = Some(Instant::now());
    }

    /// Manual 检查更新 from Settings → 关于.
    fn start_update_check(&mut self) {
        if matches!(
            self.update_state,
            UpdateUiState::Checking | UpdateUiState::Downloading { .. }
        ) {
            return;
        }
        self.update_state = UpdateUiState::Checking;
        let tx = self.update_tx.clone();
        std::thread::spawn(move || {
            let result = update::check_for_update_with_history();
            let _ = tx.send(UpdateEvent::Checked {
                result,
                manual: true,
            });
        });
    }

    /// 下载并升级: only ever from the explicit button. Downloads,
    /// verifies SHA-256, backs up and replaces the running binary.
    fn start_update_download(&mut self) {
        let UpdateUiState::Available(info) = self.update_state.clone() else {
            return;
        };
        self.update_state = UpdateUiState::Downloading {
            info: info.clone(),
            done: 0,
            total: info.asset_size,
        };
        let tx = self.update_tx.clone();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let result = update::download_and_install(&info, move |done, total| {
                let _ = progress_tx.send(UpdateEvent::Progress(done, total));
            });
            let _ = tx.send(UpdateEvent::Installed(result));
        });
    }

    /// Remote path join; "." (the remote home) contributes no prefix.
    /// Joining onto "/" keeps the leading slash ("/" + "x" is "/x",
    /// not a bare "x" that would resolve against the login directory).
    fn remote_join(dir: &str, name: &str) -> String {
        let d = dir.trim_end_matches('/');
        if d == "." {
            name.to_string()
        } else if d.is_empty() {
            format!("/{name}")
        } else {
            format!("{d}/{name}")
        }
    }

    /// Resolve a directory click from the server listing into an
    /// absolute remote path: join onto the directory the displayed
    /// entries were listed from, then expand `~`/`.` with the known
    /// home. Returns Err with a user-facing reason when the result is
    /// still not absolute — the first listing has not resolved the
    /// home yet, so navigating would send a path the remote shell
    /// could resolve against the wrong directory.
    fn remote_dir_target(
        listed_path: &str,
        name: &str,
        home: Option<&str>,
    ) -> Result<String, String> {
        let joined = Self::remote_join(listed_path, name);
        let target = normalize_remote_path(&joined, home);
        if target.starts_with('/') {
            Ok(target)
        } else {
            Err(format!(
                "无法进入 {name}：远端家目录还没确认（{target}），请等目录加载完成后再试"
            ))
        }
    }

    /// Enter a subdirectory from the server listing. A failure to
    /// resolve the target is reported in the status bar, never silent.
    fn enter_remote_dir(&mut self, name: &str) {
        match Self::remote_dir_target(
            &self.sftp.listed_path,
            name,
            self.sftp.remote_home.as_deref(),
        ) {
            Ok(target) => {
                self.sftp.current_path = target;
                self.refresh_sftp();
            }
            Err(msg) => {
                self.sftp.status_msg = Some(msg);
            }
        }
    }

    /// Display form of the SFTP current directory ("." is the remote home).
    fn display_remote_dir(dir: &str) -> String {
        let d = dir.trim();
        if d.is_empty() || d == "." {
            "~".to_string()
        } else {
            d.trim_end_matches('/').to_string()
        }
    }

    /// Download target is unconfigured: pop the native folder picker
    /// and start the download into the directory the user picks (or
    /// do nothing when they cancel). The picker is GPUI's native
    /// `prompt_for_paths` (directories only).
    fn prompt_download_dir_then(
        &mut self,
        profile: SessionProfile,
        remote_path: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择下载保存目录".into()),
        });
        let _ = cx.spawn(async move |this, cx| {
            let chosen = rx
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten()
                .and_then(|mut v| v.pop());
            let _ = this.update(cx, |this, cx| {
                match chosen {
                    Some(dir) => match download_dir_writable(&dir) {
                        Ok(()) => {
                            let local_path = dir.join(&name);
                            this.start_sftp_download(profile, remote_path, local_path);
                        }
                        Err(e) => {
                            this.sftp.status_msg = Some(e.clone());
                            this.show_toast(e);
                        }
                    },
                    None => {
                        this.show_toast("已取消下载".to_string());
                    }
                }
                cx.notify();
            });
        });
    }

    fn start_sftp_download(
        &mut self,
        profile: SessionProfile,
        remote_path: String,
        local_path: PathBuf,
    ) {
        let name = remote_path
            .rsplit('/')
            .next()
            .unwrap_or(&remote_path)
            .to_string();
        let local_display = local_path.to_string_lossy().into_owned();
        let profile_id = profile.id.clone();
        let (control, rx) = spawn_sftp_download(profile, remote_path.clone(), local_path);
        self.sftp.transfer_tab = TransferDirection::Download;
        self.sftp.collapsed.transfers = false;
        self.sftp.transfers.push(TransferItem {
            id: NEXT_UI_TRANSFER_ID.fetch_add(1, Ordering::SeqCst),
            direction: TransferDirection::Download,
            name,
            local_path: local_display,
            remote_path,
            transferred: 0,
            total: None,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            control,
            rx,
            started_epoch: now_epoch(),
            elevated: false,
            admin_denied: false,
            profile_id,
        });
    }

    fn start_sftp_upload(
        &mut self,
        profile: SessionProfile,
        local_path: PathBuf,
        remote_path: String,
        force_admin: bool,
    ) {
        let name = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| remote_path.clone());
        let local_display = local_path.to_string_lossy().into_owned();
        let profile_id = profile.id.clone();
        let (control, rx) =
            spawn_sftp_upload(profile, local_path, remote_path.clone(), force_admin);
        self.sftp.transfer_tab = TransferDirection::Upload;
        self.sftp.collapsed.transfers = false;
        self.sftp.transfers.push(TransferItem {
            id: NEXT_UI_TRANSFER_ID.fetch_add(1, Ordering::SeqCst),
            direction: TransferDirection::Upload,
            name,
            local_path: local_display,
            remote_path,
            transferred: 0,
            total: None,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            control,
            rx,
            started_epoch: now_epoch(),
            elevated: false,
            admin_denied: false,
            profile_id,
        });
    }

    /// Look up an SSH pane's effective `SessionProfile` (including any
    /// runtime-learned password) by `pane_id`.
    fn pane_ssh_profile(&self, tab_idx: usize, pane_id: &str) -> Option<SessionProfile> {
        let pane = self.tabs.get(tab_idx)?.root.find(pane_id)?;
        if pane.profile.kind != SessionKind::Ssh {
            return None;
        }
        let mut prof = pane.profile.clone();
        if let Some(pwd) = &pane.learned_password {
            prof.password = Some(pwd.clone());
        }
        Some(prof)
    }

    /// Server-to-server direct file transfer (Server A -> local temp relay -> Server B).
    fn start_sftp_relay(
        &mut self,
        src_profile: SessionProfile,
        src_remote_path: String,
        dst_profile: SessionProfile,
        dst_remote_path: String,
    ) {
        let name = src_remote_path
            .rsplit('/')
            .next()
            .unwrap_or(&src_remote_path)
            .to_string();
        let src_display = format!("{}@{}:{}", src_profile.username, src_profile.host, src_remote_path);
        let profile_id = dst_profile.id.clone();
        let (control, rx) = spawn_sftp_relay(
            src_profile,
            src_remote_path,
            dst_profile,
            dst_remote_path.clone(),
        );
        self.sftp.transfer_tab = TransferDirection::Upload;
        self.sftp.collapsed.transfers = false;
        self.sftp.transfers.push(TransferItem {
            id: NEXT_UI_TRANSFER_ID.fetch_add(1, Ordering::SeqCst),
            direction: TransferDirection::Upload,
            name,
            local_path: src_display,
            remote_path: dst_remote_path,
            transferred: 0,
            total: None,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            control,
            rx,
            started_epoch: now_epoch(),
            elevated: false,
            admin_denied: false,
            profile_id,
        });
    }

    /// Recursively download an entire remote folder into a local folder.
    fn start_sftp_download_dir(
        &mut self,
        profile: SessionProfile,
        remote_dir: String,
        local_dir: PathBuf,
    ) {
        let name = remote_dir
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&remote_dir)
            .to_string();
        let local_display = local_dir.to_string_lossy().into_owned();
        let profile_id = profile.id.clone();
        let (control, rx) = spawn_sftp_download_dir(profile, remote_dir.clone(), local_dir);
        self.sftp.transfer_tab = TransferDirection::Download;
        self.sftp.collapsed.transfers = false;
        self.sftp.transfers.push(TransferItem {
            id: NEXT_UI_TRANSFER_ID.fetch_add(1, Ordering::SeqCst),
            direction: TransferDirection::Download,
            name,
            local_path: local_display,
            remote_path: remote_dir,
            transferred: 0,
            total: None,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            control,
            rx,
            started_epoch: now_epoch(),
            elevated: false,
            admin_denied: false,
            profile_id,
        });
    }

    /// Recursively relay an entire remote folder from Server A to Server B.
    fn start_sftp_relay_dir(
        &mut self,
        src_profile: SessionProfile,
        src_remote_dir: String,
        dst_profile: SessionProfile,
        dst_remote_dir: String,
    ) {
        let name = src_remote_dir
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&src_remote_dir)
            .to_string();
        let src_display = format!(
            "{}@{}:{}",
            src_profile.username, src_profile.host, src_remote_dir
        );
        let profile_id = dst_profile.id.clone();
        let (control, rx) = spawn_sftp_relay_dir(
            src_profile,
            src_remote_dir,
            dst_profile,
            dst_remote_dir.clone(),
        );
        self.sftp.transfer_tab = TransferDirection::Upload;
        self.sftp.collapsed.transfers = false;
        self.sftp.transfers.push(TransferItem {
            id: NEXT_UI_TRANSFER_ID.fetch_add(1, Ordering::SeqCst),
            direction: TransferDirection::Upload,
            name,
            local_path: src_display,
            remote_path: dst_remote_dir,
            transferred: 0,
            total: None,
            speed_bps: 0,
            eta_secs: None,
            state: TransferState::Running,
            error: None,
            control,
            rx,
            started_epoch: now_epoch(),
            elevated: false,
            admin_denied: false,
            profile_id,
        });
    }

    /// Retry a failed upload from its history record. `force_admin`
    /// re-runs it through `sudo -n`; the "retry to home" variant
    /// retargets the same file into the remote home directory instead.
    /// The record stays in history; the retry is a new transfer.
    fn retry_failed_upload(&mut self, record_id: u64, force_admin: bool) {
        let Some(r) = self
            .sftp
            .history
            .iter()
            .find(|r| r.id == record_id)
            .cloned()
        else {
            return;
        };
        self.retry_upload_record(&r, r.remote_path.clone(), force_admin);
    }

    fn retry_failed_upload_to_home(&mut self, record_id: u64) {
        let Some(r) = self
            .sftp
            .history
            .iter()
            .find(|r| r.id == record_id)
            .cloned()
        else {
            return;
        };
        let base = r
            .remote_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&r.name)
            .to_string();
        self.retry_upload_record(&r, format!("~/{base}"), false);
    }

    fn retry_upload_record(&mut self, r: &TransferRecord, remote_path: String, force_admin: bool) {
        let Some(profile_id) = r.profile_id.clone() else {
            self.show_toast("这条是旧记录，没有会话信息，无法重试".to_string());
            return;
        };
        let Some(profile) = self
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .cloned()
        else {
            self.show_toast("该会话配置已删除，无法重试".to_string());
            return;
        };
        let local = PathBuf::from(&r.local_path);
        if !local.exists() {
            self.show_toast("本地文件已不存在，无法重试".to_string());
            return;
        }
        self.start_sftp_upload(profile, local, remote_path, force_admin);
    }

    /// Reload the local file browser for its current directory.
    fn refresh_local(&mut self) {
        self.sftp.local.entries = load_local_entries(&self.sftp.local.current_path);
    }

    /// Handle files/folders dropped from Finder: expand folders recursively
    /// and upload every file to the SFTP current directory (or the remote
    /// home if the drawer was never opened).
    /// Upload dropped file(s) directly to a SPECIFIC terminal pane's own SSH
    /// profile and its own live working directory (`prompt_cwd`), so split panes
    /// in different directories (`~` vs `/opt`) always upload to the exact pane
    /// the user dropped onto!
    fn handle_dropped_paths_for_pane(
        &mut self,
        tab_idx: usize,
        pane_id: &str,
        paths: Vec<PathBuf>,
    ) {
        let Some(pane) = self.tabs.get(tab_idx).and_then(|g| g.root.find(pane_id)) else {
            self.handle_dropped_paths(paths);
            return;
        };
        if pane.profile.kind != SessionKind::Ssh {
            return;
        }
        let mut profile = pane.profile.clone();
        if let Some(pwd) = &pane.learned_password {
            profile.password = Some(pwd.clone());
        }
        let dest = pane
            .prompt_cwd()
            .map(|c| normalize_remote_path(&c, self.sftp.remote_home.as_deref()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.sftp.current_path.clone());

        let mut files: Vec<(PathBuf, String)> = Vec::new();
        for p in &paths {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            let remote = Self::remote_join(&dest, &name);
            collect_upload_files(p, &remote, &mut files);
        }
        if files.is_empty() {
            self.show_toast("没有可上传的文件（空文件夹不会上传）".to_string());
            return;
        }
        // Check same-name conflict when this pane's dir matches the loaded SFTP listing.
        let same_dir =
            self.sftp.listed_path == dest || (self.sftp.listed_path.is_empty() && dest == ".");
        let existing_names: BTreeSet<&str> = if same_dir {
            self.sftp.entries.iter().map(|e| e.name.as_str()).collect()
        } else {
            BTreeSet::new()
        };
        let mut conflicts = Vec::new();
        for p in &paths {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if existing_names.contains(name) {
                    conflicts.push(name.to_string());
                }
            }
        }
        if !conflicts.is_empty() {
            self.confirm_overwrite = Some(PendingOverwrite::Upload {
                profile,
                files,
                conflict_names: conflicts,
            });
            return;
        }
        let n = files.len();
        for (local, remote) in files {
            self.start_sftp_upload(profile.clone(), local, remote, false);
        }
        if !self.sftp.open && self.pane_finders.is_empty() {
            self.sftp.open = true;
            self.sftp.current_path = dest.clone();
            self.refresh_sftp();
        }
        self.show_toast(format!(
            "已开始上传 {n} 个文件到 {}",
            Self::display_remote_dir(&dest)
        ));
    }

    fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        let Some(profile) = self.active_ssh_profile() else {
            self.show_toast(format!("{}，再上传", self.no_ssh_message()));
            return;
        };
        let dest = self.sftp.current_path.clone();
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        for p in &paths {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            let remote = Self::remote_join(&dest, &name);
            collect_upload_files(p, &remote, &mut files);
        }
        if files.is_empty() {
            self.show_toast("没有可上传的文件（空文件夹不会上传）".to_string());
            return;
        }
        let n = files.len();
        // Check if any top-level uploaded filename already exists in the current remote dir.
        let same_dir =
            self.sftp.listed_path == dest || (self.sftp.listed_path.is_empty() && dest == ".");
        let existing_names: BTreeSet<&str> = if same_dir {
            self.sftp.entries.iter().map(|e| e.name.as_str()).collect()
        } else {
            BTreeSet::new()
        };
        let mut conflicts = Vec::new();
        for p in &paths {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if existing_names.contains(name) {
                    conflicts.push(name.to_string());
                }
            }
        }
        if !conflicts.is_empty() {
            self.confirm_overwrite = Some(PendingOverwrite::Upload {
                profile,
                files,
                conflict_names: conflicts,
            });
            return;
        }
        for (local, remote) in files {
            self.start_sftp_upload(profile.clone(), local, remote, false);
        }
        // Open the drawer so the transfer progress is visible.
        if !self.sftp.open && self.pane_finders.is_empty() {
            self.sftp.open = true;
            self.refresh_sftp();
        }
        self.show_toast(format!(
            "已开始上传 {} 个文件到 {}",
            n,
            Self::display_remote_dir(&dest)
        ));
    }

    /// Start downloading a remote file into `local_path`, or prompt if a file
    /// with the same name already exists locally.
    fn queue_download_with_check(
        &mut self,
        profile: SessionProfile,
        remote_path: String,
        local_path: PathBuf,
        name: String,
    ) {
        if local_path.exists() {
            self.confirm_overwrite = Some(PendingOverwrite::Download {
                profile,
                remote_path,
                local_path,
                name,
            });
            return;
        }
        self.start_sftp_download(profile, remote_path, local_path);
        self.show_toast(format!("开始下载 {name}"));
    }

    /// One-line summary of the first running transfer, for the status bar.
    fn active_transfer_summary(&self) -> Option<String> {
        let t = self
            .sftp
            .transfers
            .iter()
            .find(|t| matches!(t.state, TransferState::Running))?;
        let arrow = match t.direction {
            TransferDirection::Download => "↓",
            TransferDirection::Upload => "↑",
        };
        let pct = match t.total {
            Some(tot) if tot > 0 => {
                format!("{:.0}%", t.transferred as f64 / tot as f64 * 100.0)
            }
            _ => "…".to_string(),
        };
        // Paused transfers show no speed/ETA: the last live values would
        // be stale (nothing is moving), so only the state is shown.
        if t.control.is_paused() {
            return Some(format!("{arrow} {} {} · 已暂停", t.name, pct));
        }
        let mut s = format!(
            "{arrow} {} {} · {}/s",
            t.name,
            pct,
            human_size(t.speed_bps)
        );
        if let Some(eta) = t.eta_secs {
            s.push_str(&format!(" · 剩余 {}", format_eta(eta)));
        }
        Some(s)
    }

    fn open_profile(&mut self, profile: SessionProfile) {
        let id = Uuid::new_v4().to_string();
        let pane_id = Uuid::new_v4().to_string();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let pane = TerminalTab::spawn(pane_id.clone(), profile, notify);
        self.tabs.push(TabGroup {
            id,
            pinned: false,
            root: PaneNode::Leaf(pane),
            active_pane_id: pane_id,
        });
        self.active_tab = self.tabs.len() - 1;
        self.active_input = None;
        self.ime.clear_all();
        self.palette_open = false;
        // The drawer follows the new active pane: sync clears the old
        // session's listing and refreshes for the new one when open.
        self.sync_drawer_session();
        if self.monitor.open {
            self.monitor.stats = None;
            self.trigger_monitor_fetch();
        }
    }

    fn split_pane_clone(&mut self, tab_idx: usize, pane_id: &str, dir: SplitDir) {
        let Some(group) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        let Some(profile) = group.root.find(pane_id).map(|t| t.profile.clone()) else {
            return;
        };
        let new_pane_id = Uuid::new_v4().to_string();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let new_pane = TerminalTab::spawn(new_pane_id.clone(), profile, notify);
        if group.root.split_leaf(pane_id, dir, new_pane, false).is_none() {
            group.active_pane_id = new_pane_id;
        }
    }

    fn close_pane_by_id(&mut self, tab_idx: usize, pane_id: &str) {
        self.ime.clear_all();
        if let Some(group) = self.tabs.get_mut(tab_idx) {
            if group.root.count() <= 1 {
                self.close_tab(tab_idx);
                return;
            }
            let old_root = std::mem::replace(&mut group.root, PaneNode::Empty);
            let (remaining, _) = old_root.remove_leaf(pane_id);
            match remaining {
                Some(r) => {
                    group.root = r;
                    if group.active_pane_id == pane_id {
                        group.active_pane_id = group.root.first_id().to_string();
                    }
                }
                None => {
                    self.close_tab(tab_idx);
                }
            }
        }
        self.sync_drawer_session();
    }

    /// Swap two panes inside one tab (title-bar drag and drop). The
    /// dragged pane becomes the active one; dropping a pane onto
    /// itself is a no-op.
    fn swap_panes(&mut self, tab_idx: usize, from_id: &str, to_id: &str) {
        if from_id == to_id {
            return;
        }
        self.ime.clear_all();
        if let Some(group) = self.tabs.get_mut(tab_idx) {
            if group.root.swap_leaves(from_id, to_id) {
                group.active_pane_id = from_id.to_string();
            }
        }
        self.sync_drawer_session();
    }

    /// Detach a pane out of a multi-pane split back into its own top-level tab
    /// (triggered when dragging a split pane up onto the top tab bar).
    fn detach_pane_to_tab(&mut self, pane_id: &str) {
        let Some(src_idx) = self
            .tabs
            .iter()
            .position(|g| g.root.find(pane_id).is_some())
        else {
            return;
        };
        if self.tabs[src_idx].root.count() <= 1 {
            return;
        }
        let src_root = std::mem::replace(&mut self.tabs[src_idx].root, PaneNode::Empty);
        let (remaining, taken) = src_root.take_leaf(pane_id);
        let Some(moved) = taken else {
            self.tabs[src_idx].root = remaining.unwrap_or(PaneNode::Empty);
            return;
        };
        if let Some(rest) = remaining {
            let next_active = rest.first_id().to_string();
            self.tabs[src_idx].root = rest;
            if self.tabs[src_idx].active_pane_id == pane_id {
                self.tabs[src_idx].active_pane_id = next_active;
            }
        }
        self.ime.clear_all();
        let new_tab_id = uuid::Uuid::new_v4().to_string();
        let active_pane_id = moved.id.clone();
        self.tabs.push(TabGroup {
            id: new_tab_id,
            active_pane_id,
            root: PaneNode::Leaf(moved),
            pinned: false,
        });
        self.active_tab = self.tabs.len() - 1;
        self.show_toast("已拆分为独立标签页".to_string());
    }

    fn move_pane_to_edge(
        &mut self,
        tab_idx: usize,
        from_id: &str,
        to_id: &str,
        dir: SplitDir,
        new_first: bool,
    ) {
        if from_id == to_id {
            return;
        }
        self.ime.clear_all();
        if let Some(group) = self.tabs.get_mut(tab_idx) {
            let old_root = std::mem::replace(&mut group.root, PaneNode::Empty);
            let (remaining, removed) = old_root.take_leaf(from_id);
            match (remaining, removed) {
                (Some(mut rest), Some(moved)) => {
                    if let Some(orphan) = rest.split_leaf(to_id, dir, moved, new_first) {
                        // Target vanished mid-drag: attach at root so session is never lost.
                        group.root = PaneNode::Split {
                            dir,
                            ratio: 0.5,
                            first: Box::new(rest),
                            second: Box::new(PaneNode::Leaf(orphan)),
                        };
                    } else {
                        group.root = rest;
                    }
                    group.active_pane_id = from_id.to_string();
                }
                (Some(rest), None) => {
                    group.root = rest;
                }
                (None, Some(moved)) => {
                    group.root = PaneNode::Leaf(moved);
                }
                (None, None) => {}
            }
        }
        self.sync_drawer_session();
    }

    /// Move the dragged tab's session into `target_tab_idx` as a new
    /// pane split off the target pane's edge (`dir` + `new_first` say
    /// which side). The tab leaves the tab bar; its session is never
    /// closed on any path here:
    /// - same-group drop: no-op (intra-group moves are pane drags);
    /// - source group emptied: its tab is removed, the session lives
    ///   on in the target group;
    /// - target pane vanished mid-drag: the session comes back as its
    ///   own tab rather than being dropped.
    fn move_tab_pane_to(
        &mut self,
        drag: &DragTab,
        mut target_tab_idx: usize,
        target_pane_id: &str,
        dir: SplitDir,
        new_first: bool,
    ) {
        let Some(src_idx) = self
            .tabs
            .iter()
            .position(|g| g.root.find(&drag.pane_id).is_some())
        else {
            return;
        };
        if src_idx == target_tab_idx
            || src_idx >= self.tabs.len()
            || target_tab_idx >= self.tabs.len()
        {
            return;
        }
        // Same 6-pane cap the old split button enforced.
        if self.tabs[target_tab_idx].root.count() >= 6 {
            return;
        }
        // Take the dragged pane out of its source group without
        // closing its backend.
        let src_root = std::mem::replace(&mut self.tabs[src_idx].root, PaneNode::Empty);
        let (remaining, taken) = src_root.take_leaf(&drag.pane_id);
        let Some(moved) = taken else {
            self.tabs[src_idx].root = remaining.unwrap_or(PaneNode::Empty);
            return;
        };
        match remaining {
            Some(r) => {
                self.tabs[src_idx].root = r;
                if self.tabs[src_idx].active_pane_id == drag.pane_id {
                    let first = self.tabs[src_idx].root.first_id().to_string();
                    self.tabs[src_idx].active_pane_id = first;
                }
            }
            None => {
                // Last pane of its group: the tab goes away, the
                // session moves on in the target group.
                self.tabs.remove(src_idx);
                if target_tab_idx > src_idx {
                    target_tab_idx -= 1;
                }
                if self.active_tab >= self.tabs.len() && !self.tabs.is_empty() {
                    self.active_tab = self.tabs.len() - 1;
                }
            }
        }
        let moved_id = moved.id.clone();
        match self.tabs[target_tab_idx]
            .root
            .split_leaf(target_pane_id, dir, moved, new_first)
        {
            None => {
                self.tabs[target_tab_idx].active_pane_id = moved_id;
                self.active_tab = target_tab_idx;
            }
            Some(returned) => {
                // Target pane vanished mid-drag: never drop the
                // session — bring it back as its own tab.
                self.tabs.push(TabGroup {
                    id: Uuid::new_v4().to_string(),
                    pinned: false,
                    root: PaneNode::Leaf(returned),
                    active_pane_id: moved_id,
                });
                self.active_tab = self.tabs.len() - 1;
            }
        }
        self.ime.clear_all();
        self.sync_drawer_session();
    }

    fn close_tab(&mut self, idx: usize) {
        self.ime.clear_all();
        if idx < self.tabs.len() {
            let group = self.tabs.remove(idx);
            group.root.close_all();
            if self.active_tab >= self.tabs.len() && !self.tabs.is_empty() {
                self.active_tab = self.tabs.len() - 1;
            }
        }
        // The drawer follows the (new) active pane: closing the last
        // tab lands on the welcome page and clears the server area.
        self.sync_drawer_session();
    }

    fn close_sessions_for_profiles(&mut self, deleted_ids: &BTreeSet<String>) {
        if deleted_ids.is_empty() {
            return;
        }
        self.ime.clear_all();
        let old_active_tab = self.active_tab;
        let mut new_tabs = Vec::with_capacity(self.tabs.len());
        let mut new_active = 0usize;
        let mut found_active = false;
        for (idx, mut group) in self.tabs.drain(..).enumerate() {
            if let Some(root) = group.root.remove_profiles(deleted_ids) {
                group.root = root;
                if group.root.find(&group.active_pane_id).is_none() {
                    group.active_pane_id = group.root.first_id().to_string();
                }
                if idx == old_active_tab {
                    new_active = new_tabs.len();
                    found_active = true;
                } else if !found_active && idx < old_active_tab {
                    new_active = new_tabs.len();
                }
                new_tabs.push(group);
            }
        }
        self.tabs = new_tabs;
        if self.tabs.is_empty() {
            self.active_tab = 0;
        } else if found_active {
            self.active_tab = new_active;
        } else {
            self.active_tab = new_active.min(self.tabs.len() - 1);
        }
        if let Some(ref hid) = self.renaming_host {
            if deleted_ids.contains(hid) {
                self.renaming_host = None;
                self.renaming_host_text.clear();
            }
        }
        self.sync_drawer_session();
        if self.active_ssh_profile().is_none() {
            self.clear_remote_state();
            self.monitor.stats = None;
            self.monitor.rx = None;
            self.monitor.last_fetch = None;
        }
    }

    fn delete_profile(&mut self, id: &str) {
        self.profiles.retain(|p| p.id != id);
        delete_profile_secret(id);
        let _ = save_profiles(&self.profiles);
        let mut deleted_ids = BTreeSet::new();
        deleted_ids.insert(id.to_string());
        self.close_sessions_for_profiles(&deleted_ids);
    }

    fn delete_group(&mut self, group: &str) {
        let deleted_ids: BTreeSet<String> = self
            .profiles
            .iter()
            .filter(|p| p.group == group)
            .map(|p| p.id.clone())
            .collect();
        self.profiles.retain(|p| p.group != group);
        self.extra_folders.retain(|f| f != group);
        let _ = save_profiles(&self.profiles);
        self.close_sessions_for_profiles(&deleted_ids);
    }

    /// Live panes (tabs / splits) currently running a profile.
    fn running_sessions_for(&self, profile_id: &str) -> usize {
        self.tabs
            .iter()
            .map(|g| g.root.count_profile(profile_id))
            .sum()
    }

    /// Open the delete confirmation for a host instead of deleting at
    /// once. The dialog names the host + address and says running
    /// sessions stay alive until the user closes them.
    fn confirm_delete_host(&mut self, id: &str) {
        let Some(prof) = self.profiles.iter().find(|p| p.id == id) else {
            return;
        };
        let running = self.running_sessions_for(id);
        self.confirm_delete_host = Some(PendingHostDelete::Host {
            id: id.to_string(),
            name: prof.name.clone(),
            addr: format!("{}@{}:{}", prof.username, prof.host, prof.port),
            running,
        });
    }

    /// Open the delete confirmation for a folder. The dialog names the
    /// folder, how many hosts it holds, and how many of their sessions
    /// are running (those stay alive, like a single-host delete).
    fn confirm_delete_group(&mut self, group: &str) {
        let host_ids: Vec<String> = self
            .profiles
            .iter()
            .filter(|p| p.group == group)
            .map(|p| p.id.clone())
            .collect();
        let host_count = host_ids.len();
        let running: usize = host_ids
            .iter()
            .map(|id| self.running_sessions_for(id))
            .sum();
        self.confirm_delete_host = Some(PendingHostDelete::Folder {
            name: group.to_string(),
            host_count,
            running,
        });
    }

    fn commit_new_folder(&mut self) {
        let name = self.new_folder_name.trim().to_string();
        self.new_folder_open = false;
        self.new_folder_name.clear();
        if name.is_empty() {
            return;
        }
        if !self.extra_folders.contains(&name)
            && !self.profiles.iter().any(|p| p.group == name)
        {
            self.extra_folders.push(name);
        }
    }

    fn reorder_host(&mut self, dragged_id: &str, target_id: &str) {
        if dragged_id == target_id {
            return;
        }
        let Some(from_idx) = self.profiles.iter().position(|p| p.id == dragged_id) else {
            return;
        };
        let Some(to_idx) = self.profiles.iter().position(|p| p.id == target_id) else {
            return;
        };
        let mut item = self.profiles.remove(from_idx);
        let adj_idx = if from_idx < to_idx {
            to_idx.saturating_sub(1)
        } else {
            to_idx
        };
        if let Some(target_prof) = self.profiles.get(adj_idx) {
            item.group = target_prof.group.clone();
        }
        self.profiles.insert(to_idx.min(self.profiles.len()), item);
        let _ = save_profiles(&self.profiles);
    }

    fn toggle_pin_tab(&mut self, tab_id: &str) {
        let Some(idx) = self.tabs.iter().position(|g| g.id == tab_id) else {
            return;
        };
        let active_id = self.tabs.get(self.active_tab).map(|g| g.id.clone());
        self.tabs[idx].pinned = !self.tabs[idx].pinned;
        self.tabs.sort_by_key(|g| !g.pinned);
        if let Some(aid) = active_id {
            if let Some(new_active) = self.tabs.iter().position(|g| g.id == aid) {
                self.active_tab = new_active;
            }
        }
    }

    fn close_other_tabs(&mut self, keep_id: &str) {
        let mut kept = Vec::new();
        for g in self.tabs.drain(..) {
            if g.id == keep_id || g.pinned {
                kept.push(g);
            } else {
                g.root.close_all();
            }
        }
        self.tabs = kept;
        self.active_tab = self
            .tabs
            .iter()
            .position(|g| g.id == keep_id)
            .unwrap_or(0);
    }

    fn host_subtitle(&self, item: &SessionProfile) -> Option<String> {
        match self.ip_mode {
            IpDisplayMode::NameOnly => None,
            IpDisplayMode::Full => Some(match item.kind {
                SessionKind::LocalShell => "local zsh".to_string(),
                SessionKind::Ssh => format!("{}@{}", item.username, item.host),
                SessionKind::Telnet => format!("telnet://{}:{}", item.host, item.port),
                SessionKind::Serial => format!("serial://{} @ {}", item.host, item.baud_rate),
                SessionKind::Mosh => format!("mosh://{}@{}", item.username, item.host),
            }),
            IpDisplayMode::Masked => Some(match item.kind {
                SessionKind::LocalShell => "local zsh".to_string(),
                SessionKind::Ssh => {
                    format!("{}@{}", item.username, format_host(&item.host, true))
                }
                SessionKind::Telnet => {
                    format!("telnet://{}:{}", format_host(&item.host, true), item.port)
                }
                SessionKind::Serial => format!("serial://{} @ {}", item.host, item.baud_rate),
                SessionKind::Mosh => {
                    format!("mosh://{}@{}", item.username, format_host(&item.host, true))
                }
            }),
        }
    }

    fn commit_rename_group(&mut self) {
        let Some(old_name) = self.renaming_group.take() else {
            return;
        };
        let new_name = self.renaming_group_text.trim().to_string();
        self.renaming_group_text.clear();
        if new_name.is_empty() || new_name == old_name {
            return;
        }
        for p in &mut self.profiles {
            if p.group == old_name {
                p.group = new_name.clone();
            }
        }
        for f in &mut self.extra_folders {
            if *f == old_name {
                *f = new_name.clone();
            }
        }
        if self.collapsed_groups.remove(&old_name) {
            self.collapsed_groups.insert(new_name);
        }
        let _ = save_profiles(&self.profiles);
    }

    fn commit_rename_host(&mut self) {
        let Some(host_id) = self.renaming_host.take() else {
            return;
        };
        let new_name = self.renaming_host_text.trim().to_string();
        self.renaming_host_text.clear();
        if new_name.is_empty() {
            return;
        }
        if let Some(p) = self.profiles.iter_mut().find(|p| p.id == host_id) {
            p.name = new_name;
            let _ = save_profiles(&self.profiles);
        }
    }

    fn import_from_ssh_config(&mut self) {
        let imported = import_ssh_config();
        let mut existing_ids: BTreeSet<String> =
            self.profiles.iter().map(|p| p.id.clone()).collect();
        let mut added = false;
        for item in imported {
            if existing_ids.insert(item.id.clone()) {
                self.profiles.push(item);
                added = true;
            }
        }
        if added {
            let _ = save_profiles(&self.profiles);
        }
    }

    fn submit_quick_connect(&mut self) {
        let raw = self.quick_target.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let (user, host_port) = if let Some((u, hp)) = raw.split_once('@') {
            (
                if u.is_empty() { "root" } else { u }.to_string(),
                hp.to_string(),
            )
        } else {
            ("root".to_string(), raw)
        };
        let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
            (h.to_string(), p.parse::<u16>().unwrap_or(22))
        } else {
            (host_port, 22)
        };
        if host.is_empty() {
            return;
        }
        let pwd = if self.quick_password.is_empty() {
            None
        } else {
            Some(self.quick_password.clone())
        };
        let auth = if pwd.is_some() {
            AuthMethod::Password
        } else {
            AuthMethod::PrivateKey
        };
        let profile = SessionProfile::new_ssh(
            format!("{user}@{host}"),
            "快速直连",
            host,
            port,
            user,
            auth,
            pwd,
            Some("~/.ssh/id_ed25519".to_string()),
        );
        self.open_profile(profile);
        self.quick_password.clear();
    }

    fn open_edit_host(&mut self, id: &str) {
        let Some(prof) = self.profiles.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        self.sidebar_open = true;
        self.sidebar_tab = SidebarTab::Sessions;
        self.ssh_form = NewSshForm {
            open: true,
            editing_id: Some(prof.id),
            kind: prof.kind,
            name: prof.name,
            host: prof.host,
            port: prof.port.to_string(),
            user: prof.username,
            password: prof.password.unwrap_or_default(),
            proxy_jump: prof.proxy_jump.unwrap_or_default(),
            port_forwards: format_port_forward_specs(&prof.port_forwards),
        };
        self.active_input = Some(ActiveField::FormName);
    }

    fn send_compose_broadcast(&mut self) {
        let cmd = self.compose_input.clone();
        if cmd.trim().is_empty() {
            return;
        }
        let payload = format!("{cmd}\r");
        let sent = match self.compose_scope {
            BroadcastScope::CurrentTabSplits => self
                .tabs
                .get_mut(self.active_tab)
                .map(|g| g.root.broadcast_str(&payload))
                .unwrap_or(0),
            BroadcastScope::AllConnectedTabs => self
                .tabs
                .iter_mut()
                .map(|g| g.root.broadcast_str(&payload))
                .sum(),
        };
        self.compose_input.clear();
        if sent > 0 {
            self.show_toast(format!("已广播发送到 {sent} 个会话"));
        } else {
            self.show_toast("当前没有已连接的会话".to_string());
        }
    }

    fn submit_ssh_form(&mut self) {
        let host = self.ssh_form.host.trim().to_string();
        if host.is_empty() {
            return;
        }
        let default_port = match self.ssh_form.kind {
            SessionKind::Telnet => 23,
            SessionKind::Serial => 0,
            _ => 22,
        };
        let port = self.ssh_form.port.trim().parse::<u16>().unwrap_or(default_port);
        let baud_rate = if self.ssh_form.kind == SessionKind::Serial {
            self.ssh_form.port.trim().parse::<u32>().unwrap_or(115200)
        } else {
            115200
        };
        let user = if self.ssh_form.user.trim().is_empty() {
            "root".to_string()
        } else {
            self.ssh_form.user.trim().to_string()
        };
        let name = if self.ssh_form.name.trim().is_empty() {
            match self.ssh_form.kind {
                SessionKind::Telnet => format!("telnet:{host}"),
                SessionKind::Serial => format!("serial:{host}"),
                SessionKind::Mosh => format!("mosh:{user}@{host}"),
                _ => format!("{user}@{host}"),
            }
        } else {
            self.ssh_form.name.trim().to_string()
        };
        let pwd = if self.ssh_form.password.is_empty() {
            None
        } else {
            Some(self.ssh_form.password.clone())
        };
        let auth = if pwd.is_some() {
            AuthMethod::Password
        } else {
            AuthMethod::PrivateKey
        };
        let proxy_jump = {
            let t = self.ssh_form.proxy_jump.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        };
        let port_forwards = parse_port_forward_specs(&self.ssh_form.port_forwards);

        if let Some(edit_id) = self.ssh_form.editing_id.clone() {
            if let Some(prof) = self.profiles.iter_mut().find(|p| p.id == edit_id) {
                prof.kind = self.ssh_form.kind.clone();
                prof.name = name;
                prof.host = host;
                prof.port = port;
                prof.username = user;
                prof.auth_method = auth;
                prof.password = pwd;
                prof.proxy_jump = proxy_jump;
                prof.port_forwards = port_forwards;
                prof.baud_rate = baud_rate;
                let _ = save_profiles(&self.profiles);
                self.show_toast("已更新主机配置".to_string());
            }
            self.ssh_form = NewSshForm::default();
            self.active_input = None;
            return;
        }

        let mut profile = SessionProfile::new_ssh(
            name,
            match self.ssh_form.kind {
                SessionKind::Telnet => "Telnet 会话",
                SessionKind::Serial => "串口设备",
                SessionKind::Mosh => "Mosh 会话",
                _ => "SSH 会话",
            },
            host,
            port,
            user,
            auth,
            pwd,
            Some("~/.ssh/id_ed25519".to_string()),
        );
        profile.kind = self.ssh_form.kind.clone();
        profile.proxy_jump = proxy_jump;
        profile.port_forwards = port_forwards;
        profile.baud_rate = baud_rate;
        self.profiles.push(profile.clone());
        let _ = save_profiles(&self.profiles);
        self.open_profile(profile);
        self.ssh_form = NewSshForm::default();
        self.active_input = None;
    }

    /// Id of the active pane of the active tab, if any.
    fn active_pane_id(&self) -> Option<&str> {
        self.tabs
            .get(self.active_tab)
            .map(|g| g.active_pane_id.as_str())
    }

    /// Live terminal composition text, but only when it still belongs
    /// to the active pane. A composition left behind by a pane/tab
    /// switch reads as "not composing" here, so the platform never
    /// routes keys to the IME for it and the canvas never paints it
    /// in the wrong pane.
    fn term_marked_for_active_pane(&self) -> Option<&str> {
        let pane_id = self.active_pane_id()?;
        if self.ime.term_pane_id.as_deref() == Some(pane_id) {
            self.ime.term_marked.as_deref()
        } else {
            None
        }
    }

    /// Whether any modal / floating overlay is open (command palette,
    /// settings, the three confirmation dialogs, context menu, drawer
    /// menu). While one is open the terminal underneath must be fully
    /// inert to the mouse — no text selection, no scrolling, no
    /// click-through — and must not own the IME. The overlay backdrops
    /// also swallow mouse events (see `swallow_mouse_events`), but the
    /// pane handlers check this too, so a missed backdrop can never
    /// leak a drag into a terminal selection again.
    fn any_overlay_open(&self) -> bool {
        self.palette_open
            || self.settings_open
            || self.update_modal_open
            || self.reset_prefs_confirm
            || self.confirm_delete_host.is_some()
            || self.context_menu.is_some()
            || self.sftp.menu_open
            || self.sftp.confirm_delete.is_some()
            || self.confirm_overwrite.is_some()
    }

    /// Whether the terminal may own the IME right now: no input box
    /// active and no overlay open. The canvas registration and
    /// `accepts_text_input` both use this, so the two can never
    /// disagree.
    fn terminal_ime_allowed(&self) -> bool {
        self.active_input.is_none() && !self.any_overlay_open()
    }

    /// Attach click-to-focus, double-click select-all, and horizontal mouse-drag
    /// substring selection to any text input container in the app.
    fn bind_input_mouse(
        &self,
        el: gpui::Stateful<gpui::Div>,
        field: ActiveField,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.active_input = Some(field);
                let char_len = this
                    .active_input_text()
                    .map(|t| t.chars().count())
                    .unwrap_or(0);
                if ev.click_count >= 2 && char_len > 0 {
                    this.input_selected_all = true;
                    this.input_sel_range = Some((0, char_len));
                    this.input_drag_field = None;
                } else {
                    this.input_selected_all = false;
                    this.input_sel_range = None;
                    this.input_drag_field = Some(field);
                    this.input_drag_start_x = f32::from(ev.position.x);
                }
                this.focus_handle.focus(window, cx);
                cx.notify();
            }),
        )
    }

    /// IME registration + marked text for one custom input box.
    /// `Some` only when `field` is the active input, so at most one
    /// registrar is mounted per frame.
    fn input_ime(&self, field: ActiveField, cx: &Context<Self>) -> Option<InputIme> {
        if self.active_input != Some(field) {
            return None;
        }
        Some(InputIme {
            app: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            marked: self.ime.input_marked.clone().unwrap_or_default(),
            selected_all: self.input_selected_all,
            sel_range: self.input_sel_range,
        })
    }

    /// The active input box's text, if any.
    fn active_input_text(&self) -> Option<&str> {
        Some(match self.active_input? {
            ActiveField::Search => &self.search_query,
            ActiveField::QuickTarget => &self.quick_target,
            ActiveField::QuickPassword => &self.quick_password,
            ActiveField::FormName => &self.ssh_form.name,
            ActiveField::FormHost => &self.ssh_form.host,
            ActiveField::FormPort => &self.ssh_form.port,
            ActiveField::FormUser => &self.ssh_form.user,
            ActiveField::FormPassword => &self.ssh_form.password,
            ActiveField::FormProxyJump => &self.ssh_form.proxy_jump,
            ActiveField::FormPortForwards => &self.ssh_form.port_forwards,
            ActiveField::ComposeInput => &self.compose_input,
            ActiveField::PaletteQuery => &self.palette_query,
            ActiveField::SftpPath => &self.sftp.current_path,
            ActiveField::SftpNewFolder => &self.sftp.new_folder_name,
            ActiveField::SftpUploadLocal => &self.sftp.upload_local_path,
            ActiveField::RenameGroup => &self.renaming_group_text,
            ActiveField::RenameHost => &self.renaming_host_text,
            ActiveField::NewFolder => &self.new_folder_name,
            ActiveField::DownloadDir => &self.download_dir_text,
            ActiveField::SnippetTitle => &self.new_snippet_title,
            ActiveField::SnippetCommand => &self.new_snippet_cmd,
            ActiveField::TermSearch => &self.term_search_query,
        })
    }

    /// Mutable form of [`Self::active_input_text`].
    fn active_input_text_mut(&mut self) -> Option<&mut String> {
        Some(match self.active_input? {
            ActiveField::Search => &mut self.search_query,
            ActiveField::QuickTarget => &mut self.quick_target,
            ActiveField::QuickPassword => &mut self.quick_password,
            ActiveField::FormName => &mut self.ssh_form.name,
            ActiveField::FormHost => &mut self.ssh_form.host,
            ActiveField::FormPort => &mut self.ssh_form.port,
            ActiveField::FormUser => &mut self.ssh_form.user,
            ActiveField::FormPassword => &mut self.ssh_form.password,
            ActiveField::FormProxyJump => &mut self.ssh_form.proxy_jump,
            ActiveField::FormPortForwards => &mut self.ssh_form.port_forwards,
            ActiveField::ComposeInput => &mut self.compose_input,
            ActiveField::PaletteQuery => &mut self.palette_query,
            ActiveField::SftpPath => &mut self.sftp.current_path,
            ActiveField::SftpNewFolder => &mut self.sftp.new_folder_name,
            ActiveField::SftpUploadLocal => &mut self.sftp.upload_local_path,
            ActiveField::RenameGroup => &mut self.renaming_group_text,
            ActiveField::RenameHost => &mut self.renaming_host_text,
            ActiveField::NewFolder => &mut self.new_folder_name,
            ActiveField::DownloadDir => &mut self.download_dir_text,
            ActiveField::SnippetTitle => &mut self.new_snippet_title,
            ActiveField::SnippetCommand => &mut self.new_snippet_cmd,
            ActiveField::TermSearch => &mut self.term_search_query,
        })
    }

    fn open_term_search(&mut self) {
        let Some(pane) = self.tabs.get(self.active_tab).and_then(|g| g.active_pane()) else {
            return;
        };
        // Pre-fill from current single-line terminal selection (just like VS Code).
        if let Some(((r0, c0), (r1, c1))) = pane.selection {
            if let Ok(eng) = pane.engine.lock() {
                let sel = eng.extract_text_range(r0, c0, r1, c1);
                let trimmed = sel.trim();
                if !trimmed.is_empty() && !trimmed.contains('\n') {
                    self.term_search_query = trimmed.to_string();
                }
            }
        }
        self.term_search_open = true;
        self.active_input = Some(ActiveField::TermSearch);
        self.recompute_term_search(true);
    }

    fn close_term_search(&mut self) {
        self.term_search_open = false;
        self.term_search_matches.clear();
        self.term_search_regex_err = false;
        self.term_search_idx = 0;
        if self.active_input == Some(ActiveField::TermSearch) {
            self.active_input = None;
        }
    }

    fn recompute_term_search(&mut self, jump_to_match: bool) {
        if self.term_search_query.is_empty() {
            self.term_search_matches.clear();
            self.term_search_regex_err = false;
            self.term_search_idx = 0;
            return;
        }
        let Some(pane) = self.tabs.get(self.active_tab).and_then(|g| g.active_pane()) else {
            self.term_search_matches.clear();
            return;
        };
        let Ok(mut eng) = pane.engine.lock() else {
            return;
        };
        match eng.search_all(
            &self.term_search_query,
            self.term_search_case,
            self.term_search_regex,
        ) {
            Ok(matches) => {
                self.term_search_regex_err = false;
                self.term_search_matches = matches;
                if self.term_search_matches.is_empty() {
                    self.term_search_idx = 0;
                } else {
                    if jump_to_match {
                        // Start at the latest (bottom-most) match, ideal for inspecting logs.
                        self.term_search_idx = self.term_search_matches.len() - 1;
                        let line = self.term_search_matches[self.term_search_idx].line;
                        eng.scroll_to_grid_line(line);
                    } else if self.term_search_idx >= self.term_search_matches.len() {
                        self.term_search_idx = self.term_search_matches.len() - 1;
                    }
                }
            }
            Err(_) => {
                self.term_search_regex_err = true;
                self.term_search_matches.clear();
                self.term_search_idx = 0;
            }
        }
    }

    fn step_term_search(&mut self, delta: isize) {
        if self.term_search_query.is_empty() {
            return;
        }
        // Inside vim / less (alternate screen), stepping next/prev seamlessly
        // drives vim/less's native full-file `/` + `n` / `N` search so the user
        // searches the ENTIRE file (not just the visible 34 rows)!
        let in_alt = self
            .tabs
            .get(self.active_tab)
            .and_then(|g| g.active_pane())
            .and_then(|pane| pane.engine.lock().ok())
            .map(|e| e.snapshot(self.theme_id).alt_screen)
            .unwrap_or(false);
        if in_alt {
            let q = self.term_search_query.clone();
            if let Some(pane) = self
                .tabs
                .get_mut(self.active_tab)
                .and_then(|g| g.active_pane_mut())
            {
                if pane.vi_search_term.as_deref() != Some(q.as_str()) {
                    pane.vi_search_term = Some(q.clone());
                    let prefix = if delta < 0 { "?" } else { "/" };
                    pane.write_str(&format!("\x1b{prefix}{q}\r"));
                } else {
                    pane.write_str(if delta < 0 { "N" } else { "n" });
                }
            }
            return;
        }

        if self.term_search_matches.is_empty() {
            self.recompute_term_search(true);
            return;
        }
        let len = self.term_search_matches.len() as isize;
        self.term_search_idx = ((self.term_search_idx as isize + delta).rem_euclid(len)) as usize;
        let target_line = self.term_search_matches[self.term_search_idx].line;
        if let Some(pane) = self.tabs.get(self.active_tab).and_then(|g| g.active_pane()) {
            if let Ok(mut eng) = pane.engine.lock() {
                eng.scroll_to_grid_line(target_line);
            }
        }
    }

    fn handle_input_key(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
        let Some(field) = self.active_input else {
            return false;
        };
        let ks = &event.keystroke;
        let cmd_mod = if cfg!(target_os = "macos") {
            ks.modifiers.platform
        } else {
            ks.modifiers.control
        };
        if cmd_mod {
            match ks.key.as_str() {
                "a" => {
                    let len = self
                        .active_input_text()
                        .map(|t| t.chars().count())
                        .unwrap_or(0);
                    if len > 0 {
                        self.input_selected_all = true;
                        self.input_sel_range = Some((0, len));
                    }
                    return true;
                }
                "c" => {
                    if let Some(txt) = self.active_input_text() {
                        if !txt.is_empty() {
                            let clip = if let Some((s, e)) = self.input_sel_range {
                                let lo = s.min(e);
                                let hi = s.max(e);
                                if hi > lo {
                                    txt.chars().skip(lo).take(hi - lo).collect::<String>()
                                } else {
                                    txt.to_string()
                                }
                            } else {
                                txt.to_string()
                            };
                            cx.write_to_clipboard(ClipboardItem::new_string(clip));
                        }
                    }
                    return true;
                }
                "x" => {
                    let sel = self.input_sel_range;
                    let all = self.input_selected_all;
                    if let Some(txt) = self.active_input_text().map(|s| s.to_string()) {
                        if !txt.is_empty() {
                            if !all {
                                if let Some((s, e)) = sel {
                                    let lo = s.min(e);
                                    let hi = s.max(e);
                                    if hi > lo {
                                        let cut: String =
                                            txt.chars().skip(lo).take(hi - lo).collect();
                                        let kept: String = txt
                                            .chars()
                                            .take(lo)
                                            .chain(txt.chars().skip(hi))
                                            .collect();
                                        cx.write_to_clipboard(ClipboardItem::new_string(cut));
                                        if let Some(t) = self.active_input_text_mut() {
                                            *t = kept;
                                        }
                                        self.input_sel_range = None;
                                        if field == ActiveField::TermSearch {
                                            self.recompute_term_search(true);
                                        }
                                        return true;
                                    }
                                }
                            }
                            cx.write_to_clipboard(ClipboardItem::new_string(txt));
                            if let Some(t) = self.active_input_text_mut() {
                                t.clear();
                            }
                            self.input_selected_all = false;
                            self.input_sel_range = None;
                            if field == ActiveField::TermSearch {
                                self.recompute_term_search(true);
                            }
                        }
                    }
                    return true;
                }
                "backspace" => {
                    if let Some(t) = self.active_input_text_mut() {
                        t.clear();
                    }
                    self.input_selected_all = false;
                    self.input_sel_range = None;
                    if field == ActiveField::TermSearch {
                        self.recompute_term_search(true);
                    }
                    return true;
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let clear_first = self.input_selected_all;
                        let sel = self.input_sel_range.take();
                        self.input_selected_all = false;
                        let ins = text.trim_end_matches(['\r', '\n']);
                        if let Some(target) = self.active_input_text_mut() {
                            if clear_first {
                                target.clear();
                                target.push_str(ins);
                            } else if let Some((s, e)) = sel {
                                let lo = s.min(e);
                                let hi = s.max(e);
                                if hi > lo {
                                    let before: String = target.chars().take(lo).collect();
                                    let after: String = target.chars().skip(hi).collect();
                                    *target = format!("{before}{ins}{after}");
                                } else {
                                    target.push_str(ins);
                                }
                            } else {
                                target.push_str(ins);
                            }
                        }
                        if field == ActiveField::TermSearch {
                            self.recompute_term_search(true);
                        }
                        return true;
                    }
                    return false;
                }
                _ => {}
            }
        }
        match ks.key.as_str() {
            "escape" => {
                self.input_selected_all = false;
                match field {
                    ActiveField::Search => self.search_query.clear(),
                    ActiveField::PaletteQuery => {
                        self.palette_open = false;
                        self.palette_query.clear();
                    }
                    ActiveField::FormName
                    | ActiveField::FormHost
                    | ActiveField::FormPort
                    | ActiveField::FormUser
                    | ActiveField::FormPassword
                    | ActiveField::FormProxyJump
                    | ActiveField::FormPortForwards => self.ssh_form.open = false,
                    ActiveField::ComposeInput => {
                        self.compose_open = false;
                        self.compose_input.clear();
                    }
                    ActiveField::SftpNewFolder => self.sftp.new_folder_open = false,
                    ActiveField::SftpUploadLocal => self.sftp.upload_open = false,
                    ActiveField::RenameGroup => {
                        self.renaming_group = None;
                        self.renaming_group_text.clear();
                    }
                    ActiveField::RenameHost => {
                        self.renaming_host = None;
                        self.renaming_host_text.clear();
                    }
                    ActiveField::NewFolder => {
                        self.new_folder_open = false;
                        self.new_folder_name.clear();
                    }
                    ActiveField::SnippetTitle | ActiveField::SnippetCommand => {
                        self.new_snippet_open = false;
                        self.new_snippet_title.clear();
                        self.new_snippet_cmd.clear();
                    }
                    ActiveField::DownloadDir => {
                        // Esc reverts the text box to the saved value.
                        self.download_dir_text =
                            download_dir_text_value(&self.download_dir);
                    }
                    ActiveField::TermSearch => {
                        self.close_term_search();
                    }
                    _ => {}
                }
                self.active_input = None;
                return true;
            }
            "enter" => {
                match field {
                    ActiveField::QuickTarget | ActiveField::QuickPassword => {
                        self.submit_quick_connect();
                    }
                    ActiveField::FormName
                    | ActiveField::FormHost
                    | ActiveField::FormPort
                    | ActiveField::FormUser
                    | ActiveField::FormPassword
                    | ActiveField::FormProxyJump
                    | ActiveField::FormPortForwards => {
                        self.submit_ssh_form();
                    }
                    ActiveField::ComposeInput => {
                        self.send_compose_broadcast();
                    }
                    ActiveField::PaletteQuery => {
                        let q = self.palette_query.trim().to_lowercase();
                        let first = self
                            .profiles
                            .iter()
                            .find(|p| {
                                q.is_empty()
                                    || p.name.to_lowercase().contains(&q)
                                    || p.host.to_lowercase().contains(&q)
                            })
                            .cloned();
                        if let Some(p) = first {
                            self.open_profile(p);
                        }
                        self.palette_open = false;
                        self.palette_query.clear();
                        self.active_input = None;
                    }
                    ActiveField::SftpPath => {
                        self.refresh_sftp();
                        self.active_input = None;
                    }
                    ActiveField::DownloadDir => {
                        self.commit_download_dir_text();
                        self.active_input = None;
                    }
                    ActiveField::SftpNewFolder => {
                        let name = self.sftp.new_folder_name.trim().to_string();
                        if !name.is_empty() && self.sftp.op_busy.is_none() {
                            if let Some(profile) = self.active_ssh_profile() {
                                let target = format!(
                                    "{}/{}",
                                    self.sftp.current_path.trim_end_matches('/'),
                                    name
                                );
                                let (tx, rx) = mpsc::channel();
                                self.sftp.op_rx = Some(rx);
                                self.sftp.op_busy = Some(SftpOp::Mkdir);
                                spawn_sftp_mkdir(profile, target, tx);
                            }
                        }
                        self.sftp.new_folder_open = false;
                        self.sftp.new_folder_name.clear();
                        self.active_input = None;
                    }
                    ActiveField::SftpUploadLocal => {
                        let raw = self.sftp.upload_local_path.trim().to_string();
                        if !raw.is_empty() {
                            if let Some(profile) = self.active_ssh_profile() {
                                let local = if let Some(s) = raw.strip_prefix("~/") {
                                    dirs::home_dir()
                                        .unwrap_or_else(|| PathBuf::from("."))
                                        .join(s)
                                } else {
                                    PathBuf::from(&raw)
                                };
                                let fname = local
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("upload.bin")
                                    .to_string();
                                let remote = format!(
                                    "{}/{}",
                                    self.sftp.current_path.trim_end_matches('/'),
                                    fname
                                );
                                self.start_sftp_upload(profile, local, remote, false);
                            }
                        }
                        self.sftp.upload_open = false;
                        self.sftp.upload_local_path.clear();
                        self.active_input = None;
                    }
                    ActiveField::Search => {
                        self.active_input = None;
                    }
                    ActiveField::RenameGroup => {
                        self.commit_rename_group();
                        self.active_input = None;
                    }
                    ActiveField::RenameHost => {
                        self.commit_rename_host();
                        self.active_input = None;
                    }
                    ActiveField::NewFolder => {
                        self.commit_new_folder();
                        self.active_input = None;
                    }
                    ActiveField::SnippetTitle => {
                        self.active_input = Some(ActiveField::SnippetCommand);
                    }
                    ActiveField::SnippetCommand => {
                        let title = self.new_snippet_title.trim().to_string();
                        let raw_cmd = self.new_snippet_cmd.trim().to_string();
                        if !raw_cmd.is_empty() {
                            let final_title = if title.is_empty() {
                                raw_cmd.chars().take(24).collect()
                            } else {
                                title
                            };
                            let cmd_with_nl = if raw_cmd.ends_with('\n') {
                                raw_cmd
                            } else {
                                format!("{raw_cmd}\n")
                            };
                            self.snippets.push(UserSnippet {
                                id: uuid::Uuid::new_v4().to_string(),
                                title: final_title,
                                command: cmd_with_nl,
                            });
                            let _ = save_snippets(&self.snippets);
                            self.show_toast("已保存命令片段".to_string());
                        }
                        self.new_snippet_open = false;
                        self.new_snippet_title.clear();
                        self.new_snippet_cmd.clear();
                        self.active_input = None;
                    }
                    ActiveField::TermSearch => {
                        if ks.modifiers.shift {
                            self.step_term_search(-1);
                        } else {
                            self.step_term_search(1);
                        }
                    }
                }
                return true;
            }
            "tab" => match field {
                ActiveField::QuickTarget => {
                    self.active_input = Some(ActiveField::QuickPassword);
                    return true;
                }
                ActiveField::QuickPassword => {
                    self.active_input = Some(ActiveField::QuickTarget);
                    return true;
                }
                ActiveField::FormName
                | ActiveField::FormHost
                | ActiveField::FormPort
                | ActiveField::FormUser
                | ActiveField::FormPassword
                | ActiveField::FormProxyJump
                | ActiveField::FormPortForwards => {
                    self.active_input = Some(match field {
                        ActiveField::FormName => ActiveField::FormHost,
                        ActiveField::FormHost => ActiveField::FormPort,
                        ActiveField::FormPort => ActiveField::FormUser,
                        ActiveField::FormUser => ActiveField::FormPassword,
                        ActiveField::FormPassword => ActiveField::FormProxyJump,
                        ActiveField::FormProxyJump => ActiveField::FormPortForwards,
                        _ => ActiveField::FormName,
                    });
                    return true;
                }
                _ => return false,
            },
            "backspace" => {
                let clear_all = self.input_selected_all;
                let sel = self.input_sel_range.take();
                self.input_selected_all = false;
                if let Some(target) = self.active_input_text_mut() {
                    if clear_all {
                        target.clear();
                    } else if let Some((s, e)) = sel {
                        let lo = s.min(e);
                        let hi = s.max(e);
                        if hi > lo {
                            let kept: String = target
                                .chars()
                                .take(lo)
                                .chain(target.chars().skip(hi))
                                .collect();
                            *target = kept;
                        } else {
                            target.pop();
                        }
                    } else {
                        target.pop();
                    }
                }
                if field == ActiveField::TermSearch {
                    self.recompute_term_search(true);
                }
                return true;
            }
            _ => {
                if let Some(ch) = &ks.key_char {
                    if !ks.modifiers.platform && !ks.modifiers.control {
                        let clear_all = self.input_selected_all;
                        let sel = self.input_sel_range.take();
                        self.input_selected_all = false;
                        if let Some(target) = self.active_input_text_mut() {
                            if clear_all {
                                target.clear();
                                target.push_str(ch);
                            } else if let Some((s, e)) = sel {
                                let lo = s.min(e);
                                let hi = s.max(e);
                                if hi > lo {
                                    let before: String = target.chars().take(lo).collect();
                                    let after: String = target.chars().skip(hi).collect();
                                    *target = format!("{before}{ch}{after}");
                                } else {
                                    target.push_str(ch);
                                }
                            } else {
                                target.push_str(ch);
                            }
                        }
                        if field == ActiveField::TermSearch {
                            self.recompute_term_search(true);
                        }
                        return true;
                    }
                }
            }
        }
        false
    }


    fn render_sidebar(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let seg_btn = |label: &'static str, tab: SidebarTab, cx: &mut Context<Self>| {
            let active = self.sidebar_tab == tab;
            div()
                .id(SharedString::from(format!("seg-{label}")))
                .flex_1()
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .bg(if active {
                    p.bg_surface
                } else {
                    c(0x00000000)
                })
                .border_1()
                .border_color(if active {
                    p.border_subtle
                } else {
                    c(0x00000000)
                })
                .cursor_pointer()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if active {
                    p.text_primary
                } else {
                    p.text_secondary
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sidebar_tab = tab;
                    cx.notify();
                }))
                .child(label)
        };

        let segmented = div().px_2p5().pt_2p5().pb_1().child(
            div()
                .p(px(2.0))
                .rounded(px(8.0))
                .bg(p.bg_elevated)
                .flex()
                .items_center()
                .gap(px(2.0))
                .child(seg_btn("会话", SidebarTab::Sessions, cx))
                .child(seg_btn("命令", SidebarTab::Snippets, cx)),
        );

        let middle_content = match self.sidebar_tab {
            SidebarTab::Snippets => {
                let mut snip_list = div()
                    .flex_1()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .overflow_hidden();

                snip_list = snip_list.child(
                    div()
                        .px_1()
                        .pb_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.text_muted)
                                .child("点击发送到当前终端"),
                        )
                        .child(
                            div()
                                .id("snippet-add-btn")
                                .px_1p5()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(p.accent_soft)
                                .border_1()
                                .border_color(p.accent_border)
                                .text_size(px(10.5))
                                .text_color(p.accent)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.new_snippet_open = !this.new_snippet_open;
                                    if this.new_snippet_open {
                                        this.new_snippet_title.clear();
                                        this.new_snippet_cmd.clear();
                                        this.active_input = Some(ActiveField::SnippetTitle);
                                        this.focus_handle.focus(window, cx);
                                    } else {
                                        this.active_input = None;
                                    }
                                    cx.notify();
                                }))
                                .child(if self.new_snippet_open { "取消" } else { "+ 新增" }),
                        ),
                );

                if self.new_snippet_open {
                    let title_active = self.active_input == Some(ActiveField::SnippetTitle);
                    let cmd_active = self.active_input == Some(ActiveField::SnippetCommand);
                    let title_field = self.bind_input_mouse(
                        div()
                            .id("new-snippet-title-input")
                            .h(px(26.0))
                            .px_2()
                            .rounded(px(5.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(if title_active { p.accent } else { p.border_subtle })
                            .flex()
                            .items_center()
                            .cursor_text()
                            .text_size(px(11.5))
                            .child(render_input_value(
                                &self.new_snippet_title,
                                "名称（如 查看端口）",
                                title_active,
                                false,
                                self.cursor_blink_on,
                                p,
                                self.input_ime(ActiveField::SnippetTitle, cx),
                            )),
                        ActiveField::SnippetTitle,
                        cx,
                    );
                    let cmd_field = self.bind_input_mouse(
                        div()
                            .id("new-snippet-cmd-input")
                            .h(px(26.0))
                            .px_2()
                            .rounded(px(5.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(if cmd_active { p.accent } else { p.border_subtle })
                            .flex()
                            .items_center()
                            .cursor_text()
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .child(render_input_value(
                                &self.new_snippet_cmd,
                                "命令（回车保存）",
                                cmd_active,
                                false,
                                self.cursor_blink_on,
                                p,
                                self.input_ime(ActiveField::SnippetCommand, cx),
                            )),
                        ActiveField::SnippetCommand,
                        cx,
                    );
                    snip_list = snip_list.child(
                        div()
                            .p_2()
                            .mb_1()
                            .rounded(px(6.0))
                            .bg(p.bg_surface)
                            .border_1()
                            .border_color(p.border_strong)
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.active_input = Some(ActiveField::SnippetTitle);
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        }),
                                    )
                                    .child(title_field),
                            )
                            .child(
                                div()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.active_input = Some(ActiveField::SnippetCommand);
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        }),
                                    )
                                    .child(cmd_field),
                            ),
                    );
                }

                let sq = self.search_query.trim().to_lowercase();
                for (idx, snip) in self.snippets.iter().enumerate() {
                    if !sq.is_empty()
                        && !snip.title.to_lowercase().contains(&sq)
                        && !snip.command.to_lowercase().contains(&sq)
                    {
                        continue;
                    }
                    let cmd_str = snip.command.clone();
                    let del_id = snip.id.clone();
                    snip_list = snip_list.child(
                        div()
                            .id(SharedString::from(format!("snip-{idx}")))
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.0))
                            .bg(p.bg_surface)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(group) = this.tabs.get(this.active_tab) {
                                    if let Some(pane) = group.active_pane() {
                                        pane.write_str(&cmd_str);
                                    }
                                }
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_primary)
                                            .truncate()
                                            .child(snip.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("snip-del-{idx}")))
                                            .px_1()
                                            .rounded(px(3.0))
                                            .text_size(px(11.0))
                                            .text_color(p.text_muted)
                                            .hover(|s| s.bg(p.bg_elevated).text_color(c(0xf43f5eff)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.snippets.retain(|s| s.id != del_id);
                                                let _ = save_snippets(&this.snippets);
                                                this.show_toast("已删除命令片段".to_string());
                                                cx.notify();
                                            }))
                                            .child("×"),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.0))
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(snip.command.trim().to_string()),
                            ),
                    );
                }
                snip_list
            }
            SidebarTab::Sessions => {
                let q = self.search_query.trim().to_lowercase();
                let filtered: Vec<SessionProfile> = self
                    .profiles
                    .iter()
                    .filter(|item| {
                        if q.is_empty() {
                            return true;
                        }
                        item.name.to_lowercase().contains(&q)
                            || item.host.to_lowercase().contains(&q)
                            || item.username.to_lowercase().contains(&q)
                            || item.group.to_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();

                let mut grouped: BTreeMap<String, Vec<SessionProfile>> = BTreeMap::new();
                for f in &self.extra_folders {
                    if q.is_empty() || f.to_lowercase().contains(&q) {
                        grouped.entry(f.clone()).or_default();
                    }
                }
                for item in &filtered {
                    grouped
                        .entry(item.group.clone())
                        .or_default()
                        .push(item.clone());
                }

                let active_profile_id = self
                    .tabs
                    .get(self.active_tab)
                    .and_then(|g| g.active_pane())
                    .map(|t| t.profile.id.as_str());

                let search_active = self.active_input == Some(ActiveField::Search);

                let search_row = div()
                    .px_2p5()
                    .pt_1p5()
                    .pb_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("sidebar-search")
                            .flex_1()
                            .h(px(28.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(px(6.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(if search_active {
                                p.accent_border
                            } else {
                                p.border_subtle
                            })
                            .cursor_text()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.active_input = Some(ActiveField::Search);
                                    let char_len = this.search_query.chars().count();
                                    if ev.click_count >= 2 && char_len > 0 {
                                        this.input_selected_all = true;
                                        this.input_sel_range = Some((0, char_len));
                                        this.input_drag_field = None;
                                    } else {
                                        this.input_selected_all = false;
                                        this.input_sel_range = None;
                                        this.input_drag_field = Some(ActiveField::Search);
                                        this.input_drag_start_x = f32::from(ev.position.x);
                                    }
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }),
                            )
                            .child(icon("icons/search.svg", 12.0, p.text_muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_size(px(12.0))
                                    .child(render_input_value(
                                        &self.search_query,
                                        "过滤主机...",
                                        search_active,
                                        false,
                                        self.cursor_blink_on,
                                        p,
                                        self.input_ime(ActiveField::Search, cx),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-add-ssh")
                            .w(px(28.0))
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .bg(if self.ssh_form.open {
                                p.accent_soft
                            } else {
                                p.bg_base
                            })
                            .border_1()
                            .border_color(if self.ssh_form.open {
                                p.accent_border
                            } else {
                                p.border_subtle
                            })
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.ssh_form.open {
                                    this.ssh_form = NewSshForm::default();
                                    this.active_input = None;
                                } else {
                                    this.ssh_form = NewSshForm {
                                        open: true,
                                        ..NewSshForm::default()
                                    };
                                    this.active_input = Some(ActiveField::FormHost);
                                }
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(icon(
                                if self.ssh_form.open {
                                    "icons/x.svg"
                                } else {
                                    "icons/plus.svg"
                                },
                                13.0,
                                if self.ssh_form.open {
                                    p.accent
                                } else {
                                    p.text_primary
                                },
                            )),
                    );

                let mut list = div()
                    .id("sidebar-scroll-list")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px_2()
                    .pt_1()
                    .pb_2()
                    .overflow_y_scroll()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.context_menu = Some(ContextMenuState {
                                target: ContextTarget::SidebarBlank,
                                x: ev.position.x,
                                y: ev.position.y,
                            });
                            cx.notify();
                        }),
                    );

                if self.new_folder_open {
                    list = list.child(
                        div()
                            .id("new-folder-box")
                            .w_full()
                            .flex_shrink_0()
                            .h(px(28.0))
                            .px_2p5()
                            .rounded(px(7.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.accent)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon("icons/folder-plus.svg", 13.0, p.accent))
                            .child(
                                self.bind_input_mouse(
                                    div()
                                        .id("new-folder-input")
                                        .flex_1()
                                        .cursor_text()
                                        .text_size(px(12.0))
                                        .child(render_input_value(
                                            &self.new_folder_name,
                                            "输入文件夹名称后按 Enter...",
                                            true,
                                            false,
                                            self.cursor_blink_on,
                                            p,
                                            self.input_ime(ActiveField::NewFolder, cx),
                                        )),
                                    ActiveField::NewFolder,
                                    cx,
                                ),
                            ),
                    );
                }

                if self.ssh_form.open {
                    let field_row = |label: &'static str,
                                     val: String,
                                     field: ActiveField,
                                     is_password: bool,
                                     cx: &mut Context<Self>| {
                        let is_active = self.active_input == Some(field);
                        let masked = is_password && !self.show_form_password;
                        let show_pwd = self.show_form_password;
                        self.bind_input_mouse(
                            div()
                                .id(SharedString::from(format!("field-{label}")))
                                .h(px(28.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(6.0))
                                .bg(p.bg_base)
                                .border_1()
                                .border_color(if is_active {
                                    p.accent
                                } else {
                                    p.border_subtle
                                })
                                .cursor_text()
                                .overflow_hidden()
                                .text_size(px(12.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(render_input_value(
                                            &val,
                                            label,
                                            is_active,
                                            masked,
                                            self.cursor_blink_on,
                                            p,
                                            self.input_ime(field, cx),
                                        )),
                                )
                                .when(is_password, |el| {
                                    el.child(
                                        div()
                                            .id("form-pwd-eye-toggle")
                                            .size(px(20.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(4.0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(p.bg_hover))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.show_form_password =
                                                        !this.show_form_password;
                                                    cx.notify();
                                                }),
                                            )
                                            .child(icon(
                                                if show_pwd {
                                                    "icons/eye.svg"
                                                } else {
                                                    "icons/eye-off.svg"
                                                },
                                                12.5,
                                                p.text_muted,
                                            )),
                                    )
                                }),
                            field,
                            cx,
                        )
                    };

                    let f_name = field_row("名称 (可选)", self.ssh_form.name.clone(), ActiveField::FormName, false, cx);
                    let f_host = field_row("主机 IP / 域名", self.ssh_form.host.clone(), ActiveField::FormHost, false, cx);
                    let f_port = field_row("端口", self.ssh_form.port.clone(), ActiveField::FormPort, false, cx);
                    let f_user = field_row("用户名", self.ssh_form.user.clone(), ActiveField::FormUser, false, cx);
                    let f_pwd = field_row(
                        "密码 (留空用公钥)",
                        self.ssh_form.password.clone(),
                        ActiveField::FormPassword,
                        true,
                        cx,
                    );
                    let f_jump = field_row(
                        "跳板机 (可选, 如 bastion 或 user@ip)",
                        self.ssh_form.proxy_jump.clone(),
                        ActiveField::FormProxyJump,
                        false,
                        cx,
                    );
                    let f_fwd = field_row(
                        "端口转发 (L:8080:127.0.0.1:80, D:1080)",
                        self.ssh_form.port_forwards.clone(),
                        ActiveField::FormPortForwards,
                        false,
                        cx,
                    );
                    let is_telnet = matches!(
                        self.ssh_form.kind,
                        SessionKind::Telnet | SessionKind::Serial
                    );
                    let proto_btn = |id: &'static str,
                                     label: &'static str,
                                     kind: SessionKind,
                                     default_p: &'static str,
                                     cx: &mut Context<Self>| {
                        let active = self.ssh_form.kind == kind;
                        div()
                            .id(id)
                            .flex_1()
                            .h(px(24.0))
                            .rounded(px(5.0))
                            .bg(if active { p.accent_soft } else { p.bg_base })
                            .border_1()
                            .border_color(if active {
                                p.accent_border
                            } else {
                                p.border_subtle
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active { p.accent } else { p.text_muted })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ssh_form.kind = kind.clone();
                                if matches!(
                                    this.ssh_form.port.as_str(),
                                    "" | "22" | "23" | "115200"
                                ) {
                                    this.ssh_form.port = default_p.to_string();
                                }
                                cx.notify();
                            }))
                            .child(label)
                    };
                    let proto_row = div()
                        .flex()
                        .gap_1()
                        .child(proto_btn("form-proto-ssh", "SSH", SessionKind::Ssh, "22", cx))
                        .child(proto_btn("form-proto-telnet", "Telnet", SessionKind::Telnet, "23", cx))
                        .child(proto_btn("form-proto-mosh", "Mosh", SessionKind::Mosh, "22", cx))
                        .child(proto_btn("form-proto-serial", "Serial", SessionKind::Serial, "115200", cx));

                    let is_editing = self.ssh_form.editing_id.is_some();
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .p_2p5()
                            .mb_1()
                            .rounded(px(8.0))
                            .bg(p.bg_surface)
                            .border_1()
                            .border_color(p.border_strong)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text_primary)
                                            .child(if is_editing {
                                                "编辑 SSH 主机"
                                            } else {
                                                "新建 SSH 会话"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("btn-close-ssh-form")
                                            .size(px(20.0))
                                            .rounded(px(5.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .hover(|s| s.bg(p.bg_hover))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.ssh_form = NewSshForm::default();
                                                this.active_input = None;
                                                this.focus_handle.focus(window, cx);
                                                cx.notify();
                                            }))
                                            .child(icon("icons/x.svg", 12.0, p.text_muted)),
                                    ),
                            )
                            .child(proto_row)
                            .child(f_name)
                            .child(f_host)
                            .child(
                                div()
                                    .flex()
                                    .gap_1p5()
                                    .child(div().w(px(60.0)).child(f_port))
                                    .when(!is_telnet, |el| el.child(div().flex_1().child(f_user))),
                            )
                            .when(!is_telnet, |el| {
                                el.child(f_pwd).child(f_jump).child(f_fwd)
                            })
                            .child(
                                div()
                                    .id("btn-connect-ssh")
                                    .h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .cursor_pointer()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.on_accent)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_ssh_form();
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child(if is_editing {
                                        "保存修改"
                                    } else {
                                        "连接并保存"
                                    }),
                            ),
                    );
                }

                for (group, items) in grouped {
                    let is_collapsed = self.collapsed_groups.contains(&group);
                    let is_renaming = self.renaming_group.as_deref() == Some(group.as_str());
                    let group_for_click = group.clone();
                    let group_for_ctx = group.clone();
                    let count = items.len();

                    list = list.child(
                        div()
                            .id(SharedString::from(format!("group-{group}")))
                            .w_full()
                            .flex_shrink_0()
                            .px_2()
                            .py_1()
                            .mt_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .rounded(px(6.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.context_menu = Some(ContextMenuState {
                                        target: ContextTarget::Group(group_for_ctx.clone()),
                                        x: ev.position.x,
                                        y: ev.position.y,
                                    });
                                    cx.notify();
                                }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                if this.renaming_group.as_deref() == Some(group_for_click.as_str()) {
                                    return;
                                }
                                if this.collapsed_groups.contains(&group_for_click) {
                                    this.collapsed_groups.remove(&group_for_click);
                                } else {
                                    this.collapsed_groups.insert(group_for_click.clone());
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_secondary)
                                    .child(icon(
                                        if is_collapsed {
                                            "icons/chevron-right.svg"
                                        } else {
                                            "icons/chevron-down.svg"
                                        },
                                        12.0,
                                        p.text_muted,
                                    ))
                                    .child(icon("icons/folder.svg", 13.0, p.text_secondary))
                                    .child(if is_renaming {
                                        self.bind_input_mouse(
                                            div()
                                                .id("rename-group-input")
                                                .flex_1()
                                                .h(px(20.0))
                                                .px_1p5()
                                                .rounded(px(4.0))
                                                .bg(p.bg_base)
                                                .border_1()
                                                .border_color(p.accent)
                                                .flex()
                                                .items_center()
                                                .cursor_text()
                                                .text_size(px(11.5))
                                                .child(render_input_value(
                                                    &self.renaming_group_text,
                                                    "分组名...",
                                                    true,
                                                    false,
                                                    self.cursor_blink_on,
                                                    p,
                                                    self.input_ime(ActiveField::RenameGroup, cx),
                                                )),
                                            ActiveField::RenameGroup,
                                            cx,
                                        )
                                        .into_any_element()
                                    } else {
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .child(group)
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                div()
                                    .pr_0p5()
                                    .font_family("Menlo")
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child(format!("{count}")),
                            ),
                    );

                    if !is_collapsed {
                        for item in items {
                            let p_clone = item.clone();
                            let ctx_id = item.id.clone();
                            let drag_id = item.id.clone();
                            let drag_name = item.name.clone();
                            let drop_target_id = item.id.clone();
                            let is_active = active_profile_id == Some(item.id.as_str());
                            let is_renaming_host =
                                self.renaming_host.as_deref() == Some(item.id.as_str());
                            let dot_color = match item.kind {
                                SessionKind::LocalShell => c(0x10b981ff),
                                SessionKind::Ssh => p.accent,
                                SessionKind::Telnet => c(0xf59e0bff),
                                SessionKind::Serial => c(0x8b5cf6ff),
                                SessionKind::Mosh => c(0x06b6d4ff),
                            };
                            let subtitle = self.host_subtitle(&item);
                            let accent_col = p.accent;

                            let non_default_port = match item.kind {
                                SessionKind::Ssh if item.port != 22 => {
                                    Some(format!(":{}", item.port))
                                }
                                _ => None,
                            };

                            list = list.child(
                                div()
                                    .id(SharedString::from(format!("session-{}", item.id)))
                                    .w_full()
                                    .flex_shrink_0()
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .pl(px(22.0))
                                    .pr_2p5()
                                    .py_1p5()
                                    .rounded(px(7.0))
                                    .bg(if is_active {
                                        p.bg_surface
                                    } else {
                                        c(0x00000000)
                                    })
                                    .border_1()
                                    .border_color(if is_active {
                                        p.accent_border
                                    } else {
                                        c(0x00000000)
                                    })
                                    .hover(|s| s.bg(if is_active { p.bg_surface } else { p.bg_hover }))
                                    .cursor_pointer()
                                    .on_drag(
                                        DragHost {
                                            id: drag_id,
                                            name: drag_name,
                                        },
                                        |info, _, _, cx| cx.new(|_| info.clone()),
                                    )
                                    .drag_over::<DragHost>(move |style, _, _, _| {
                                        style.border_t_2().border_color(accent_col)
                                    })
                                    .on_drop(cx.listener(move |this, info: &DragHost, _, cx| {
                                        this.reorder_host(&info.id, &drop_target_id);
                                        cx.notify();
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.context_menu = Some(ContextMenuState {
                                                target: ContextTarget::Host(ctx_id.clone()),
                                                x: ev.position.x,
                                                y: ev.position.y,
                                            });
                                            cx.notify();
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.context_menu = None;
                                        if this.renaming_host.as_deref()
                                            == Some(p_clone.id.as_str())
                                        {
                                            return;
                                        }
                                        this.open_profile(p_clone.clone());
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .rounded_full()
                                            .bg(dot_color)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.5))
                                            .child(if is_renaming_host {
                                                self.bind_input_mouse(
                                                    div()
                                                        .id("rename-host-input")
                                                        .w_full()
                                                        .h(px(20.0))
                                                        .px_1p5()
                                                        .rounded(px(4.0))
                                                        .bg(p.bg_base)
                                                        .border_1()
                                                        .border_color(p.accent)
                                                        .flex()
                                                        .items_center()
                                                        .cursor_text()
                                                        .text_size(px(12.0))
                                                        .child(render_input_value(
                                                            &self.renaming_host_text,
                                                            "主机名称...",
                                                            true,
                                                            false,
                                                            self.cursor_blink_on,
                                                            p,
                                                            self.input_ime(
                                                                ActiveField::RenameHost,
                                                                cx,
                                                            ),
                                                        )),
                                                    ActiveField::RenameHost,
                                                    cx,
                                                )
                                                .into_any_element()
                                            } else {
                                                div()
                                                    .w_full()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if is_active {
                                                        p.accent
                                                    } else {
                                                        p.text_primary
                                                    })
                                                    .truncate()
                                                    .child(item.name.clone())
                                                    .into_any_element()
                                            })
                                            .when_some(subtitle, |el, sub| {
                                                el.child(
                                                    div()
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .font_family("Menlo")
                                                        .text_size(px(11.0))
                                                        .text_color(p.text_muted)
                                                        .truncate()
                                                        .child(sub),
                                                )
                                            }),
                                    )
                                    .when_some(non_default_port, |el, badge| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .font_family("Menlo")
                                                .text_size(px(10.0))
                                                .text_color(p.text_muted)
                                                .child(badge),
                                        )
                                    }),
                            );
                        }
                    }
                }

                if self.profiles.is_empty() && !self.ssh_form.open {
                    list = list.child(
                        div()
                            .mt_6()
                            .mx_1()
                            .p_4()
                            .rounded(px(9.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.border_subtle)
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2p5()
                            .child(icon("icons/terminal.svg", 22.0, p.text_muted))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_secondary)
                                    .child("暂无已保存主机"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.text_muted)
                                    .child("可一键从 ~/.ssh/config 导入"),
                            )
                            .child(
                                div()
                                    .id("empty-import-ssh-btn")
                                    .mt_1()
                                    .h(px(28.0))
                                    .px_3()
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.on_accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import_from_ssh_config();
                                        cx.notify();
                                    }))
                                    .child(icon("icons/download.svg", 12.0, p.on_accent))
                                    .child("一键导入本地 SSH"),
                            ),
                    );
                }

                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(search_row)
                    .child(list)
            }
        };

        let palette_trigger = div()
            .p_2()
            .border_t_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .child(
                div()
                    .id("sidebar-cmd-palette")
                    .flex_1()
                    .h(px(30.0))
                    .px_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded(px(6.0))
                    .bg(p.bg_base)
                    .border_1()
                    .border_color(p.border_subtle)
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.palette_open = true;
                        this.palette_query.clear();
                        this.active_input = Some(ActiveField::PaletteQuery);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(icon("icons/search.svg", 12.0, p.text_muted))
                            .child("快速面板"),
                    )
                    .child(div().text_size(px(11.0)).child("⌘P")),
            );

        // Always mounted: the width spring below animates 252 <-> 0, so
        // opening/closing glides instead of the whole layout jumping.
        // The inner content is clipped by `overflow_hidden` at width 0.
        let inner = div()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .bg(p.bg_sidebar)
            .border_r_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .child(segmented)
            .child(middle_content)
            .child(palette_trigger);
        div()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .child(inner)
            .with_spring(
                "sidebar-width",
                SpringAnimation::new(SLIDE_SPRING).to(sidebar_width_px(self.sidebar_open)),
                |el, width: f32| el.w(px(width)),
            )
    }

    fn render_welcome_view(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let target_active = self.active_input == Some(ActiveField::QuickTarget);
        let pwd_active = self.active_input == Some(ActiveField::QuickPassword);

        let quick_card = div()
            .w_full()
            .p_4()
            .rounded(px(12.0))
            .bg(p.bg_sidebar)
            .border_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_secondary)
                    .child(icon("icons/zap.svg", 13.0, p.accent))
                    .child("快速 SSH 直连"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        self.bind_input_mouse(
                            div()
                                .id("quick-target")
                                .flex_1()
                                .h(px(34.0))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(px(8.0))
                                .bg(p.bg_base)
                                .border_1()
                                .border_color(if target_active {
                                    p.accent
                                } else {
                                    p.border_subtle
                                })
                                .cursor_text()
                                .overflow_hidden()
                                .text_size(px(12.5))
                                .child(render_input_value(
                                    &self.quick_target,
                                    "user@host:port",
                                    target_active,
                                    false,
                                    self.cursor_blink_on,
                                    p,
                                    self.input_ime(ActiveField::QuickTarget, cx),
                                )),
                            ActiveField::QuickTarget,
                            cx,
                        ),
                    )
                    .child(
                        self.bind_input_mouse(
                            div()
                                .id("quick-password")
                                .w(px(148.0))
                                .h(px(34.0))
                                .pl_3()
                                .pr_1p5()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(8.0))
                                .bg(p.bg_base)
                                .border_1()
                                .border_color(if pwd_active {
                                    p.accent
                                } else {
                                    p.border_subtle
                                })
                                .cursor_text()
                                .overflow_hidden()
                                .text_size(px(12.5))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(render_input_value(
                                            &self.quick_password,
                                            "密码 (可选)",
                                            pwd_active,
                                            !self.show_quick_password,
                                            self.cursor_blink_on,
                                            p,
                                            self.input_ime(ActiveField::QuickPassword, cx),
                                        )),
                                )
                                .child(
                                    div()
                                        .id("quick-pwd-eye-toggle")
                                        .size(px(22.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(5.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(p.bg_hover))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.show_quick_password =
                                                    !this.show_quick_password;
                                                cx.notify();
                                            }),
                                        )
                                        .child(icon(
                                            if self.show_quick_password {
                                                "icons/eye.svg"
                                            } else {
                                                "icons/eye-off.svg"
                                            },
                                            13.0,
                                            p.text_muted,
                                        )),
                                ),
                            ActiveField::QuickPassword,
                            cx,
                        ),
                    )
                    .child(
                        div()
                            .id("quick-connect-btn")
                            .h(px(34.0))
                            .px_4()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .bg(p.accent)
                            .cursor_pointer()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.on_accent)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_quick_connect();
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child("连接"),
                    ),
            )
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("welcome-local-btn")
                            .px_2()
                            .py_1()
                            .rounded(px(6.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_secondary)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_profile(SessionProfile::local_default());
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(icon("icons/terminal.svg", 13.0, c(0x10b981ff)))
                            .child("本地终端"),
                    )
                    .child(
                        div()
                            .id("welcome-new-ssh")
                            .px_2()
                            .py_1()
                            .rounded(px(6.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.sidebar_open = true;
                                this.sidebar_tab = SidebarTab::Sessions;
                                this.ssh_form.open = true;
                                this.active_input = Some(ActiveField::FormHost);
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child("+ 新建保存会话"),
                    ),
            );

        let recent_hosts: Vec<SessionProfile> = self.profiles.iter().take(6).cloned().collect();
        let mut grid = div().w_full().grid().grid_cols(2).gap_2();
        for item in recent_hosts {
            let p_clone = item.clone();
            let dot_color = match item.kind {
                SessionKind::LocalShell => c(0x10b981ff),
                SessionKind::Ssh => p.accent,
                SessionKind::Telnet => c(0xf59e0bff),
                SessionKind::Serial => c(0x8b5cf6ff),
                SessionKind::Mosh => c(0x06b6d4ff),
            };
            let sub = self.host_subtitle(&item);

            grid = grid.child(
                div()
                    .id(SharedString::from(format!("recent-{}", item.id)))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px_3()
                    .py_2p5()
                    .rounded(px(8.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_subtle)
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_profile(p_clone.clone());
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded_full()
                            .bg(dot_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .truncate()
                                    .child(item.name.clone()),
                            )
                            .when_some(sub, |el, s| {
                                el.child(
                                    div()
                                        .w_full()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_family("Menlo")
                                        .text_size(px(11.0))
                                        .text_color(p.text_muted)
                                        .truncate()
                                        .child(s),
                                )
                            }),
                    ),
            );
        }

        let recent_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_muted)
                            .child("最近会话"),
                    )
                    .child(
                        div()
                            .id("welcome-mask-toggle")
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.0))
                            .text_color(p.accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ip_mode = match this.ip_mode {
                                    IpDisplayMode::Masked => IpDisplayMode::NameOnly,
                                    IpDisplayMode::NameOnly => IpDisplayMode::Full,
                                    IpDisplayMode::Full => IpDisplayMode::Masked,
                                };
                                this.save_prefs();
                                cx.notify();
                            }))
                            .child(icon(
                                if self.ip_mode == IpDisplayMode::Full {
                                    "icons/eye.svg"
                                } else {
                                    "icons/eye-off.svg"
                                },
                                12.0,
                                p.accent,
                            ))
                            .child(match self.ip_mode {
                                IpDisplayMode::Full => "完整IP",
                                IpDisplayMode::Masked => "已脱敏",
                                IpDisplayMode::NameOnly => "仅名称",
                            }),
                    ),
            )
            .child(grid);

        div()
            .flex_1()
            .h_full()
            .bg(p.bg_base)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(510.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                // Layered squircle Brand Logo
                                div()
                                    .size(px(54.0))
                                    .rounded(px(15.0))
                                    .bg(p.accent_soft)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .size(px(42.0))
                                            .rounded(px(11.0))
                                            .bg(p.accent)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon("icons/logo-mark.svg", 22.0, p.on_accent)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("WeShell"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(p.text_muted)
                                    .child("按 ⌘P 快速直达任意主机，或 ⌘T 打开本地终端"),
                            ),
                    )
                    .child(quick_card)
                    .child(recent_section),
            )
    }

    fn render_monitor_strip(
        &self,
        stats: Option<&ServerStats>,
        p: AppTheme,
        compact: bool,
    ) -> impl IntoElement {
        let bar_w = if compact { 28.0 } else { 44.0 };
        let stats_row = if let Some(s) = stats {
            let mem_pct = if s.mem_total_mb > 0 {
                (s.mem_used_mb as f32 / s.mem_total_mb as f32 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let metric_pill = |label: &'static str, value: String, pct: f32, bar_col: Hsla| {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(if compact { 10.0 } else { 11.0 }))
                            .text_color(p.text_muted)
                            .child(label),
                    )
                    .child(
                        div()
                            .w(px(bar_w))
                            .h(px(4.5))
                            .rounded_full()
                            .bg(p.bg_elevated)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(bar_w * (pct / 100.0)))
                                    .rounded_full()
                                    .bg(bar_col),
                            ),
                    )
                    .child(
                        div()
                            .font_family("Menlo")
                            .text_size(px(if compact { 10.0 } else { 11.0 }))
                            .text_color(p.text_secondary)
                            .child(value),
                    )
            };

            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(if compact { 10.0 } else { 16.0 }))
                .child(metric_pill(
                    "CPU",
                    format!("{:.1}%", s.cpu_pct),
                    s.cpu_pct,
                    if s.cpu_pct > 80.0 {
                        c(0xf43f5eff)
                    } else {
                        p.accent
                    },
                ))
                .child(metric_pill(
                    "MEM",
                    if s.mem_total_mb >= 1024 {
                        format!(
                            "{:.1}/{:.1}G",
                            s.mem_used_mb as f64 / 1024.0,
                            s.mem_total_mb as f64 / 1024.0
                        )
                    } else {
                        format!("{}/{}M", s.mem_used_mb, s.mem_total_mb)
                    },
                    mem_pct,
                    c(0x10b981ff),
                ))
                .child(metric_pill(
                    "DISK",
                    format!("{}%", s.disk_pct),
                    s.disk_pct as f32,
                    c(0xf59e0bff),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(if compact { 10.0 } else { 11.0 }))
                        .child(div().text_color(p.text_muted).child("LOAD"))
                        .child(
                            div()
                                .font_family("Menlo")
                                .text_color(p.text_secondary)
                                .child(s.load_avg.clone()),
                        ),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(if compact { 10.0 } else { 11.0 }))
                .text_color(p.text_muted)
                .child(if compact || self.active_ssh_profile().is_some() {
                    "正在采集服务器实时指标..."
                } else {
                    "实时监控仅支持已连接的 SSH 主机"
                })
        };

        div()
            .min_h(px(if compact { 24.0 } else { 30.0 }))
            .w_full()
            .px(px(if compact { 10.0 } else { 12.0 }))
            .py(px(if compact { 3.0 } else { 0.0 }))
            .flex_shrink_0()
            .bg(p.bg_sidebar)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(
                        "icons/activity.svg",
                        if compact { 11.5 } else { 13.0 },
                        p.accent,
                    ))
                    .child(stats_row),
            )
    }

    fn render_monitor_bar(&self, p: AppTheme) -> impl IntoElement {
        self.render_monitor_strip(self.monitor.stats.as_ref(), p, false)
    }

    /// Drawer header: title + ⋮ menu + refresh + close. The ⋮ menu
    /// holds the drawer position and show-local shortcuts (the same
    /// preferences as the settings modal).
    fn render_drawer_header(&self, p: AppTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let header = div()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(icon("icons/hard-drive.svg", 14.0, p.accent))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("SFTP 文件管理"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("sftp-menu-btn")
                            .p_1()
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sftp.menu_open = !this.sftp.menu_open;
                                cx.notify();
                            }))
                            .child(icon("icons/more-vertical.svg", 13.0, p.text_secondary)),
                    )
                    .child(
                        div()
                            .id("sftp-refresh")
                            .p_1()
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                // While a listing is in flight, ignore
                                // repeat clicks.
                                if !this.sftp.loading {
                                    this.refresh_sftp();
                                }
                                cx.notify();
                            }))
                            .when(!self.sftp.loading, |el| {
                                el.child(icon("icons/refresh-cw.svg", 13.0, p.text_secondary))
                            })
                            .when(self.sftp.loading, |el| {
                                el.child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(p.accent)
                                        .child(spinner_char(self.spinner_frame)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("sftp-close")
                            .p_1()
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sftp.open = false;
                                cx.notify();
                            }))
                            .child(icon("icons/x.svg", 13.0, p.text_secondary)),
                    ),
            );

        header.into_any_element()
    }
/// Compact "MM-DD HH:MM" for a server `ls` mtime string
/// ("2026-12-11 09:13" -> "12-11 09:13"); anything else passes
/// through unchanged (e.g. the "Dec 11 09:13" fallback).
fn format_remote_mtime(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 16 && b[4] == b'-' && b[7] == b'-' && b[10] == b' ' {
        format!("{} {}", &s[5..10], &s[11..16])
    } else {
        s.to_string()
    }
}

/// The four scrollable columns of a file-table row: 名称 (flex, min
/// 150px), 属主/权限 (112px), 大小 (64px, right-aligned), 修改时间
/// (92px). The 操作 column is NOT here — it lives in the fixed rail
/// beside the table, so it never scrolls away. The scrollable band's
/// min width (150 + 112 + 64 + 92 + gaps ≈ 446) forces horizontal
/// scrolling in a 340px drawer instead of crushing the text.
fn file_cells(
    name: gpui::AnyElement,
    owner: gpui::AnyElement,
    size: gpui::AnyElement,
    mtime: gpui::AnyElement,
) -> Vec<gpui::AnyElement> {
    vec![
        div()
            .flex_1()
            .min_w(px(150.0))
            .overflow_hidden()
            .whitespace_nowrap()
            .child(name)
            .into_any_element(),
        div()
            .w(px(112.0))
            .flex_shrink_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .child(owner)
            .into_any_element(),
        div()
            .w(px(64.0))
            .flex_shrink_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .flex()
            .items_center()
            .justify_end()
            .child(size)
            .into_any_element(),
        div()
            .w(px(92.0))
            .flex_shrink_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .child(mtime)
            .into_any_element(),
    ]
}

    /// File-table column header: the scrollable columns in an
    /// x-scroller (synced with the body in the tick loop) plus the
    /// fixed 操作 label above the ops rail. `show_owner` picks the
    /// 属主/权限 label (server) or 权限 (local).
    fn file_table_header(&self, p: AppTheme, show_owner: bool) -> gpui::AnyElement {
        let label = |t: &str| {
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_muted)
                .child(t.to_string())
        };
        div()
            .flex()
            .items_center()
            .h(px(24.0))
            .bg(p.bg_titlebar)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .id("file-table-header-scroll")
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.sftp.files_header_scroll)
                    .child(
                        div()
                            .min_w(px(446.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .children(Self::file_cells(
                                label("名称").into_any_element(),
                                label(if show_owner { "属主/权限" } else { "权限" })
                                    .into_any_element(),
                                label("大小").into_any_element(),
                                label("修改时间").into_any_element(),
                            )),
                    ),
            )
            .child(
                div()
                    .w(px(56.0))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(label("操作")),
            )
            .into_any_element()
    }

    /// File-table body: one vertical scroller whose child is a row of
    /// [horizontally scrollable columns | fixed ops rail]. The rail is
    /// a sibling of the x-viewport inside the same y-scroller, so it
    /// stays vertically aligned with its rows by construction — no
    /// scroll sync needed for y, only x (header, in the tick loop).
    fn file_table_body(
        &self,
        rows: Vec<gpui::AnyElement>,
        rail: Vec<gpui::AnyElement>,
    ) -> gpui::AnyElement {
        div()
            .id("file-table-body-scroll")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .w_full()
                    .child(
                        div()
                            .id("file-table-body-x-scroll")
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_x_scroll()
                            .track_scroll(&self.sftp.files_scroll)
                            .child(
                                div()
                                    .min_w(px(446.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .py_1p5()
                                    .children(rows),
                            ),
                    )
                    .child(
                        div()
                            .w(px(56.0))
                            .flex_shrink_0()
                            .py_1p5()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .children(rail),
                    ),
            )
            .into_any_element()
    }

    /// Server file browser (path bar + column header + listing).
    fn render_server_files(&self, p: AppTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        // The server area follows the active pane: with no SSH session
        // (welcome page or a local terminal pane) it shows an empty
        // state instead of the previous session's listing. The
        // 服务器/本地 tab bar above stays, so the local tab is one
        // click away. Path bar / mkdir / upload buttons go away with
        // the listing — there is no session to act on.
        if self.active_ssh_profile().is_none() {
            let (title, sub) = match self
                .tabs
                .get(self.active_tab)
                .and_then(|g| g.active_pane())
            {
                None => ("未连接任何会话", "打开一个会话后在这里管理文件"),
                Some(p) if p.profile.kind == SessionKind::LocalShell => {
                    ("当前为本地终端", "请先连接 SSH 主机")
                }
                Some(p) => match &p.conn_state {
                    ConnState::Reconnecting { .. } => (
                        "连接已断开，正在重新连接",
                        "重连成功后文件管理会自动恢复",
                    ),
                    ConnState::Disconnected { .. } => {
                        ("连接已断开", "点终端里的「重新连接」后再管理文件")
                    }
                    ConnState::Connecting => ("正在连接", "连接成功后在这里管理文件"),
                    ConnState::Closed => ("会话已退出", "重新打开会话后在这里管理文件"),
                    ConnState::Connected => ("当前为本地终端", "请先连接 SSH 主机"),
                },
            };
            return div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(icon("icons/terminal.svg", 28.0, p.text_muted))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(sub),
                )
                .into_any_element();
        }
        let path_active = self.active_input == Some(ActiveField::SftpPath);
        // Which server this drawer is showing (the file list below is the
        // remote side, not the local Mac).
        let server_label = match self.active_ssh_profile() {
            Some(prof) => match self.ip_mode {
                IpDisplayMode::Full => format!("{}@{}", prof.username, prof.host),
                IpDisplayMode::Masked => {
                    format!("{}@{}", prof.username, format_host(&prof.host, true))
                }
                IpDisplayMode::NameOnly => prof.name.clone(),
            },
            None => "未连接".to_string(),
        };
        let mkdir_busy = matches!(self.sftp.op_busy, Some(SftpOp::Mkdir));

        let path_bar = div()
            .px_2p5()
            .py_2()
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.5))
                    .child(
                        div()
                            .text_color(p.accent)
                            .font_weight(FontWeight::MEDIUM)
                            .child("服务器"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_color(p.text_muted)
                            .child(server_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("sftp-up")
                            .w(px(26.0))
                            .h(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cur = this.sftp.current_path.trim_end_matches('/');
                                if let Some((parent, _)) = cur.rsplit_once('/') {
                                    this.sftp.current_path = if parent.is_empty() {
                                        "/".to_string()
                                    } else {
                                        parent.to_string()
                                    };
                                } else {
                                    this.sftp.current_path = "..".to_string();
                                }
                                this.refresh_sftp();
                                cx.notify();
                            }))
                            .child(icon("icons/arrow-up.svg", 12.0, p.text_secondary)),
                    )
                    .child(
                        div()
                            .id("sftp-path-input")
                            .flex_1()
                            .h(px(26.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(px(6.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(if path_active {
                                p.accent
                            } else {
                                p.border_subtle
                            })
                            .cursor_text()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.active_input = Some(ActiveField::SftpPath);
                                    let char_len = this.sftp.current_path.chars().count();
                                    if ev.click_count >= 2 && char_len > 0 {
                                        this.input_selected_all = true;
                                        this.input_sel_range = Some((0, char_len));
                                        this.input_drag_field = None;
                                    } else {
                                        this.input_selected_all = false;
                                        this.input_sel_range = None;
                                        this.input_drag_field = Some(ActiveField::SftpPath);
                                        this.input_drag_start_x = f32::from(ev.position.x);
                                    }
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }),
                            )
                            .child(render_input_value(
                                &self.sftp.current_path,
                                "/",
                                path_active,
                                false,
                                self.cursor_blink_on,
                                p,
                                self.input_ime(ActiveField::SftpPath, cx),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("sftp-mkdir-btn")
                            .flex_1()
                            .h(px(24.0))
                            .px_2()
                            .rounded(px(5.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .text_size(px(11.0))
                            .text_color(p.text_secondary)
                            .when(mkdir_busy, |el| el.opacity(0.55))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.sftp.op_busy.is_some() {
                                    return;
                                }
                                this.sftp.new_folder_open = !this.sftp.new_folder_open;
                                this.sftp.upload_open = false;
                                if this.sftp.new_folder_open {
                                    this.active_input = Some(ActiveField::SftpNewFolder);
                                }
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .when(!mkdir_busy, |el| {
                                el.child(icon("icons/folder-plus.svg", 12.0, p.text_secondary))
                            })
                            .when(mkdir_busy, |el| {
                                el.child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(p.accent)
                                        .child(spinner_char(self.spinner_frame)),
                                )
                            })
                            .child(if mkdir_busy { "新建中…" } else { "新建目录" }),
                    )
                    .child(
                        div()
                            .id("sftp-upload-btn")
                            .flex_1()
                            .h(px(24.0))
                            .px_2()
                            .rounded(px(5.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .text_size(px(11.0))
                            .text_color(p.text_secondary)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.sftp.upload_open = !this.sftp.upload_open;
                                this.sftp.new_folder_open = false;
                                if this.sftp.upload_open {
                                    this.active_input = Some(ActiveField::SftpUploadLocal);
                                }
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(icon("icons/upload.svg", 12.0, p.text_secondary))
                            .child("上传文件"),
                    ),
            );

        let col_header = self.file_table_header(p, true);

        // New-folder / upload inputs sit above the table (not inside
        // the scrollable list), so they never shift the rows away from
        // the fixed ops rail.
        let mut inputs = div().flex().flex_col();
        if self.sftp.new_folder_open {
            let active = self.active_input == Some(ActiveField::SftpNewFolder);
            inputs = inputs.child(
                self.bind_input_mouse(
                    div()
                        .id("sftp-mkdir-input")
                        .mx_2()
                        .mt_1p5()
                        .h(px(26.0))
                        .px_2()
                        .rounded(px(6.0))
                        .bg(p.bg_base)
                        .border_1()
                        .border_color(p.accent)
                        .flex()
                        .items_center()
                        .cursor_text()
                        .text_size(px(11.5))
                        .child(render_input_value(
                            &self.sftp.new_folder_name,
                            "输入目录名后按 Enter...",
                            active,
                            false,
                            self.cursor_blink_on,
                            p,
                            self.input_ime(ActiveField::SftpNewFolder, cx),
                        )),
                    ActiveField::SftpNewFolder,
                    cx,
                ),
            );
        }
        if self.sftp.upload_open {
            let active = self.active_input == Some(ActiveField::SftpUploadLocal);
            inputs = inputs.child(
                self.bind_input_mouse(
                    div()
                        .id("sftp-upload-input")
                        .mx_2()
                        .mt_1p5()
                        .h(px(26.0))
                        .px_2()
                        .rounded(px(6.0))
                        .bg(p.bg_base)
                        .border_1()
                        .border_color(p.accent)
                        .flex()
                        .items_center()
                        .cursor_text()
                        .text_size(px(11.5))
                        .child(render_input_value(
                            &self.sftp.upload_local_path,
                            "本地路径 (如 ~/Downloads/a.txt) 按 Enter...",
                            active,
                            false,
                            self.cursor_blink_on,
                            p,
                            self.input_ime(ActiveField::SftpUploadLocal, cx),
                        )),
                    ActiveField::SftpUploadLocal,
                    cx,
                ),
            );
        }

        // Rows (scrollable columns) and rail cells (fixed ops) are
        // built in parallel so every row's buttons line up with it.
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let mut rail: Vec<gpui::AnyElement> = Vec::new();
        // While refreshing, keep the old entries visible and show a small
        // spinner row on top instead of blanking the list.
        if self.sftp.loading {
            rows.push(
                div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.5))
                    .text_color(p.text_muted)
                    .child(spinner_char(self.spinner_frame))
                    .child("正在加载远程目录...")
                    .into_any_element(),
            );
            rail.push(div().h(px(28.0)).into_any_element());
        }
        for (idx, entry) in self.sftp.entries.iter().enumerate() {
            let name = entry.name.clone();
            let is_dir = entry.is_dir;
            let size_str = if is_dir {
                "DIR".to_string()
            } else {
                human_size(entry.size)
            };
            // Join onto the directory these entries were listed
            // from, not the live current_path (see listed_path).
            let full_path = Self::remote_join(&self.sftp.listed_path, &name);
            let full_for_dl = full_path.clone();
            let full_for_rm = full_path.clone();
            let name_for_open = name.clone();
            let name_for_dl = name.clone();
            let name_for_rm = name.clone();
            let row_deleting =
                matches!(&self.sftp.op_busy, Some(SftpOp::Delete(p)) if p == &full_path);
            let perms = entry.perms.clone();
            let owner = entry.owner.clone();
            let is_root = owner == "root";
            let mtime = Self::format_remote_mtime(&entry.modified);
            rows.push(
                div()
                    .id(SharedString::from(format!("sftp-row-{idx}")))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .rounded(px(6.0))
                    .hover(|s| s.bg(p.bg_hover))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .when(is_dir, |el| el.cursor_pointer())
                    // The whole row navigates into a directory:
                    // the click used to live only on the file-name
                    // div, so the icon, DIR badge and row padding
                    // did nothing. Buttons in the rail are siblings
                    // of the row, not children, so they never trigger
                    // a navigation as well.
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.enter_remote_dir(&name_for_open);
                            cx.notify();
                        }
                    }))
                    .children(Self::file_cells(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.0))
                            .child(icon(
                                file_icon_for(&name, is_dir, remote_is_exec(&perms)),
                                13.5,
                                if is_dir { p.accent } else { p.text_muted },
                            ))
                            .child(
                                div()
                                    .id(SharedString::from(format!("sftp-name-{idx}")))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .truncate()
                                    .child(name),
                            )
                            .into_any_element(),
                        // Owner + perms, so a root-owned directory
                        // (e.g. /opt/easytier) reads as unwritable for
                        // the SSH user before anything is uploaded.
                        // Root owners get an amber owner so they stand
                        // out at a glance.
                        div()
                            .font_family("Menlo")
                            .text_size(px(10.0))
                            .text_color(if is_root {
                                c(0xea580cff)
                            } else {
                                p.text_muted
                            })
                            .child(format!("{owner} {perms}"))
                            .into_any_element(),
                        (if is_dir {
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(p.bg_elevated)
                                .font_family("Menlo")
                                .text_size(px(9.5))
                                .text_color(p.text_muted)
                                .child("DIR")
                        } else {
                            div()
                                .font_family("Menlo")
                                .text_size(px(10.5))
                                .text_color(p.text_muted)
                                .child(size_str)
                        })
                        .into_any_element(),
                        div()
                            .font_family("Menlo")
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(mtime)
                            .into_any_element(),
                    ))
                    .into_any_element(),
            );
            rail.push(
                div()
                    .h(px(28.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .when(!is_dir, |el| {
                        let full_for_edit = full_for_dl.clone();
                        el.child(
                            div()
                                .id(SharedString::from(format!("sftp-edit-{idx}")))
                                .p_1()
                                .rounded(px(4.0))
                                .hover(|s| s.bg(p.bg_elevated))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(profile) = this.active_ssh_profile() {
                                        let (tx, rx) = mpsc::channel();
                                        this.sftp.edit_rxs.push(rx);
                                        spawn_sftp_edit_remote(
                                            profile,
                                            full_for_edit.clone(),
                                            false,
                                            tx,
                                        );
                                        this.show_toast("正在拉取远程文件并用本地编辑器打开…".to_string());
                                        cx.notify();
                                    }
                                }))
                                .child(icon("icons/pencil.svg", 12.0, p.text_muted)),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("sftp-dl-{idx}")))
                                .p_1()
                                .rounded(px(4.0))
                                .hover(|s| s.bg(p.bg_elevated))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    // Do not let the click bubble
                                    // to the row's navigation.
                                    cx.stop_propagation();
                                    if let Some(profile) = this.active_ssh_profile() {
                                        match resolve_download_dir(&this.download_dir) {
                                            Some(dir) => {
                                                match download_dir_writable(&dir) {
                                                    Ok(()) => {
                                                        let local_path =
                                                            dir.join(&name_for_dl);
                                                        this.start_sftp_download(
                                                            profile,
                                                            full_for_dl.clone(),
                                                            local_path,
                                                        );
                                                    }
                                                    Err(e) => {
                                                        this.sftp.status_msg = Some(e.clone());
                                                        this.show_toast(e);
                                                    }
                                                }
                                            }
                                            // No directory configured:
                                            // ask where to save, every time.
                                            None => {
                                                let p = profile.clone();
                                                let r = full_for_dl.clone();
                                                let n = name_for_dl.clone();
                                                this.prompt_download_dir_then(p, r, n, cx);
                                            }
                                        }
                                        cx.notify();
                                    }
                                }))
                                .child(icon("icons/download.svg", 12.0, p.text_muted)),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("sftp-rm-{idx}")))
                            .p_1()
                            .rounded(px(4.0))
                            .hover(|s| s.bg(p.bg_elevated))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // Do not let the click bubble to the
                                // row's navigation.
                                cx.stop_propagation();
                                if this.sftp.op_busy.is_some() {
                                    return;
                                }
                                // Never delete straight away: open the
                                // confirmation modal first (rm / rm -rf
                                // on the server is irreversible).
                                this.sftp.confirm_delete = Some(PendingDelete {
                                    path: full_for_rm.clone(),
                                    name: name_for_rm.clone(),
                                    is_dir,
                                    pane_id: None,
                                });
                                cx.notify();
                            }))
                            .when(!row_deleting, |el| {
                                el.child(icon(
                                    "icons/trash-2.svg",
                                    12.0,
                                    p.text_muted,
                                ))
                            })
                            .when(row_deleting, |el| {
                                el.child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(p.accent)
                                        .child(spinner_char(self.spinner_frame)),
                                )
                            }),
                    )
                    .into_any_element(),
            );
        }
        if !self.sftp.loading && self.sftp.entries.is_empty() && self.sftp.status_msg.is_none()
        {
            rows.push(
                div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .text_color(p.text_muted)
                    .child("此目录为空")
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(path_bar)
            .child(inputs)
            .child(col_header)
            .child(self.file_table_body(rows, rail))
            .into_any_element()
    }
    /// Local file browser (path bar + listing).
    fn render_local_files(&self, p: AppTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let local_path_disp = shorten_home(&self.sftp.local.current_path.to_string_lossy());
        let local_header = div()
            .id("sftp-local-bar")
            .h(px(26.0))
            .px_3()
            .bg(p.bg_titlebar)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_muted)
                    .child("本地"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .font_family("Menlo")
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(local_path_disp),
            )
            .child(
                div()
                    .id("sftp-local-up")
                    .p_1()
                    .rounded(px(4.0))
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(parent) =
                            this.sftp.local.current_path.parent().map(|q| q.to_path_buf())
                        {
                            this.sftp.local.current_path = parent;
                            this.refresh_local();
                        }
                        cx.notify();
                    }))
                    .child(icon("icons/arrow-up.svg", 12.0, p.text_secondary)),
            )
            .child(
                div()
                    .id("sftp-local-downloads")
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(p.bg_elevated)
                    .text_size(px(10.5))
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(d) = resolve_download_dir(&this.download_dir)
                            .or_else(dirs::download_dir)
                        {
                            this.sftp.local.current_path = d;
                            this.refresh_local();
                        }
                        cx.notify();
                    }))
                    .child("下载"),
            );

        let col_header = self.file_table_header(p, false);

        // Same table as the server side (name / perms / size / mtime +
        // fixed ops rail); the owner column shows just the permission
        // string locally — the owner is always the Mac user.
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let mut rail: Vec<gpui::AnyElement> = Vec::new();
        for (idx, entry) in self.sftp.local.entries.iter().enumerate() {
            let name = entry.name.clone();
            let is_dir = entry.is_dir;
            let size_str = if is_dir {
                "DIR".to_string()
            } else {
                human_size(entry.size)
            };
            let full_local = self.sftp.local.current_path.join(&name);
            let name_for_open = name.clone();
            let name_for_up = name.clone();
            let name_for_drag = name.clone();
            let local_for_up = full_local.clone();
            let local_for_drag = full_local.clone();
            let perms = entry.perms.clone();
            let mtime = if entry.modified > 0 {
                format_time(entry.modified)
            } else {
                String::new()
            };
            rows.push(
                div()
                    .id(SharedString::from(format!("local-row-{idx}")))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .rounded(px(6.0))
                    .hover(|s| s.bg(p.bg_hover))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .when(is_dir, |el| el.cursor_pointer())
                    // Drag a local row onto a terminal pane or the
                    // server listing to upload it (same ghost style as
                    // the sidebar host drag).
                    .on_drag(
                        DragLocalFile {
                            path: local_for_drag,
                            name: name_for_drag,
                            is_dir,
                            is_light: p.is_light,
                        },
                        |info, _, _, cx| cx.new(|_| info.clone()),
                    )
                    // Whole-row click navigates into a local directory
                    // (used to be only the file-name div).
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            let next = this.sftp.local.current_path.join(&name_for_open);
                            this.sftp.local.current_path = next;
                            this.refresh_local();
                            cx.notify();
                        }
                    }))
                    .children(Self::file_cells(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.0))
                            .child(icon(
                                file_icon_for(&name, is_dir, entry.perms.contains('x')),
                                13.5,
                                if is_dir { p.accent } else { p.text_muted },
                            ))
                            .child(
                                div()
                                    .id(SharedString::from(format!("local-name-{idx}")))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .truncate()
                                    .child(name),
                            )
                            .into_any_element(),
                        div()
                            .font_family("Menlo")
                            .text_size(px(10.0))
                            .text_color(p.text_muted)
                            .child(perms)
                            .into_any_element(),
                        (if is_dir {
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(p.bg_elevated)
                                .font_family("Menlo")
                                .text_size(px(9.5))
                                .text_color(p.text_muted)
                                .child("DIR")
                        } else {
                            div()
                                .font_family("Menlo")
                                .text_size(px(10.5))
                                .text_color(p.text_muted)
                                .child(size_str)
                        })
                        .into_any_element(),
                        div()
                            .font_family("Menlo")
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(mtime)
                            .into_any_element(),
                    ))
                    .into_any_element(),
            );
            rail.push(
                div()
                    .h(px(28.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .child(
                        div()
                            .id(SharedString::from(format!("local-upload-{idx}")))
                            .p_1()
                            .rounded(px(4.0))
                            .hover(|s| s.bg(p.bg_elevated))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // Do not let the click bubble to the
                                // row's local navigation.
                                cx.stop_propagation();
                                let Some(profile) = this.active_ssh_profile() else {
                                    this.show_toast(format!(
                                        "{}，再上传",
                                        this.no_ssh_message()
                                    ));
                                    cx.notify();
                                    return;
                                };
                                let dest =
                                    Self::remote_join(&this.sftp.current_path, &name_for_up);
                                if is_dir {
                                    let mut files = Vec::new();
                                    collect_upload_files(&local_for_up, &dest, &mut files);
                                    let n = files.len();
                                    if n == 0 {
                                        this.show_toast(
                                            "没有可上传的文件（空文件夹不会上传）".to_string(),
                                        );
                                    } else {
                                        for (lp, rp) in files {
                                            this.start_sftp_upload(profile.clone(), lp, rp, false);
                                        }
                                        this.show_toast(format!(
                                            "已开始上传 {n} 个文件到 {}",
                                            Self::display_remote_dir(&this.sftp.current_path)
                                        ));
                                    }
                                } else {
                                    this.start_sftp_upload(
                                        profile,
                                        local_for_up.clone(),
                                        dest.clone(),
                                        false,
                                    );
                                }
                                cx.notify();
                            }))
                            .child(icon("icons/upload.svg", 12.0, p.text_muted)),
                    )
                    .into_any_element(),
            );
        }
        if self.sftp.local.entries.is_empty() {
            rows.push(
                div()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .text_color(p.text_muted)
                    .child("此目录为空")
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(local_header)
            .child(col_header)
            .child(self.file_table_body(rows, rail))
            .into_any_element()
    }

    /// File browser area: 服务器 / 本地 tabs (or a plain 服务器 label
    /// when local browsing is off) above the active listing. The
    /// listing is always shown — the old fold chevron on the right was
    /// redundant with the tabs and was removed in round 10.
    fn render_files_area(&self, p: AppTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let show_local = self.show_local_files;
        let file_tab = if show_local {
            self.sftp.file_tab
        } else {
            FileTab::Server
        };
        let mut tab_bar = div()
            .h(px(28.0))
            .flex()
            .items_center()
            .bg(p.bg_titlebar)
            .border_b_1()
            .border_color(p.border_subtle);
        if show_local {
            for (tab, label) in [(FileTab::Server, "服务器"), (FileTab::Local, "本地")] {
                let active = file_tab == tab;
                let id = if tab == FileTab::Server {
                    "files-tab-server"
                } else {
                    "files-tab-local"
                };
                tab_bar = tab_bar.child(
                    div()
                        .id(id)
                        .h_full()
                        .px_3()
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .when(active, |el| el.bg(p.bg_elevated))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sftp.file_tab = tab;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if active { p.accent } else { p.text_muted })
                                .child(label),
                        ),
                );
            }
        } else {
            tab_bar = tab_bar.child(
                div()
                    .px_3()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_muted)
                    .child("服务器"),
            );
        }
        let area = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(tab_bar)
            .child(if file_tab == FileTab::Server {
                self.render_server_files(p, cx)
            } else {
                self.render_local_files(p, cx)
            });
        area.into_any_element()
    }
    /// Transfer tabs (↑ 上传 / ↓ 下载). `fill` is for the
    /// bottom-docked panel, where the tabs stretch to fill their column
    /// instead of capping at 260px.
    fn render_transfer_tabs(
        &self,
        p: AppTheme,
        cx: &mut Context<Self>,
        fill: bool,
    ) -> gpui::AnyElement {
        // Transfer tabs (bottom): ↑ 上传 / ↓ 下载. There is no
        // separate "history" section any more: running transfers sit on
        // top of their direction's tab, finished records of the same
        // direction below them. Starting a transfer switches to its tab,
        // so a fresh download never lands in a section called "history".
        let active_tab = self.sftp.transfer_tab;
        let tabs_collapsed = self.sftp.collapsed.transfers;
        let running_uploads = self
            .sftp
            .transfers
            .iter()
            .filter(|t| {
                t.direction == TransferDirection::Upload
                    && matches!(t.state, TransferState::Running)
            })
            .count();
        let running_downloads = self
            .sftp
            .transfers
            .iter()
            .filter(|t| {
                t.direction == TransferDirection::Download
                    && matches!(t.state, TransferState::Running)
            })
            .count();
        let finished_uploads = self
            .sftp
            .history
            .iter()
            .filter(|r| r.direction == TransferDirection::Upload)
            .count();
        let finished_downloads = self
            .sftp
            .history
            .iter()
            .filter(|r| r.direction == TransferDirection::Download)
            .count();
        let upload_count = running_uploads + finished_uploads;
        let download_count = running_downloads + finished_downloads;
        // A tab's spinner only spins while at least one of its transfers
        // is actually flowing; when every running transfer is paused the
        // tab shows a static pause glyph instead (same freeze as the row).
        let upload_animating = self.sftp.transfers.iter().any(|t| {
            t.direction == TransferDirection::Upload
                && matches!(t.state, TransferState::Running)
                && !t.control.is_paused()
        });
        let download_animating = self.sftp.transfers.iter().any(|t| {
            t.direction == TransferDirection::Download
                && matches!(t.state, TransferState::Running)
                && !t.control.is_paused()
        });
        let tab_running = if active_tab == TransferDirection::Upload {
            running_uploads
        } else {
            running_downloads
        };

        let mut transfer_tabs = div()
            .id("transfer-tabs")
            .flex()
            .flex_col()
            .when(!fill, |el| el.border_t_1())
            .border_color(p.border_subtle)
            .when(fill, |el| el.flex_1().min_h(px(0.0)))
            .child(
                div()
                    .id("transfer-collapse-bar")
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .bg(p.bg_titlebar)
                    .border_b_1()
                    .border_color(p.border_subtle)
                    // Clicking the bar itself (blank area or the ＞
                    // chevron) folds/unfolds the whole transfer area;
                    // the tab labels stop propagation so they still
                    // just switch tabs.
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sftp.collapsed.transfers = !this.sftp.collapsed.transfers;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .id("transfer-tab-upload")
                            .h_full()
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .when(active_tab == TransferDirection::Upload, |el| {
                                el.bg(p.bg_elevated)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                // Tab label switches tabs; do not let the
                                // click reach the bar's fold toggle.
                                cx.stop_propagation();
                                this.sftp.transfer_tab = TransferDirection::Upload;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if active_tab == TransferDirection::Upload {
                                        p.accent
                                    } else {
                                        p.text_muted
                                    })
                                    .child(format!("↑ 上传（{upload_count}）")),
                            )
                            .when(running_uploads > 0, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.accent)
                                        .child(if upload_animating {
                                            spinner_char(self.spinner_frame)
                                        } else {
                                            "❚❚"
                                        }),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("transfer-tab-download")
                            .h_full()
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .when(active_tab == TransferDirection::Download, |el| {
                                el.bg(p.bg_elevated)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                // Tab label switches tabs; do not let the
                                // click reach the bar's fold toggle.
                                cx.stop_propagation();
                                this.sftp.transfer_tab = TransferDirection::Download;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if active_tab == TransferDirection::Download {
                                        p.accent
                                    } else {
                                        p.text_muted
                                    })
                                    .child(format!("↓ 下载（{download_count}）")),
                            )
                            .when(running_downloads > 0, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.accent)
                                        .child(if download_animating {
                                            spinner_char(self.spinner_frame)
                                        } else {
                                            "❚❚"
                                        }),
                                )
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("transfer-tabs-toggle")
                            .px_2()
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(
                                svg()
                                    // No rotate on Svg in GPUI 0.3:
                                    // swap the icon like the sidebar
                                    // chevrons do (down = open, right =
                                    // folded).
                                    .path(if tabs_collapsed {
                                        "icons/chevron-right.svg"
                                    } else {
                                        "icons/chevron-down.svg"
                                    })
                                    .size(px(12.0))
                                    .text_color(p.text_muted),
                            ),
                    ),
            );
        if !tabs_collapsed {
            let mut tab_body = div()
                .id("transfer-tab-body")
                .flex()
                .flex_col()
                .overflow_y_scroll();
            if fill {
                tab_body = tab_body.flex_1().min_h(px(0.0));
            } else {
                tab_body = tab_body.max_h(px(260.0));
            }
            for t in &self.sftp.transfers {
                if t.direction != active_tab {
                    continue;
                }
                let id = t.id;
                let paused = t.control.is_paused();
                let running = matches!(t.state, TransferState::Running);
                let frac = match t.total {
                    Some(tot) if tot > 0 => {
                        (t.transferred as f32 / tot as f32).clamp(0.0, 1.0)
                    }
                    _ => 0.0,
                };
                let arrow = match t.direction {
                    TransferDirection::Download => "↓",
                    TransferDirection::Upload => "↑",
                };
                let row = div()
                    .px_3()
                    .py_2p5()
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(p.text_primary)
                                    .child(format!("{arrow} {}", t.name)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .when(running, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "transfer-pause-{id}"
                                                )))
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(5.0))
                                                .bg(p.bg_elevated)
                                                .border_1()
                                                .border_color(p.border_subtle)
                                                .text_size(px(10.5))
                                                .text_color(if paused {
                                                    p.accent
                                                } else {
                                                    p.text_secondary
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(it) = this
                                                        .sftp
                                                        .transfers
                                                        .iter()
                                                        .find(|x| x.id == id)
                                                    {
                                                        if it.control.is_paused() {
                                                            it.control.resume();
                                                        } else {
                                                            it.control.pause();
                                                        }
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(if paused { "继续" } else { "暂停" }),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "transfer-cancel-{id}"
                                                )))
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(5.0))
                                                .bg(p.bg_elevated)
                                                .border_1()
                                                .border_color(p.border_subtle)
                                                .text_size(px(10.5))
                                                .text_color(p.text_secondary)
                                                .cursor_pointer()
                                                .hover(|s| s.text_color(c(0xef4444ff)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(it) = this
                                                        .sftp
                                                        .transfers
                                                        .iter()
                                                        .find(|x| x.id == id)
                                                    {
                                                        it.control.cancel();
                                                    }
                                                    cx.notify();
                                                }))
                                                .child("取消"),
                                        )
                                    })
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(5.0))
                                    .rounded_full()
                                    .bg(p.bg_elevated)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .rounded_full()
                                            // State reads at a glance:
                                            // accent = flowing, amber =
                                            // paused (static), red = failed.
                                            .bg(if matches!(t.state, TransferState::Failed) {
                                                c(0xef4444ff)
                                            } else if paused {
                                                c(0xf59e0bff)
                                            } else {
                                                p.accent
                                            })
                                            .w(gpui::relative(frac)),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(10.0))
                                    .text_color(p.text_muted)
                                    .child(match t.total {
                                        Some(tot) if tot > 0 => {
                                            format!("{:.0}%", frac * 100.0)
                                        }
                                        _ => "…".to_string(),
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .truncate()
                            .child(transfer_path_line(
                                t.direction,
                                &t.local_path,
                                &t.remote_path,
                            )),
                    )
                    .child(
                        if matches!(t.state, TransferState::Failed) {
                            // Failed: the full error in a tinted box that
                            // wraps — the old single truncated line hid
                            // the reason behind an ellipsis.
                            div()
                                .px_2()
                                .py_1p5()
                                .rounded(px(6.0))
                                .bg(c(0xef444414))
                                .border_1()
                                .border_color(c(0xef444433))
                                .text_size(px(10.5))
                                .text_color(c(0xef4444ff))
                                .child(transfer_status_line(t))
                                .into_any_element()
                        } else {
                            div()
                                .text_size(px(10.5))
                                .text_color(if paused {
                                    c(0xf59e0bff)
                                } else {
                                    p.text_muted
                                })
                                .truncate()
                                .child(transfer_status_line(t))
                                .into_any_element()
                        },
                    );
                tab_body = tab_body.child(row);
            }
            // Finished records of the active tab, newest first, with a
            // per-tab 清空 that only clears this direction.
            let finished: Vec<&TransferRecord> = self
                .sftp
                .history
                .iter()
                .filter(|r| r.direction == active_tab)
                .collect();
            if tab_running == 0 && finished.is_empty() {
                tab_body = tab_body.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(if active_tab == TransferDirection::Upload {
                            "暂无上传记录，上传文件后会出现在这里"
                        } else {
                            "暂无下载记录，下载文件后会出现在这里"
                        }),
                );
            }
            if !finished.is_empty() {
                let clear_id: &'static str = if active_tab == TransferDirection::Upload {
                    "transfer-clear-upload"
                } else {
                    "transfer-clear-download"
                };
                for r in finished {
                    tab_body = tab_body.child(history_row(p, &mut *cx, r));
                }
                tab_body = tab_body.child(
                    div()
                        .px_3()
                        .py_1()
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .id(clear_id)
                                .px_1p5()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .hover(|s| s.bg(p.bg_hover))
                                .text_size(px(10.5))
                                .text_color(p.text_muted)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.sftp
                                        .history
                                        .retain(|x| x.direction != active_tab);
                                    let _ = save_transfer_history(&this.sftp.history);
                                    cx.notify();
                                }))
                                .child("清空记录"),
                        ),
                );
            }
            transfer_tabs = transfer_tabs.child(tab_body);
        }

        // Local file browser: Mac files next to the server list, so both
        // sides are visible at once. Click a file's upload button to send
        // it to the current server directory; click a folder to enter it.
        transfer_tabs.into_any_element()
    }
    fn render_drawer_footer(&self, p: AppTheme) -> gpui::AnyElement {
        let footer = div()
            .h(px(24.0))
            .px_3()
            .border_t_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .text_size(px(11.0))
            .text_color(p.text_muted)
            .truncate()
            .child(
                self.sftp
                    .status_msg
                    .clone()
                    .unwrap_or_else(|| {
                        format!(
                            "共 {} 项 · 下载保存至 {}",
                            self.sftp.entries.len(),
                            download_dir_display(&self.download_dir)
                        )
                    }),
            );

        footer.into_any_element()
    }
    /// ⋮ menu in the drawer header: drawer position + show-local
    /// shortcuts (the same preferences as the settings modal). Rendered
    /// as an overlay; empty when closed.
    fn render_drawer_menu(&self, p: AppTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.sftp.menu_open {
            return div().into_any_element();
        }
        let pos = self.drawer_position;
        let show_local = self.show_local_files;
        let check = |active: bool| -> gpui::AnyElement {
            if active {
                div()
                    .child(icon("icons/check.svg", 13.0, p.accent))
                    .into_any_element()
            } else {
                div().w(px(13.0)).into_any_element()
            }
        };
        swallow_mouse_events(
            div().id("sftp-menu-layer").absolute().inset_0(),
        )
        .child(
                div()
                    .id("sftp-menu-backdrop")
                    .absolute()
                    .inset_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sftp.menu_open = false;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .absolute()
                    .top(px(40.0))
                    .right(px(8.0))
                    .w(px(220.0))
                    .rounded(px(8.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_md()
                    .py_1()
                    .child(
                        div()
                            .px_3()
                            .pt_1()
                            .pb(px(2.0))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_muted)
                            .child("文件管理位置"),
                    )
                    .child(
                        div()
                            .id("sftp-menu-pos-right")
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drawer_position = DrawerPosition::Right;
                                this.save_prefs();
                                this.sftp.menu_open = false;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(icon("icons/columns-2.svg", 13.0, p.text_muted))
                                    .child("右侧"),
                            )
                            .child(check(pos == DrawerPosition::Right)),
                    )
                    .child(
                        div()
                            .id("sftp-menu-pos-bottom")
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drawer_position = DrawerPosition::Bottom;
                                this.save_prefs();
                                this.sftp.menu_open = false;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(icon("icons/rows-2.svg", 13.0, p.text_muted))
                                    .child("下方"),
                            )
                            .child(check(pos == DrawerPosition::Bottom)),
                    )
                    .child(div().h(px(1.0)).my_1().bg(p.border_subtle))
                    .child(
                        div()
                            .id("sftp-menu-show-local")
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_local_files = !this.show_local_files;
                                if !this.show_local_files {
                                    this.sftp.file_tab = FileTab::Server;
                                }
                                this.save_prefs();
                                this.sftp.menu_open = false;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(icon("icons/hard-drive.svg", 13.0, p.text_muted))
                                    .child("显示本地文件"),
                            )
                            .child(check(show_local)),
                    ),
            )
            .into_any_element()
    }
    /// SFTP drawer docked on the right: header, file tabs (服务器 /
    /// 本地), transfer tabs, footer.
    /// Cursor-tracking Spacetime Portal / Vortex overlay shared by the SFTP
    /// right drawer, SFTP bottom panel, and every terminal pane.
    fn render_drop_overlay(
        &self,
        _anim_id: &'static str,
        drop_dir: String,
        cursor_local: Option<Point<Pixels>>,
        burst_progress: Option<f32>,
        p: AppTheme,
    ) -> gpui::AnyElement {
        let time_secs = self.blink_epoch.elapsed().as_secs_f32();
        let portal = PortalVortexElement {
            cursor_local,
            time_secs,
            burst_progress,
            is_light: p.is_light,
        };

        // Minimalist native-matching destination pill positioned cleanly below
        // the Finder filename badge so it never overlaps the dragged file icon.
        let label_pill = if burst_progress.is_none() {
            let pill = div()
                .px_3()
                .py_1()
                .rounded_full()
                .bg(p.bg_surface)
                .border_1()
                .border_color(p.border_subtle)
                .shadow_md()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(p.accent),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .whitespace_nowrap()
                        .child("释放上传至"),
                )
                .child(
                    div()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(p.bg_elevated)
                        .font_family("Menlo")
                        .text_size(px(10.5))
                        .text_color(p.text_secondary)
                        .whitespace_nowrap()
                        .child(drop_dir),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.text_muted)
                        .whitespace_nowrap()
                        .child("· 移出取消"),
                );
            Some(match cursor_local {
                Some(pt) => {
                    let y = f32::from(pt.y);
                    let x = f32::from(pt.x);
                    div()
                        .absolute()
                        .left(px((x - 78.0).max(12.0)))
                        .top(px(y + 88.0))
                        .child(pill)
                        .into_any_element()
                }
                None => div()
                    .absolute()
                    .inset_0()
                    .pt(px(156.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(pill)
                    .into_any_element(),
            })
        } else {
            None
        };

        div()
            .absolute()
            .inset_0()
            .overflow_hidden()
            .child(portal)
            .when_some(label_pill, |el, pill| el.child(pill))
            .into_any_element()
    }

    fn render_sftp_drawer(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        // No SSH session, no drop target: the overlay ("释放以上传到 …")
        // would promise an upload that handle_dropped_paths refuses
        // with a toast. Gate it on the active pane's session.
        let drop_active =
            self.active_ssh_profile().is_some() && self.drop_hover == Some(DropTarget::Sftp);
        let sftp_burst = self
            .portal_burst
            .as_ref()
            .filter(|(t, _, _)| *t == DropTarget::Sftp)
            .map(|(_, pos, at)| (*pos, (at.elapsed().as_secs_f32() / 0.42).min(1.0)));
        let drop_dir = Self::display_remote_dir(&self.sftp.current_path);
        let inner = div()
            .id("sftp-drawer")
            .relative()
            .w(px(DRAWER_WIDTH))
            .h_full()
            .bg(p.bg_sidebar)
            .border_l_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        if this.drop_hover == Some(DropTarget::Sftp) {
                            this.drop_hover = None;
                            this.drop_cursor_pos = None;
                            cx.notify();
                        }
                        return;
                    }
                    let local = point(
                        event.event.position.x - event.bounds.origin.x,
                        event.event.position.y - event.bounds.origin.y,
                    );
                    this.drop_hover = Some(DropTarget::Sftp);
                    this.drop_cursor_pos = Some(local);
                    cx.notify();
                    cx.stop_propagation();
                },
            ))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let pos = this.drop_cursor_pos.take();
                this.drop_hover = None;
                this.portal_burst = Some((DropTarget::Sftp, pos, Instant::now()));
                this.handle_dropped_paths(paths.paths().to_vec());
                cx.notify();
            }))
            // Internal drag from the local file list onto the server
            // area: same portal vortex as a Finder drop.
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<DragLocalFile>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        if this.drop_hover == Some(DropTarget::Sftp) {
                            this.drop_hover = None;
                            this.drop_cursor_pos = None;
                            cx.notify();
                        }
                        return;
                    }
                    let local = point(
                        event.event.position.x - event.bounds.origin.x,
                        event.event.position.y - event.bounds.origin.y,
                    );
                    this.drop_hover = Some(DropTarget::Sftp);
                    this.drop_cursor_pos = Some(local);
                    cx.notify();
                    cx.stop_propagation();
                },
            ))
            .on_drop(cx.listener(|this, drag: &DragLocalFile, _, cx| {
                let pos = this.drop_cursor_pos.take();
                this.drop_hover = None;
                this.portal_burst = Some((DropTarget::Sftp, pos, Instant::now()));
                this.handle_dropped_paths(vec![drag.path.clone()]);
                cx.notify();
            }))
            .child(self.render_drawer_header(p, cx))
            .child(self.render_files_area(p, cx))
            .child(self.render_transfer_tabs(p, cx, false))
            .child(self.render_drawer_footer(p))
            .child(self.render_drawer_menu(p, cx))
            .when(drop_active || sftp_burst.is_some(), |el| {
                let (pos, burst) = if drop_active {
                    (self.drop_cursor_pos, None)
                } else {
                    let (bp, prog) = sftp_burst.unwrap();
                    (bp, Some(prog))
                };
                el.child(self.render_drop_overlay("sftp-drop-anim", drop_dir, pos, burst, p))
            });
        // Always mounted: the width spring animates 340 <-> 0 instead
        // of the drawer popping in/out of the layout.
        let open = self.sftp.open && self.drawer_position == DrawerPosition::Right;
        div()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .child(inner)
            .with_spring(
                "sftp-drawer-width",
                SpringAnimation::new(SLIDE_SPRING).to(if open { DRAWER_WIDTH } else { 0.0 }),
                |el, width: f32| el.w(px(width)),
            )
    }

    /// SFTP panel docked at the bottom: the same header on top, then the
    /// file browser and the transfer tabs side by side.
    fn render_sftp_bottom_panel(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        // No SSH session, no drop target: the overlay ("释放以上传到 …")
        // would promise an upload that handle_dropped_paths refuses
        // with a toast. Gate it on the active pane's session.
        let drop_active =
            self.active_ssh_profile().is_some() && self.drop_hover == Some(DropTarget::Sftp);
        let sftp_burst = self
            .portal_burst
            .as_ref()
            .filter(|(t, _, _)| *t == DropTarget::Sftp)
            .map(|(_, pos, at)| (*pos, (at.elapsed().as_secs_f32() / 0.42).min(1.0)));
        let drop_dir = Self::display_remote_dir(&self.sftp.current_path);
        let inner = div()
            .id("sftp-bottom-panel")
            .relative()
            .w_full()
            .h(px(BOTTOM_PANEL_HEIGHT))
            .bg(p.bg_sidebar)
            .border_t_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        if this.drop_hover == Some(DropTarget::Sftp) {
                            this.drop_hover = None;
                            this.drop_cursor_pos = None;
                            cx.notify();
                        }
                        return;
                    }
                    let local = point(
                        event.event.position.x - event.bounds.origin.x,
                        event.event.position.y - event.bounds.origin.y,
                    );
                    this.drop_hover = Some(DropTarget::Sftp);
                    this.drop_cursor_pos = Some(local);
                    cx.notify();
                    cx.stop_propagation();
                },
            ))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let pos = this.drop_cursor_pos.take();
                this.drop_hover = None;
                this.portal_burst = Some((DropTarget::Sftp, pos, Instant::now()));
                this.handle_dropped_paths(paths.paths().to_vec());
                cx.notify();
            }))
            // Internal drag from the local file list onto the server
            // area: same portal vortex as a Finder drop.
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<DragLocalFile>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        if this.drop_hover == Some(DropTarget::Sftp) {
                            this.drop_hover = None;
                            this.drop_cursor_pos = None;
                            cx.notify();
                        }
                        return;
                    }
                    let local = point(
                        event.event.position.x - event.bounds.origin.x,
                        event.event.position.y - event.bounds.origin.y,
                    );
                    this.drop_hover = Some(DropTarget::Sftp);
                    this.drop_cursor_pos = Some(local);
                    cx.notify();
                    cx.stop_propagation();
                },
            ))
            .on_drop(cx.listener(|this, drag: &DragLocalFile, _, cx| {
                let pos = this.drop_cursor_pos.take();
                this.drop_hover = None;
                this.portal_burst = Some((DropTarget::Sftp, pos, Instant::now()));
                this.handle_dropped_paths(vec![drag.path.clone()]);
                cx.notify();
            }))
            .child(self.render_drawer_header(p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(self.render_files_area(p, cx))
                            .child(self.render_drawer_footer(p)),
                    )
                    .child(
                        div()
                            .w(px(360.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .border_l_1()
                            .border_color(p.border_subtle)
                            .overflow_hidden()
                            .child(self.render_transfer_tabs(p, cx, true)),
                    ),
            )
            .child(self.render_drawer_menu(p, cx))
            .when(drop_active || sftp_burst.is_some(), |el| {
                let (pos, burst) = if drop_active {
                    (self.drop_cursor_pos, None)
                } else {
                    let (bp, prog) = sftp_burst.unwrap();
                    (bp, Some(prog))
                };
                el.child(self.render_drop_overlay("sftp-drop-anim", drop_dir, pos, burst, p))
            });
        // Always mounted: the height spring animates 300 <-> 0 instead
        // of the panel popping in/out of the layout.
        let open = self.sftp.open && self.drawer_position == DrawerPosition::Bottom;
        div()
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .child(inner)
            .with_spring(
                "sftp-bottom-height",
                SpringAnimation::new(SLIDE_SPRING)
                    .to(if open { BOTTOM_PANEL_HEIGHT } else { 0.0 }),
                |el, height: f32| el.h(px(height)),
            )
    }

    /// Delete confirmation modal: name + full remote path, an explicit
    /// recursive-delete warning for directories, and 取消 as the default
    /// (Esc / Enter both cancel; only the 删除 button deletes).
    fn render_delete_confirm(
        &self,
        p: AppTheme,
        pending: &PendingDelete,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path = pending.path.clone();
        let name = pending.name.clone();
        let is_dir = pending.is_dir;
        swallow_mouse_events(
            div().id("delete-confirm-backdrop")
            .absolute()
            .size_full()
            .bg(c(0x00000066))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.sftp.confirm_delete = None;
                cx.notify();
            })),
        )
        .child(
            swallow_mouse_events(
                div().id("delete-confirm-dialog")
                    .w(px(360.0))
                    .rounded(px(10.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("确认删除"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(format!("确定要删除“{name}”吗？")),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.0))
                                    .text_color(p.text_muted)
                                    .child(display_remote_path(&path)),
                            )
                            .when(is_dir, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(c(0xef4444ff))
                                        .child("将递归删除整个目录及其内容，此操作无法撤销。"),
                                )
                            })
                            .when(!is_dir, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.text_muted)
                                        .child("此操作无法撤销。"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("delete-confirm-cancel")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_size(px(12.0))
                                    .text_color(p.on_accent)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sftp.confirm_delete = None;
                                        cx.notify();
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                div()
                                    .id("delete-confirm-ok")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(c(0xef4444ff))
                                    .text_size(px(12.0))
                                    .text_color(c(0xffffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let del_pane_id = this
                                            .sftp
                                            .confirm_delete
                                            .as_ref()
                                            .and_then(|d| d.pane_id.clone());
                                        let profile = del_pane_id
                                            .as_deref()
                                            .and_then(|pid| {
                                                this.tabs
                                                    .iter()
                                                    .enumerate()
                                                    .find_map(|(ti, _)| this.pane_ssh_profile(ti, pid))
                                            })
                                            .or_else(|| this.active_ssh_profile());
                                        let Some(profile) = profile else {
                                            this.sftp.confirm_delete = None;
                                            cx.notify();
                                            return;
                                        };
                                        let (tx, rx) = mpsc::channel();
                                        this.sftp.op_rx = Some(rx);
                                        this.sftp.op_busy =
                                            Some(SftpOp::Delete(path.clone()));
                                        spawn_sftp_remove(profile, path.clone(), is_dir, tx);
                                        this.sftp.confirm_delete = None;
                                        cx.notify();
                                    }))
                                    .child("删除"),
                            ),
                    ),
            ))
    }

    /// Sidebar host / folder delete confirmation modal. Same overlay
    /// pattern as the SFTP delete confirmation: backdrop click / Esc /
    /// Enter cancel (取消 is the default); only the red 删除 button
    /// deletes. The copy names the host + address (or the folder +
    /// how many hosts it holds) and states that running sessions keep
    /// running until the user closes them — a delete only removes the
    /// saved configuration, it never kills a live session.
    fn render_host_delete_confirm(
        &self,
        p: AppTheme,
        pending: &PendingHostDelete,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title_line, detail_line, running, danger_line) = match pending {
            PendingHostDelete::Host {
                name, addr, running, ..
            } => (
                format!("确定要删除主机“{name}”吗？"),
                addr.clone(),
                *running,
                "删除后该主机的已保存配置将被清除，此操作无法撤销。".to_string(),
            ),
            PendingHostDelete::Folder {
                name,
                host_count,
                running,
            } => (
                format!("确定要删除文件夹“{name}”吗？"),
                if *host_count == 0 {
                    "该文件夹为空".to_string()
                } else {
                    format!("内含 {host_count} 台主机")
                },
                *running,
                if *host_count == 0 {
                    "仅删除文件夹本身，此操作无法撤销。".to_string()
                } else {
                    "文件夹及其全部主机配置将被删除，此操作无法撤销。".to_string()
                },
            ),
        };
        let running_line = if running == 0 {
            None
        } else {
            Some(format!(
                "其中 {running} 个会话正在运行；删除后将同步关闭对应的标签页、分屏及右侧 SFTP / 监控窗口。"
            ))
        };
        let pending = pending.clone();
        swallow_mouse_events(
            div().id("host-delete-confirm-backdrop")
            .absolute()
            .size_full()
            .bg(c(0x00000066))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirm_delete_host = None;
                cx.notify();
            })),
        )
        .child(
            swallow_mouse_events(
                div().id("host-delete-confirm-dialog")
                    .w(px(360.0))
                    .rounded(px(10.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("确认删除"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(title_line),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.0))
                                    .text_color(p.text_muted)
                                    .child(detail_line),
                            )
                            .when(running_line.is_some(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(c(0xef4444ff))
                                        .child(running_line.clone().unwrap_or_default()),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_muted)
                                    .child(danger_line),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("host-delete-confirm-cancel")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_size(px(12.0))
                                    .text_color(p.on_accent)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_delete_host = None;
                                        cx.notify();
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                div()
                                    .id("host-delete-confirm-ok")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(c(0xef4444ff))
                                    .text_size(px(12.0))
                                    .text_color(c(0xffffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        match &pending {
                                            PendingHostDelete::Host { id, name, .. } => {
                                                this.delete_profile(id);
                                                this.show_toast(format!(
                                                    "已删除主机 {name}"
                                                ));
                                            }
                                            PendingHostDelete::Folder { name, .. } => {
                                                this.delete_group(name);
                                                this.show_toast(format!(
                                                    "已删除文件夹 {name}"
                                                ));
                                            }
                                        }
                                        this.confirm_delete_host = None;
                                        cx.notify();
                                    }))
                                    .child("删除"),
                            ),
                    ),
            ))
    }

    /// "恢复默认设置" two-step confirmation (same overlay pattern as the
    /// delete confirmation: backdrop click / Esc cancel; only the red
    /// button resets). Resetting is destructive — theme, font, cursor,
    /// IP display, drawer position, local-files toggle and the download
    /// directory all go back to defaults — so it must never happen on a
    /// single stray click.
    /// Render cumulative GitHub Releases changelog (newest-first) with clean
    /// Markdown-lite formatting (headings, bullet points, version badges, dates).
    #[allow(dead_code)]
    fn render_release_history_list(
        &self,
        scroll_id: &'static str,
        max_h: f32,
        p: AppTheme,
    ) -> gpui::AnyElement {
        let strip_md = |s: &str| -> String {
            s.replace("**", "").replace('`', "")
        };

        if self.update_releases.is_empty() {
            let empty_msg = if matches!(self.update_state, UpdateUiState::Checking) {
                "正在拉取版本更新记录…"
            } else {
                "暂无版本记录，点击检查更新以获取历史版本说明。"
            };
            return div()
                .w_full()
                .py(px(14.0))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(p.bg_base)
                .border_1()
                .border_color(p.border_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child(empty_msg)
                .into_any_element();
        }

        let mut list = div()
            .id(scroll_id)
            .w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.0));

        for rel in &self.update_releases {
            let is_current = rel.version == CURRENT_VERSION;
            let is_newer_ver = update::is_newer(&rel.version, CURRENT_VERSION);

            let mut notes_col = div().flex().flex_col().gap(px(4.0));
            let trimmed_body = rel.notes.trim();
            if trimmed_body.is_empty() {
                notes_col = notes_col.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.text_muted)
                        .child("常规功能优化与稳定性改进。"),
                );
            } else {
                for raw_line in trimmed_body.lines() {
                    let line = raw_line.trim();
                    if line.is_empty() || line == "---" || line == "***" || line.starts_with("```") {
                        continue;
                    }
                    if let Some(h) = line
                        .strip_prefix("### ")
                        .or_else(|| line.strip_prefix("## "))
                        .or_else(|| line.strip_prefix("# "))
                    {
                        notes_col = notes_col.child(
                            div()
                                .pt(px(3.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_primary)
                                .child(strip_md(h)),
                        );
                    } else if let Some(item) = line
                        .strip_prefix("- ")
                        .or_else(|| line.strip_prefix("* "))
                    {
                        notes_col = notes_col.child(
                            div()
                                .pl(px(4.0))
                                .flex()
                                .items_start()
                                .gap(px(6.0))
                                .text_size(px(11.5))
                                .text_color(p.text_secondary)
                                .child(div().text_color(p.text_muted).child("•"))
                                .child(div().flex_1().min_w_0().child(strip_md(item))),
                        );
                    } else {
                        notes_col = notes_col.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.text_secondary)
                                .child(strip_md(line)),
                        );
                    }
                }
            }

            let card = div()
                .w_full()
                .p(px(11.0))
                .rounded(px(8.0))
                .bg(p.bg_base)
                .border_1()
                .border_color(if is_newer_ver {
                    p.accent_border
                } else {
                    p.border_subtle
                })
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .font_family("Menlo")
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_primary)
                                        .child(format!("v{}", rel.version)),
                                )
                                .when(is_current, |el| {
                                    el.child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded_full()
                                            .bg(c(0x16a34a1a))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c(0x16a34aff))
                                            .child("当前版本"),
                                    )
                                })
                                .when(is_newer_ver, |el| {
                                    el.child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded_full()
                                            .bg(p.accent_soft)
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.accent)
                                            .child("新版本"),
                                    )
                                }),
                        )
                        .when(!rel.published_at.is_empty(), |el| {
                            el.child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child(rel.published_at.clone()),
                            )
                        }),
                )
                .child(notes_col);

            list = list.child(card);
        }

        list.into_any_element()
    }

    /// Turn ONLY the specified pane into native macOS Finder file mode
    /// (works for both SSH panes and Local Terminal panes without touching
    /// any sibling panes!).
    fn enter_pane_finder(&mut self, tab_idx: usize, pane_id: &str) {
        let Some(pane) = self
            .tabs
            .get(tab_idx)
            .and_then(|g| g.root.find(pane_id))
        else {
            return;
        };
        let is_local = pane.profile.kind != SessionKind::Ssh;
        let cwd_opt = pane.prompt_cwd();
        if is_local {
            let start_dir = cwd_opt
                .as_deref()
                .map(|c| {
                    if let Some(rest) = c.strip_prefix("~/") {
                        dirs::home_dir()
                            .unwrap_or_else(|| PathBuf::from("."))
                            .join(rest)
                    } else if c == "~" {
                        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                    } else {
                        PathBuf::from(c)
                    }
                })
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| {
                    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                });
            let entries = local_entries_as_remote(&start_dir);
            let path_str = start_dir.to_string_lossy().into_owned();
            self.pane_finders.insert(
                pane_id.to_string(),
                PaneFinderState {
                    is_local: true,
                    path: path_str.clone(),
                    listed_path: path_str,
                    entries,
                    loading: false,
                    rx: None,
                    view_mode: FinderViewMode::Grid,
                    selected_name: None,
                },
            );
        } else {
            let mut prof = pane.profile.clone();
            if let Some(pwd) = &pane.learned_password {
                prof.password = Some(pwd.clone());
            }
            let start_path = cwd_opt
                .as_deref()
                .map(|c| normalize_remote_path(c, self.sftp.remote_home.as_deref()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "~".to_string());
            let (tx, rx) = mpsc::channel();
            spawn_sftp_list(prof, start_path.clone(), tx);
            self.pane_finders.insert(
                pane_id.to_string(),
                PaneFinderState {
                    is_local: false,
                    path: start_path.clone(),
                    listed_path: start_path,
                    entries: Vec::new(),
                    loading: true,
                    rx: Some(rx),
                    view_mode: FinderViewMode::Grid,
                    selected_name: None,
                },
            );
        }
    }

    /// Refresh every open per-pane Finder (both local and remote) across all tabs
    /// so transfers, deletes, mkdirs, and auto-uploads immediately reflect in the UI.
    fn refresh_all_pane_finders(&mut self) {
        let pane_ids: Vec<String> = self.pane_finders.keys().cloned().collect();
        for pid in pane_ids {
            if let Some(tab_idx) = self.tabs.iter().position(|g| g.root.find(&pid).is_some()) {
                self.refresh_pane_finder(tab_idx, &pid);
            }
        }
    }

    fn refresh_pane_finder(&mut self, tab_idx: usize, pane_id: &str) {
        let Some((is_local, path)) = self
            .pane_finders
            .get(pane_id)
            .map(|st| (st.is_local, st.path.clone()))
        else {
            return;
        };
        if is_local {
            let pb = PathBuf::from(&path);
            let entries = local_entries_as_remote(&pb);
            if let Some(st) = self.pane_finders.get_mut(pane_id) {
                st.entries = entries;
                st.listed_path = path;
                st.loading = false;
            }
        } else if let Some(pane) = self.tabs.get(tab_idx).and_then(|g| g.root.find(pane_id)) {
            let mut prof = pane.profile.clone();
            if let Some(pwd) = &pane.learned_password {
                prof.password = Some(pwd.clone());
            }
            let (tx, rx) = mpsc::channel();
            spawn_sftp_list(prof, path, tx);
            if let Some(st) = self.pane_finders.get_mut(pane_id) {
                st.loading = true;
                st.rx = Some(rx);
            }
        }
    }

    /// Upload local file(s) into a specific SSH pane's Finder directory (with
    /// same-name overwrite confirmation!).
    fn upload_into_pane_finder(&mut self, tab_idx: usize, pane_id: &str, paths: Vec<PathBuf>) {
        let Some(pane) = self.tabs.get(tab_idx).and_then(|g| g.root.find(pane_id)) else {
            return;
        };
        if pane.profile.kind != SessionKind::Ssh {
            return;
        }
        let mut profile = pane.profile.clone();
        if let Some(pwd) = &pane.learned_password {
            profile.password = Some(pwd.clone());
        }
        let Some(st) = self.pane_finders.get(pane_id) else {
            return;
        };
        let dest = if st.listed_path.is_empty() {
            st.path.clone()
        } else {
            st.listed_path.clone()
        };
        let existing_names: BTreeSet<String> =
            st.entries.iter().map(|e| e.name.clone()).collect();
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut conflicts = Vec::new();
        for p in &paths {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            if existing_names.contains(&name) {
                conflicts.push(name.clone());
            }
            let remote = Self::remote_join(&dest, &name);
            collect_upload_files(p, &remote, &mut files);
        }
        if files.is_empty() {
            self.show_toast("没有可上传的文件（空文件夹不会上传）".to_string());
            return;
        }
        if !conflicts.is_empty() {
            self.confirm_overwrite = Some(PendingOverwrite::Upload {
                profile,
                files,
                conflict_names: conflicts,
            });
            return;
        }
        let n = files.len();
        for (local, remote) in files {
            self.start_sftp_upload(profile.clone(), local, remote, false);
        }
        self.show_toast(format!(
            "开始上传 {n} 个文件到 {}",
            Self::display_remote_dir(&dest)
        ));
    }

    /// Native macOS Finder-style large icon (layered sky-blue folder OR crisp
    /// white dog-eared document card with color-coded extension badge).
    fn render_macos_finder_icon(name: &str, is_dir: bool, is_light: bool) -> gpui::AnyElement {
        if is_dir {
            return div()
                .relative()
                .w(px(56.0))
                .h(px(46.0))
                .flex_shrink_0()
                .child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(2.0))
                        .w(px(22.0))
                        .h(px(10.0))
                        .rounded_tl(px(4.0))
                        .rounded_tr(px(4.0))
                        .bg(c(0x3ba6f4ff)),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(5.0))
                        .left(px(0.0))
                        .right(px(0.0))
                        .bottom(px(2.0))
                        .rounded(px(6.0))
                        .bg(c(0x4cb5faff)),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(11.0))
                        .left(px(0.0))
                        .right(px(0.0))
                        .bottom(px(0.0))
                        .rounded(px(6.0))
                        .bg(c(0x66c7ffff))
                        .border_t_1()
                        .border_color(c(0x9be0ffff))
                        .shadow_sm(),
                )
                .into_any_element();
        }

        let ext_raw = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_uppercase())
            .filter(|e| !e.is_empty() && e.len() <= 5)
            .unwrap_or_default();
        let (badge_bg, badge_fg) = match ext_raw.as_str() {
            "YAML" | "YML" => (c(0x007affff), c(0xffffffff)),
            "ZIP" | "TAR" | "GZ" | "XZ" | "TGZ" => (c(0x64748bff), c(0xffffffff)),
            "JAR" | "JAVA" => (c(0xd97706ff), c(0xffffffff)),
            "PDF" => (c(0xef4444ff), c(0xffffffff)),
            "JSON" | "TOML" | "CONF" | "ENV" | "INI" => (c(0x475569ff), c(0xffffffff)),
            "SH" | "ZSH" | "BASH" => (c(0x16a34aff), c(0xffffffff)),
            "RS" | "PY" | "TS" | "JS" | "GO" => (c(0x6366f1ff), c(0xffffffff)),
            _ => (c(0x94a3b8ff), c(0xffffffff)),
        };
        let sheet_bg = if is_light { c(0xffffffff) } else { c(0x272a30ff) };
        let sheet_border = if is_light { c(0xd8dce3ff) } else { c(0x3f4450ff) };
        let fold_bg = if is_light { c(0xe8ecf2ff) } else { c(0x363b45ff) };

        div()
            .relative()
            .w(px(44.0))
            .h(px(52.0))
            .flex_shrink_0()
            .rounded(px(5.0))
            .bg(sheet_bg)
            .border_1()
            .border_color(sheet_border)
            .shadow_sm()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .p(px(5.0))
            .child(
                div()
                    .absolute()
                    .top(px(0.0))
                    .right(px(0.0))
                    .size(px(11.0))
                    .rounded_bl(px(3.0))
                    .bg(fold_bg)
                    .border_b_1()
                    .border_l_1()
                    .border_color(sheet_border),
            )
            .child(
                div()
                    .pt(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(div().w(px(20.0)).h(px(2.0)).rounded_full().bg(fold_bg))
                    .child(div().w(px(28.0)).h(px(2.0)).rounded_full().bg(fold_bg))
                    .child(div().w(px(24.0)).h(px(2.0)).rounded_full().bg(fold_bg)),
            )
            .when(!ext_raw.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .h(px(14.0))
                        .rounded(px(3.0))
                        .bg(badge_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family("Menlo")
                        .text_size(px(8.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(badge_fg)
                        .child(ext_raw),
                )
            })
            .into_any_element()
    }

    /// Render native macOS Finder file view inside ONE specific pane (leaving
    /// all sibling panes completely untouched!).
    fn render_pane_finder(
        &self,
        pane: &TerminalTab,
        tab_idx: usize,
        p: AppTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(st) = self.pane_finders.get(&pane.id) else {
            return div().into_any_element();
        };
        let pane_id = pane.id.clone();
        let is_local = st.is_local;
        let view_mode = st.view_mode;
        let selected_name = st.selected_name.clone();
        let path_disp = if is_local {
            shorten_home(&st.path)
        } else {
            Self::display_remote_dir(&st.path)
        };
        let base_dir = if st.listed_path.is_empty() {
            st.path.clone()
        } else {
            st.listed_path.clone()
        };

        let drop_target_here = if is_local {
            DropTarget::FinderLocal(pane_id.clone())
        } else {
            DropTarget::FinderRemote(pane_id.clone())
        };
        let drop_active = self.drop_hover == Some(drop_target_here.clone());
        let burst_here = self
            .portal_burst
            .as_ref()
            .filter(|(t, _, _)| *t == drop_target_here)
            .map(|(_, pos, at)| (*pos, (at.elapsed().as_secs_f32() / 0.42).min(1.0)));

        let pid_up = pane_id.clone();
        let pid_grid = pane_id.clone();
        let pid_list = pane_id.clone();
        let pid_ref = pane_id.clone();
        let pid_back = pane_id.clone();
        let toolbar = div()
            .h(px(34.0))
            .px(px(10.0))
            .bg(p.bg_sidebar)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("pf-up-{pane_id}")))
                            .size(px(22.0))
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(st) = this.pane_finders.get_mut(&pid_up) {
                                    if st.is_local {
                                        if let Some(parent) = PathBuf::from(&st.path)
                                            .parent()
                                            .map(|p| p.to_string_lossy().into_owned())
                                        {
                                            st.path = parent;
                                        }
                                    } else {
                                        let cur = st.path.trim_end_matches('/');
                                        if let Some((parent, _)) = cur.rsplit_once('/') {
                                            st.path = if parent.is_empty() {
                                                "/".to_string()
                                            } else {
                                                parent.to_string()
                                            };
                                        }
                                    }
                                }
                                this.refresh_pane_finder(tab_idx, &pid_up);
                                cx.notify();
                            }))
                            .child(icon("icons/arrow-up.svg", 12.5, p.text_secondary)),
                    )
                    .child(icon(
                        if is_local {
                            "icons/hard-drive.svg"
                        } else {
                            "icons/folder.svg"
                        },
                        13.0,
                        if is_local { p.text_secondary } else { p.accent },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family("Menlo")
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .child(path_disp.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .when(st.loading, |el| {
                        el.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(p.accent)
                                .child(spinner_char(self.spinner_frame)),
                        )
                    })
                    .child(
                        div()
                            .p(px(2.0))
                            .rounded(px(6.0))
                            .bg(p.bg_elevated)
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("pf-grid-{pane_id}")))
                                    .h(px(20.0))
                                    .px(px(7.0))
                                    .rounded(px(4.0))
                                    .bg(if view_mode == FinderViewMode::Grid {
                                        p.bg_surface
                                    } else {
                                        c(0x00000000)
                                    })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(if view_mode == FinderViewMode::Grid {
                                        p.text_primary
                                    } else {
                                        p.text_muted
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(st) = this.pane_finders.get_mut(&pid_grid) {
                                            st.view_mode = FinderViewMode::Grid;
                                            cx.notify();
                                        }
                                    }))
                                    .child("图标"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("pf-list-{pane_id}")))
                                    .h(px(20.0))
                                    .px(px(7.0))
                                    .rounded(px(4.0))
                                    .bg(if view_mode == FinderViewMode::List {
                                        p.bg_surface
                                    } else {
                                        c(0x00000000)
                                    })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(if view_mode == FinderViewMode::List {
                                        p.text_primary
                                    } else {
                                        p.text_muted
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(st) = this.pane_finders.get_mut(&pid_list) {
                                            st.view_mode = FinderViewMode::List;
                                            cx.notify();
                                        }
                                    }))
                                    .child("列表"),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("pf-ref-{pane_id}")))
                            .size(px(22.0))
                            .rounded(px(5.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_pane_finder(tab_idx, &pid_ref);
                                cx.notify();
                            }))
                            .child(icon("icons/refresh-cw.svg", 11.5, p.text_muted)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("pf-back-{pane_id}")))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(5.0))
                            .bg(p.bg_surface)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pane_finders.remove(&pid_back);
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(icon("icons/terminal.svg", 11.0, p.text_primary))
                            .child("终端"),
                    ),
            );

        let mut items_container = if view_mode == FinderViewMode::Grid {
            div()
                .p(px(16.0))
                .flex()
                .flex_wrap()
                .items_start()
                .gap(px(12.0))
        } else {
            div().flex().flex_col()
        };

        for (idx, entry) in st.entries.iter().enumerate() {
            let is_dir = entry.is_dir;
            let name = entry.name.clone();
            let is_sel = selected_name.as_deref() == Some(name.as_str());
            let full_path = if is_local {
                PathBuf::from(&base_dir)
                    .join(&name)
                    .to_string_lossy()
                    .into_owned()
            } else {
                Self::remote_join(&base_dir, &name)
            };
            let pid_click = pane_id.clone();
            let pid_ctx = pane_id.clone();
            let name_click = name.clone();
            let name_ctx = name.clone();
            let full_click = full_path.clone();
            let full_ctx = full_path.clone();

            let mut item_el = if view_mode == FinderViewMode::Grid {
                div()
                    .id(SharedString::from(format!("pf-item-{pane_id}-{idx}")))
                    .w(px(96.0))
                    .px(px(6.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(if is_sel {
                        p.accent_soft
                    } else {
                        c(0x00000000)
                    })
                    .hover(|s| {
                        s.bg(if is_sel { p.accent_soft } else { p.bg_hover })
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(Self::render_macos_finder_icon(&name, is_dir, p.is_light))
                    .child(
                        div()
                            .w_full()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(if is_sel { p.accent } else { c(0x00000000) })
                            .overflow_hidden()
                            .text_center()
                            .text_size(px(11.0))
                            .font_weight(if is_sel {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_sel {
                                p.on_accent
                            } else {
                                p.text_primary
                            })
                            .child(name.clone()),
                    )
            } else {
                let size_label = if is_dir {
                    "—".to_string()
                } else {
                    human_size(entry.size)
                };
                div()
                    .id(SharedString::from(format!("pf-item-{pane_id}-{idx}")))
                    .h(px(30.0))
                    .px(px(12.0))
                    .bg(if is_sel {
                        p.accent_soft
                    } else {
                        c(0x00000000)
                    })
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .hover(|s| {
                        s.bg(if is_sel { p.accent_soft } else { p.bg_hover })
                    })
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon(
                                file_icon_for(&name, is_dir, entry.perms.contains('x')),
                                14.0,
                                if is_dir { p.accent } else { p.text_secondary },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child(entry.perms.clone()),
                            )
                            .child(
                                div()
                                    .w(px(58.0))
                                    .flex()
                                    .justify_end()
                                    .font_family("Menlo")
                                    .text_size(px(11.0))
                                    .text_color(p.text_muted)
                                    .child(size_label),
                            ),
                    )
            };

            item_el = if is_local {
                item_el.on_drag(
                    DragLocalFile {
                        path: PathBuf::from(&full_path),
                        name: name.clone(),
                        is_dir,
                        is_light: p.is_light,
                    },
                    |info, _, _, cx| cx.new(|_| info.clone()),
                )
            } else {
                item_el.on_drag(
                    DragRemoteFile {
                        source_pane_id: pane_id.clone(),
                        remote_path: full_path.clone(),
                        name: name.clone(),
                        is_dir,
                        is_light: p.is_light,
                    },
                    |info, _, _, cx| cx.new(|_| info.clone()),
                )
            };

            item_el = item_el
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if let Some(st) = this.pane_finders.get_mut(&pid_click) {
                            st.selected_name = Some(name_click.clone());
                        }
                        if ev.click_count >= 2 {
                            if is_dir {
                                if let Some(st) = this.pane_finders.get_mut(&pid_click) {
                                    st.path = full_click.clone();
                                    st.selected_name = None;
                                }
                                this.refresh_pane_finder(tab_idx, &pid_click);
                            } else if is_local {
                                #[cfg(target_os = "macos")]
                                let _ = std::process::Command::new("open").arg(&full_click).spawn();
                            } else if let Some(pane) =
                                this.tabs.get(tab_idx).and_then(|g| g.root.find(&pid_click))
                            {
                                let mut prof = pane.profile.clone();
                                if let Some(pwd) = &pane.learned_password {
                                    prof.password = Some(pwd.clone());
                                }
                                let (tx, rx) = mpsc::channel();
                                this.sftp.edit_rxs.push(rx);
                                spawn_sftp_edit_remote(prof, full_click.clone(), false, tx);
                                this.show_toast(
                                    "正在拉取远程文件并用本地编辑器打开（保存自动回传）…"
                                        .to_string(),
                                );
                            }
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if let Some(st) = this.pane_finders.get_mut(&pid_ctx) {
                            st.selected_name = Some(name_ctx.clone());
                        }
                        this.context_menu = Some(ContextMenuState {
                            target: ContextTarget::FinderFile {
                                pane_id: pid_ctx.clone(),
                                name: name_ctx.clone(),
                                full_path: full_ctx.clone(),
                                is_dir,
                                is_local,
                            },
                            x: ev.position.x,
                            y: ev.position.y,
                        });
                        cx.notify();
                    }),
                );

            items_container = items_container.child(item_el);
        }

        let pid_drop_local = pane_id.clone();
        let pid_drop_ext = pane_id.clone();
        let pid_drop_remote = pane_id.clone();
        let pid_hover_local = pane_id.clone();
        let pid_hover_ext = pane_id.clone();
        let pid_hover_r2r = pane_id.clone();
        let pid_drop_r2r = pane_id.clone();
        let pid_hover_r2l = pane_id.clone();

        div()
            .id(SharedString::from(format!("pf-root-{pane_id}")))
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(p.bg_base)
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(!is_local, |el| {
                el.on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DragLocalFile>, _, cx| {
                        let target = DropTarget::FinderRemote(pid_hover_local.clone());
                        if !event.bounds.contains(&event.event.position) {
                            if this.drop_hover == Some(target) {
                                this.drop_hover = None;
                                this.drop_cursor_pos = None;
                                cx.notify();
                            }
                            return;
                        }
                        let local = point(
                            event.event.position.x - event.bounds.origin.x,
                            event.event.position.y - event.bounds.origin.y,
                        );
                        this.drop_hover = Some(target);
                        this.drop_cursor_pos = Some(local);
                        cx.notify();
                        cx.stop_propagation();
                    },
                ))
                .on_drop(cx.listener(move |this, drag: &DragLocalFile, _, cx| {
                    let pos = this.drop_cursor_pos.take();
                    this.drop_hover = None;
                    this.portal_burst = Some((
                        DropTarget::FinderRemote(pid_drop_local.clone()),
                        pos,
                        Instant::now(),
                    ));
                    this.upload_into_pane_finder(tab_idx, &pid_drop_local, vec![drag.path.clone()]);
                    cx.notify();
                }))
                .on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                        let target = DropTarget::FinderRemote(pid_hover_ext.clone());
                        if !event.bounds.contains(&event.event.position) {
                            if this.drop_hover == Some(target) {
                                this.drop_hover = None;
                                this.drop_cursor_pos = None;
                                cx.notify();
                            }
                            return;
                        }
                        let local = point(
                            event.event.position.x - event.bounds.origin.x,
                            event.event.position.y - event.bounds.origin.y,
                        );
                        this.drop_hover = Some(target);
                        this.drop_cursor_pos = Some(local);
                        cx.notify();
                        cx.stop_propagation();
                    },
                ))
                .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                    let pos = this.drop_cursor_pos.take();
                    this.drop_hover = None;
                    this.portal_burst = Some((
                        DropTarget::FinderRemote(pid_drop_ext.clone()),
                        pos,
                        Instant::now(),
                    ));
                    this.upload_into_pane_finder(tab_idx, &pid_drop_ext, paths.paths().to_vec());
                    cx.notify();
                }))
                // Server-to-server direct drag-and-drop (Remote Finder A -> Remote Finder B):
                // show the same 60fps Spacetime Portal Vortex and relay the file directly!
                .on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DragRemoteFile>, _, cx| {
                        let drag = event.drag(cx);
                        if drag.source_pane_id == pid_hover_r2r {
                            return;
                        }
                        let target = DropTarget::FinderRemote(pid_hover_r2r.clone());
                        if !event.bounds.contains(&event.event.position) {
                            if this.drop_hover == Some(target) {
                                this.drop_hover = None;
                                this.drop_cursor_pos = None;
                                cx.notify();
                            }
                            return;
                        }
                        let local = point(
                            event.event.position.x - event.bounds.origin.x,
                            event.event.position.y - event.bounds.origin.y,
                        );
                        this.drop_hover = Some(target);
                        this.drop_cursor_pos = Some(local);
                        cx.notify();
                        cx.stop_propagation();
                    },
                ))
                .on_drop(cx.listener(move |this, drag: &DragRemoteFile, _, cx| {
                    if drag.source_pane_id == pid_drop_r2r {
                        return;
                    }
                    let pos = this.drop_cursor_pos.take();
                    this.drop_hover = None;
                    this.portal_burst = Some((
                        DropTarget::FinderRemote(pid_drop_r2r.clone()),
                        pos,
                        Instant::now(),
                    ));
                    if let (Some(src_prof), Some(dst_prof), Some(dst_dir)) = (
                        this.pane_ssh_profile(tab_idx, &drag.source_pane_id),
                        this.pane_ssh_profile(tab_idx, &pid_drop_r2r),
                        this.pane_finders
                            .get(&pid_drop_r2r)
                            .map(|s| {
                                if s.listed_path.is_empty() {
                                    s.path.clone()
                                } else {
                                    s.listed_path.clone()
                                }
                            }),
                    ) {
                        if drag.is_dir {
                            let dst_remote = Self::remote_join(&dst_dir, &drag.name);
                            let dst_label = dst_prof.name.clone();
                            this.start_sftp_relay_dir(
                                src_prof,
                                drag.remote_path.clone(),
                                dst_prof,
                                dst_remote,
                            );
                            this.show_toast(format!(
                                "开始跨机传输文件夹 {} → {}",
                                drag.name, dst_label
                            ));
                        } else {
                            let has_conflict = this
                                .pane_finders
                                .get(&pid_drop_r2r)
                                .is_some_and(|st| st.entries.iter().any(|e| e.name == drag.name));
                            if has_conflict {
                                this.confirm_overwrite = Some(PendingOverwrite::Relay {
                                    src_profile: src_prof,
                                    src_remote_path: drag.remote_path.clone(),
                                    dst_profile: dst_prof,
                                    dst_dir,
                                    dst_pane_id: pid_drop_r2r.clone(),
                                    name: drag.name.clone(),
                                });
                            } else {
                                let dst_remote = Self::remote_join(&dst_dir, &drag.name);
                                let dst_label = dst_prof.name.clone();
                                this.start_sftp_relay(
                                    src_prof,
                                    drag.remote_path.clone(),
                                    dst_prof,
                                    dst_remote,
                                );
                                this.show_toast(format!("开始跨机传输 {} → {}", drag.name, dst_label));
                            }
                        }
                    }
                    cx.notify();
                }))
            })
            .when(is_local, |el| {
                el.on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DragRemoteFile>, _, cx| {
                        let target = DropTarget::FinderLocal(pid_hover_r2l.clone());
                        if !event.bounds.contains(&event.event.position) {
                            if this.drop_hover == Some(target) {
                                this.drop_hover = None;
                                this.drop_cursor_pos = None;
                                cx.notify();
                            }
                            return;
                        }
                        let local = point(
                            event.event.position.x - event.bounds.origin.x,
                            event.event.position.y - event.bounds.origin.y,
                        );
                        this.drop_hover = Some(target);
                        this.drop_cursor_pos = Some(local);
                        cx.notify();
                        cx.stop_propagation();
                    },
                ))
                .on_drop(cx.listener(move |this, drag: &DragRemoteFile, _, cx| {
                    let pos = this.drop_cursor_pos.take();
                    this.drop_hover = None;
                    this.portal_burst = Some((
                        DropTarget::FinderLocal(pid_drop_remote.clone()),
                        pos,
                        Instant::now(),
                    ));
                    if let Some(dest_dir) =
                        this.pane_finders.get(&pid_drop_remote).map(|s| s.path.clone())
                    {
                        let src_prof = this
                            .pane_ssh_profile(tab_idx, &drag.source_pane_id)
                            .or_else(|| {
                                let mut ssh_panes = Vec::new();
                                if let Some(g) = this.tabs.get(tab_idx) {
                                    g.root.collect_ssh_panes(&mut ssh_panes);
                                }
                                ssh_panes.into_iter().next().map(|(_, p)| p)
                            });
                        if let Some(prof) = src_prof {
                            let local_target = PathBuf::from(dest_dir).join(&drag.name);
                            if drag.is_dir {
                                this.start_sftp_download_dir(
                                    prof,
                                    drag.remote_path.clone(),
                                    local_target,
                                );
                                this.show_toast(format!("开始下载文件夹 {}", drag.name));
                            } else {
                                this.queue_download_with_check(
                                    prof,
                                    drag.remote_path.clone(),
                                    local_target,
                                    drag.name.clone(),
                                );
                            }
                        }
                    }
                    cx.notify();
                }))
            })
            .child(toolbar)
            .child(
                div()
                    .id(SharedString::from(format!("pf-scroll-{pane_id}")))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(items_container),
            )
            .when(drop_active || burst_here.is_some(), |el| {
                let (pos, burst) = if drop_active {
                    (self.drop_cursor_pos, None)
                } else {
                    let (bp, prog) = burst_here.unwrap();
                    (bp, Some(prog))
                };
                let label = if is_local {
                    format!("下载至 {path_disp}")
                } else {
                    path_disp.clone()
                };
                el.child(self.render_drop_overlay(
                    if is_local {
                        "pf-local-drop"
                    } else {
                        "pf-remote-drop"
                    },
                    label,
                    pos,
                    burst,
                    p,
                ))
            })
            .into_any_element()
    }

    /// Same-name file overwrite confirmation modal (Overwrite / Keep Both / Cancel).
    fn render_overwrite_confirm(
        &self,
        p: AppTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(pending) = &self.confirm_overwrite else {
            return div().into_any_element();
        };
        let (title, summary) = match pending {
            PendingOverwrite::Upload { conflict_names, .. } => {
                let list = if conflict_names.len() == 1 {
                    format!("远端目录中已存在同名文件「{}」。", conflict_names[0])
                } else {
                    format!(
                        "远端目录中已存在 {} 个同名文件（如「{}」等）。",
                        conflict_names.len(),
                        conflict_names[0]
                    )
                };
                ("同名文件冲突（上传）", list)
            }
            PendingOverwrite::Download { name, .. } => (
                "同名文件冲突（下载）",
                format!("本地目录中已存在同名文件「{name}」。"),
            ),
            PendingOverwrite::Relay {
                dst_profile, name, ..
            } => (
                "同名文件冲突（跨机传输）",
                format!(
                    "目标服务器 {} 中已存在同名文件「{name}」。",
                    dst_profile.name
                ),
            ),
        };

        swallow_mouse_events(
            div()
                .id("overwrite-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(c(0x00000038))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirm_overwrite = None;
                    cx.notify();
                })),
        )
        .child(
            swallow_mouse_events(
                div()
                    .id("overwrite-confirm-card")
                    .w(px(380.0))
                    .rounded(px(12.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .p(px(18.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(p.text_secondary)
                            .child(summary),
                    )
                    .child(
                        div()
                            .pt(px(4.0))
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("ow-cancel")
                                    .h(px(28.0))
                                    .px(px(12.0))
                                    .rounded(px(6.0))
                                    .bg(p.bg_elevated)
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .text_color(p.text_secondary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_overwrite = None;
                                        cx.notify();
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                div()
                                    .id("ow-keep-both")
                                    .h(px(28.0))
                                    .px(px(12.0))
                                    .rounded(px(6.0))
                                    .bg(p.bg_elevated)
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let Some(pending) = this.confirm_overwrite.take() else {
                                            return;
                                        };
                                        match pending {
                                            PendingOverwrite::Upload {
                                                profile, files, ..
                                            } => {
                                                let existing: BTreeSet<String> = this
                                                    .sftp
                                                    .entries
                                                    .iter()
                                                    .map(|e| e.name.clone())
                                                    .collect();
                                                let n = files.len();
                                                for (local, remote) in files {
                                                    let (dir, fname) = remote
                                                        .rsplit_once('/')
                                                        .unwrap_or((".", remote.as_str()));
                                                    let mut candidate = fname.to_string();
                                                    let mut idx = 1usize;
                                                    while existing.contains(&candidate) {
                                                        candidate = append_unique_suffix(fname, idx);
                                                        idx += 1;
                                                    }
                                                    let final_remote =
                                                        Self::remote_join(dir, &candidate);
                                                    this.start_sftp_upload(
                                                        profile.clone(),
                                                        local,
                                                        final_remote,
                                                        false,
                                                    );
                                                }
                                                this.show_toast(format!(
                                                    "已保留原文件，开始上传 {n} 个文件"
                                                ));
                                            }
                                            PendingOverwrite::Download {
                                                profile,
                                                remote_path,
                                                local_path,
                                                name,
                                            } => {
                                                let parent = local_path
                                                    .parent()
                                                    .map(|p| p.to_path_buf())
                                                    .unwrap_or_else(|| PathBuf::from("."));
                                                let mut idx = 1usize;
                                                let mut final_path = local_path.clone();
                                                while final_path.exists() {
                                                    let cand = append_unique_suffix(&name, idx);
                                                    final_path = parent.join(cand);
                                                    idx += 1;
                                                }
                                                this.start_sftp_download(
                                                    profile,
                                                    remote_path,
                                                    final_path,
                                                );
                                                this.show_toast(format!(
                                                    "已自动重命名并开始下载 {name}"
                                                ));
                                            }
                                            PendingOverwrite::Relay {
                                                src_profile,
                                                src_remote_path,
                                                dst_profile,
                                                dst_dir,
                                                dst_pane_id,
                                                name,
                                            } => {
                                                let existing: BTreeSet<String> = this
                                                    .pane_finders
                                                    .get(&dst_pane_id)
                                                    .map(|st| {
                                                        st.entries
                                                            .iter()
                                                            .map(|e| e.name.clone())
                                                            .collect()
                                                    })
                                                    .unwrap_or_default();
                                                let mut candidate = name.clone();
                                                let mut idx = 1usize;
                                                while existing.contains(&candidate) {
                                                    candidate = append_unique_suffix(&name, idx);
                                                    idx += 1;
                                                }
                                                let final_remote =
                                                    Self::remote_join(&dst_dir, &candidate);
                                                let dst_label = dst_profile.name.clone();
                                                this.start_sftp_relay(
                                                    src_profile,
                                                    src_remote_path,
                                                    dst_profile,
                                                    final_remote,
                                                );
                                                this.show_toast(format!(
                                                    "已保留原文件，跨机传输 {candidate} → {dst_label}"
                                                ));
                                            }
                                        }
                                        cx.notify();
                                    }))
                                    .child("保留两者"),
                            )
                            .child(
                                div()
                                    .id("ow-overwrite")
                                    .h(px(28.0))
                                    .px(px(14.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .hover(|s| s.opacity(0.88))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.on_accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let Some(pending) = this.confirm_overwrite.take() else {
                                            return;
                                        };
                                        match pending {
                                            PendingOverwrite::Upload {
                                                profile, files, ..
                                            } => {
                                                let n = files.len();
                                                for (local, remote) in files {
                                                    this.start_sftp_upload(
                                                        profile.clone(),
                                                        local,
                                                        remote,
                                                        false,
                                                    );
                                                }
                                                this.show_toast(format!("开始覆盖上传 {n} 个文件"));
                                            }
                                            PendingOverwrite::Download {
                                                profile,
                                                remote_path,
                                                local_path,
                                                name,
                                            } => {
                                                this.start_sftp_download(
                                                    profile,
                                                    remote_path,
                                                    local_path,
                                                );
                                                this.show_toast(format!("开始覆盖下载 {name}"));
                                            }
                                            PendingOverwrite::Relay {
                                                src_profile,
                                                src_remote_path,
                                                dst_profile,
                                                dst_dir,
                                                name,
                                                ..
                                            } => {
                                                let dst_remote =
                                                    Self::remote_join(&dst_dir, &name);
                                                let dst_label = dst_profile.name.clone();
                                                this.start_sftp_relay(
                                                    src_profile,
                                                    src_remote_path,
                                                    dst_profile,
                                                    dst_remote,
                                                );
                                                this.show_toast(format!(
                                                    "开始覆盖跨机传输 {name} → {dst_label}"
                                                ));
                                            }
                                        }
                                        cx.notify();
                                    }))
                                    .child("覆盖"),
                            ),
                    ),
            ),
        )
        .into_any_element()
    }

    /// Standalone update & changelog dialog opened from the bottom-right version text.
    fn render_update_modal(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let spinner = spinner_char(self.spinner_frame);
        let status_block: gpui::AnyElement = match &self.update_state {
            UpdateUiState::Idle => div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.text_muted)
                        .child("点击检查 GitHub Releases 最新版本"),
                )
                .child(
                    div()
                        .id("um-check-btn")
                        .h(px(30.0))
                        .px(px(16.0))
                        .rounded(px(7.0))
                        .bg(p.accent)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.on_accent)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_update_check();
                            cx.notify();
                        }))
                        .child("检查更新"),
                )
                .into_any_element(),
            UpdateUiState::Checking => div()
                .py(px(10.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .text_color(p.accent)
                        .child(spinner),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.text_secondary)
                        .child("正在检查更新…"),
                )
                .into_any_element(),
            UpdateUiState::UpToDate => div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.5))
                        .text_color(c(0x16a34aff))
                        .child(icon("icons/check.svg", 14.0, c(0x16a34aff)))
                        .child("当前已是最新版本"),
                )
                .child(
                    div()
                        .id("um-recheck-btn")
                        .h(px(28.0))
                        .px(px(14.0))
                        .rounded(px(7.0))
                        .bg(p.bg_elevated)
                        .border_1()
                        .border_color(p.border_subtle)
                        .hover(|s| s.bg(p.bg_hover))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .text_size(px(12.0))
                        .text_color(p.text_primary)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_update_check();
                            cx.notify();
                        }))
                        .child("重新检查"),
                )
                .into_any_element(),
            UpdateUiState::Available(info) => {
                let notes = if info.notes.trim().is_empty() {
                    "（无更新说明）".to_string()
                } else {
                    info.notes.trim().to_string()
                };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(format!("发现新版本 v{}", info.version)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.accent)
                                    .child("可立即升级"),
                            ),
                    )
                    .child(
                        div()
                            .id("um-release-notes")
                            .max_h(px(110.0))
                            .overflow_y_scroll()
                            .p(px(10.0))
                            .rounded(px(7.0))
                            .bg(p.bg_base)
                            .border_1()
                            .border_color(p.border_subtle)
                            .text_size(px(11.5))
                            .text_color(p.text_secondary)
                            .child(notes),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("um-download-btn")
                                    .h(px(30.0))
                                    .px(px(14.0))
                                    .rounded(px(7.0))
                                    .bg(p.accent)
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.on_accent)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_update_download();
                                        cx.notify();
                                    }))
                                    .child("下载并升级"),
                            ),
                    )
                    .into_any_element()
            }
            UpdateUiState::Downloading { info, done, total } => {
                let pct = if *total > 0 {
                    (*done as f64 / *total as f64 * 100.0).min(100.0)
                } else {
                    0.0
                };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(12.0))
                            .text_color(p.text_primary)
                            .child(format!("正在下载 v{}…", info.version))
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_color(p.accent)
                                    .child(format!("{pct:.0}%")),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(5.0))
                            .rounded_full()
                            .bg(p.bg_elevated)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative((pct / 100.0) as f32))
                                    .rounded_full()
                                    .bg(p.accent),
                            ),
                    )
                    .into_any_element()
            }
            UpdateUiState::ReadyToRestart { version } => div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c(0x16a34aff))
                        .child(format!("v{version} 已就绪，重启后生效")),
                )
                .child(
                    div()
                        .id("um-restart-btn")
                        .h(px(30.0))
                        .px(px(16.0))
                        .rounded(px(7.0))
                        .bg(p.accent)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.on_accent)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.quit();
                        }))
                        .child("退出以应用更新"),
                )
                .into_any_element(),
            UpdateUiState::Failed(err) => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .p(px(10.0))
                        .rounded(px(7.0))
                        .bg(p.bg_base)
                        .border_1()
                        .border_color(p.border_subtle)
                        .text_size(px(11.5))
                        .text_color(p.text_secondary)
                        .child(format!("检查更新失败：{err}")),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .id("um-retry-btn")
                                .h(px(28.0))
                                .px(px(14.0))
                                .rounded(px(7.0))
                                .bg(p.bg_elevated)
                                .border_1()
                                .border_color(p.border_subtle)
                                .hover(|s| s.bg(p.bg_hover))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .text_size(px(12.0))
                                .text_color(p.text_primary)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_update_check();
                                    cx.notify();
                                }))
                                .child("重新检查"),
                        ),
                )
                .into_any_element(),
        };

        swallow_mouse_events(
            div()
                .id("update-modal-backdrop")
                .absolute()
                .size_full()
                .bg(c(0x00000055))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.update_modal_open = false;
                    cx.notify();
                })),
        )
        .child(
            swallow_mouse_events(
                div()
                    .id("update-modal-card")
                    .w(px(360.0))
                    .rounded(px(12.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .p(px(18.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(14.0))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("um-close-btn")
                                    .size(px(22.0))
                                    .rounded_full()
                                    .bg(p.bg_elevated)
                                    .hover(|s| s.bg(p.bg_hover))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_modal_open = false;
                                        cx.notify();
                                    }))
                                    .child(icon("icons/x.svg", 12.0, p.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .size(px(48.0))
                                    .rounded(px(12.0))
                                    .bg(p.accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon("icons/logo-mark.svg", 24.0, p.on_accent)),
                            )
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child("WeShell"),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.5))
                                    .text_color(p.text_muted)
                                    .child(format!("当前版本 v{CURRENT_VERSION}")),
                            ),
                    )
                    .child(div().w_full().h(px(1.0)).bg(p.border_subtle))
                    .child(status_block),
            ),
        )
    }

    fn render_reset_confirm(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        swallow_mouse_events(
            div().id("reset-confirm-backdrop")
            .absolute()
            .size_full()
            .bg(c(0x00000066))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.reset_prefs_confirm = false;
                cx.notify();
            })),
        )
        .child(
            swallow_mouse_events(
                div().id("reset-confirm-dialog")
                    .w(px(360.0))
                    .rounded(px(10.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("恢复默认设置"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.text_primary)
                                    .child(
                                        "将把主题、终端字号、光标样式、主机 IP 显示、文件管理位置、本地文件显示与下载目录全部恢复为默认值。",
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_muted)
                                    .child("此操作无法撤销。"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("reset-confirm-cancel")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_size(px(12.0))
                                    .text_color(p.on_accent)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset_prefs_confirm = false;
                                        cx.notify();
                                    }))
                                    .child("取消"),
                            )
                            .child(
                                div()
                                    .id("reset-confirm-ok")
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(c(0xef4444ff))
                                    .text_size(px(12.0))
                                    .text_color(c(0xffffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset_prefs();
                                        this.reset_prefs_confirm = false;
                                        this.show_toast("已恢复默认设置".to_string());
                                        cx.notify();
                                    }))
                                    .child("恢复默认"),
                            ),
                    ),
            ))
    }

    fn render_settings_modal(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        // Round-17 settings rebuild, in the macOS System Settings
        // idiom the user picked: a left navigation sidebar and a
        // right content pane of grouped inset lists. Professional,
        // orderly, restrained — neutral grays plus the one system
        // blue, labels and controls in strict columns, hairline
        // dividers inset to the label edge. No sliding indicators,
        // no accordion, no content transitions: switching sections
        // is instant, exactly like System Settings. The only motion
        // left is the modal fade and the switch knob.
        //
        // Round-18 polish, from the user's screenshot review:
        //   - sidebar footer: the version line duplicated About's
        //     "版本 vX" and floated under the reset row; it is gone.
        //     The footer is now just a divider (inset to the nav
        //     icon edge) and a reset row built exactly like a nav
        //     row, anchored with the same bottom padding as the
        //     nav's side margins.
        //   - no repeated wording: the content header is the
        //     section name only (no subtitle restating it), group
        //     headers are optional and omitted where the section
        //     name already says it, and row labels/descriptions
        //     were shortened so title, group, label, description
        //     and footnote never say the same thing twice.
        //   - close button: a macOS sheet-style circular button,
        //     vertically centred on the title row, its right edge
        //     flush with the grouped cards below.
        //   - corners: GPUI's overflow mask is a rectangle clip
        //     that ignores corner radius, so the sidebar and
        //     content pane carry their own 13px corner radii
        //     (sheet radius 14 minus the 1px border) and neither
        //     background pokes into the sheet's corners.
        //
        // Pixel ledger (border-box throughout):
        //   sheet 800x500 = 2 border + 208 sidebar + 590 content
        //     wide; 2 border + 498 inner high.
        //   sidebar: header (24 top + 30 title row) + 14 gap +
        //     6 nav rows (34 each, 2 gap = 214) + spacer + footer
        //     (1 divider + 6 gap + 34 reset row + 12 bottom = 53).
        //     Fixed parts sum to 335, spacer takes the rest (163).
        //     Nav/reset rows: 10 side margin + 10 padding, icon
        //     left edge at 20, aligned with the title and divider.
        //   content: header 74 (24 top + 30 title row + 20 gap)
        //     + groups; group area available = 498 - 74 = 424,
        //     of which the tallest section uses 335, leaving at
        //     least 89 of breathing room at the bottom.
        //   content padding 28 each side -> group width 534;
        //     row padding 14 each side -> row inner width 506.
        //     Close button 24, right edge at 590 - 28 = 562 from
        //     the content pane's left, flush with the cards.
        //   segmented controls: font size 4*64 + 4 track padding
        //     = 260; cursor 3*108 + 4 = 328; drawer 2*60 + 4 = 124.
        //     Widest (cursor) leaves 506 - 328 - 24 gap = 154 for
        //     the label column, whose description wraps to 2 lines
        //     inside the 62 px row.
        //   download row: input flexes to 506 - 10 gap - 76 button
        //     = 420; row height 14 + 36 label block + 10 + 28
        //     controls + 14 = 102.
        //   section heights (group header 23 = 16 + 7 margin when
        //     present, group gap 22, footnote 23 = 8 margin + 15):
        //     general  (58*3 + 2) + 23 = 199
        //     appearance (58*4 + 3) + 23 = 258
        //     terminal (23 + 62) + 22 + (23 + 62) = 192
        //     files    (23 + 62) + 22 + (23 + 62) + 23 = 215
        //     transfer (23 + 102) + 22 + (23 + 62) + 23 = 255
        //     about    hero 124 + 22 + 62 = 208; with an
        //       available/failed update the update row grows to
        //       189, total 335, still inside the 424 available.
        let fade_target = if self.settings_closing { 0.0 } else { 1.0 };

        let sections: [(SettingsSection, &str, &str); 7] = [
            (SettingsSection::General, "通用", "icons/settings.svg"),
            (SettingsSection::Appearance, "外观", "icons/sun.svg"),
            (SettingsSection::Terminal, "终端", "icons/terminal.svg"),
            (
                SettingsSection::FileManager,
                "文件管理",
                "icons/folder.svg",
            ),
            (SettingsSection::Transfer, "传输", "icons/download.svg"),
            (SettingsSection::Shortcuts, "快捷键", "icons/command.svg"),
            (SettingsSection::About, "关于", "icons/info.svg"),
        ];
        let (_, section_title, _) = sections
            .iter()
            .find(|&&(sec, _, _)| sec == self.settings_section)
            .copied()
            .unwrap_or(sections[0]);

        // Minimalist Linear / WePost palette: pure surface canvas, monochrome
        // graphite controls & toggles, crisp hairline row dividers (no grey
        // canvas + heavy white shadow cards).
        let mono_ink = if p.is_light {
            c(0x18181bff)
        } else {
            c(0xf4f4f5ff)
        };
        let mono_on_ink = if p.is_light {
            c(0xffffffff)
        } else {
            c(0x18181bff)
        };
        let nav_active_bg = if p.is_light {
            c(0xffffffff)
        } else {
            p.bg_elevated
        };
        let content_bg = p.bg_surface;
        let card_bg = if p.is_light { c(0xfafafbff) } else { p.bg_base };
        let seg_track_bg = if p.is_light { c(0xf1f2f5ff) } else { p.bg_base };
        let seg_thumb_bg = if p.is_light { p.bg_surface } else { p.bg_elevated };
        let field_bg = if p.is_light { c(0xf7f8faff) } else { p.bg_base };
        let button_bg = if p.is_light { p.bg_surface } else { p.bg_elevated };

        // ---- Flat editorial section scaffolding ----
        let group = |header: Option<&str>,
                     body: gpui::AnyElement,
                     footnote: Option<&str>|
         -> gpui::AnyElement {
            div()
                .flex()
                .flex_col()
                .when_some(header, |el, header| {
                    el.child(
                        div()
                            .pb(px(6.0))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_muted)
                            .child(header.to_string()),
                    )
                })
                .child(div().flex().flex_col().child(body))
                .when_some(footnote, |el, note| {
                    el.child(
                        div()
                            .mt(px(6.0))
                            .text_size(px(11.0))
                            .text_color(p.text_muted)
                            .child(note.to_string()),
                    )
                })
                .into_any_element()
        };
        let divider = || div().w_full().h(px(1.0)).bg(p.border_subtle);
        // Standard flat row: label + description on the left, control on the right.
        let row = |label: &str, desc: &str, control: gpui::AnyElement| {
            div()
                .min_h(px(54.0))
                .py(px(12.0))
                .flex()
                .items_center()
                .gap(px(20.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_primary)
                                .child(label.to_string()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.text_muted)
                                .child(desc.to_string()),
                        ),
                )
                .child(control)
        };

        // ---- Segmented controls (static thumb, instant switch) ----
        let seg_item = |id: String,
                        label: String,
                        w: f32,
                        active: bool,
                        on_click: Box<dyn Fn(&mut Self, &mut Context<Self>)>| {
            div()
                .id(SharedString::from(id))
                .w(px(w))
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.text_primary } else { p.text_secondary })
                .hover(|s| s.text_color(p.text_primary))
                .on_click(cx.listener(move |this, _, _, cx| {
                    on_click(this, cx);
                    cx.notify();
                }))
                .child(label)
        };
        let seg_control =
            |anim_id: &'static str, active_idx: usize, item_w: f32, items: Vec<gpui::AnyElement>| {
                let target_left = 2.0 + active_idx as f32 * item_w;
                let mut track = div()
                    .relative()
                    .flex()
                    .p(px(2.0))
                    .rounded(px(7.0))
                    .bg(seg_track_bg)
                    .flex_shrink_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(2.0))
                            .w(px(item_w))
                            .h(px(24.0))
                            .rounded(px(5.0))
                            .bg(seg_thumb_bg)
                            .shadow_sm()
                            .with_spring(
                                anim_id,
                                SpringAnimation::new(SLIDE_SPRING).to(target_left),
                                |el, x: f32| el.left(px(x)),
                            ),
                    );
                for item in items {
                    track = track.child(item);
                }
                track
            };

        let font_families: &[&str] = &[
            "Menlo",
            "SF Mono",
            "Monaco",
            "JetBrains Mono",
            "Courier New",
        ];
        let font_family_row = div()
            .p(px(3.0))
            .rounded(px(8.0))
            .bg(seg_track_bg)
            .flex()
            .flex_wrap()
            .gap(px(3.0))
            .children(font_families.iter().map(|&fam| {
                let active = self.font_family == fam;
                let fam_owned = fam.to_string();
                div()
                    .id(SharedString::from(format!("ff-{fam}")))
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .bg(if active { seg_thumb_bg } else { c(0x00000000) })
                    .when(active, |el| el.shadow_sm())
                    .hover(|s| {
                        s.bg(if active {
                            seg_thumb_bg
                        } else {
                            p.bg_hover
                        })
                    })
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .font_family(fam)
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { p.text_primary } else { p.text_secondary })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.font_family = fam_owned.clone();
                        this.save_prefs();
                        cx.notify();
                    }))
                    .child(fam)
            }));

        let size_display = if self.font_size_px.fract().abs() < 0.05 {
            format!("{} px", self.font_size_px as i32)
        } else {
            format!("{:.1} px", self.font_size_px)
        };
        let size_row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("fs-dec")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .bg(p.bg_elevated)
                    .border_1()
                    .border_color(p.border_subtle)
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_primary)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_font_size(this.font_size_px - 1.0);
                        cx.notify();
                    }))
                    .child("−"),
            )
            .child(
                div()
                    .w(px(58.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .bg(p.bg_base)
                    .border_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family("Menlo")
                    .text_size(px(11.5))
                    .text_color(p.text_primary)
                    .child(size_display),
            )
            .child(
                div()
                    .id("fs-inc")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .bg(p.bg_elevated)
                    .border_1()
                    .border_color(p.border_subtle)
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_primary)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_font_size(this.font_size_px + 1.0);
                        cx.notify();
                    }))
                    .child("+"),
            )
            .child(
                div()
                    .id("fs-reset")
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(p.bg_elevated)
                    .border_1()
                    .border_color(p.border_subtle)
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_font_size(13.5);
                        cx.notify();
                    }))
                    .child("默认"),
            );

        let cursors = &[
            (CursorStyle::Beam, "竖线 (Beam)"),
            (CursorStyle::Block, "方块 (Block)"),
            (CursorStyle::Underline, "下划线 (Underline)"),
        ];
        let cursor_idx = cursors
            .iter()
            .position(|&(cs, _)| self.cursor_style == cs)
            .unwrap_or(0);
        let cursor_row = seg_control(
            "settings-seg-cursor",
            cursor_idx,
            108.0,
            cursors
                .iter()
                .map(|&(cs, label)| {
                    seg_item(
                        format!("cs-{label}"),
                        label.to_string(),
                        108.0,
                        self.cursor_style == cs,
                        Box::new(move |this: &mut Self, _| {
                            this.cursor_style = cs;
                            this.save_prefs();
                        }),
                    )
                    .into_any_element()
                })
                .collect(),
        );

        let drawer_idx = match self.drawer_position {
            DrawerPosition::Right => 0,
            DrawerPosition::Bottom => 1,
        };
        let drawer_row = seg_control(
            "settings-seg-drawer",
            drawer_idx,
            60.0,
            vec![
                seg_item(
                    "pref-drawer-right".to_string(),
                    "右侧".to_string(),
                    60.0,
                    drawer_idx == 0,
                    Box::new(|this: &mut Self, _| {
                        this.drawer_position = DrawerPosition::Right;
                        this.save_prefs();
                    }),
                )
                .into_any_element(),
                seg_item(
                    "pref-drawer-bottom".to_string(),
                    "下方".to_string(),
                    60.0,
                    drawer_idx == 1,
                    Box::new(|this: &mut Self, _| {
                        this.drawer_position = DrawerPosition::Bottom;
                        this.save_prefs();
                    }),
                )
                .into_any_element(),
            ],
        );

        // ---- Switch (monochrome graphite toggle, WePost / Linear style) ----
        let switch_on = self.show_local_files;
        let track_off = if p.is_light { c(0xe2e4e9ff) } else { p.bg_elevated };
        let local_switch = div()
            .id("pref-show-local-switch")
            .w(px(38.0))
            .h(px(22.0))
            .rounded_full()
            .cursor_pointer()
            .flex_shrink_0()
            .flex()
            .items_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_local_files = !this.show_local_files;
                if !this.show_local_files {
                    this.sftp.file_tab = FileTab::Server;
                }
                this.save_prefs();
                cx.notify();
            }))
            .child(
                div()
                    .size(px(16.0))
                    .rounded_full()
                    .bg(if switch_on { mono_on_ink } else { c(0xffffffff) })
                    .shadow_sm(),
            )
            .with_spring(
                "settings-local-switch",
                SpringAnimation::new(SLIDE_SPRING).to(if switch_on { 1.0 } else { 0.0 }),
                move |el, t: f32| {
                    el.pl(px(3.0 + 16.0 * t.clamp(0.0, 1.0)))
                        .bg(lerp_hsla(track_off, mono_ink, t))
                },
            );

        // ---- Buttons ----
        let button = |id: &'static str,
                      label: &'static str,
                      primary: bool,
                      danger: bool,
                      on_click: fn(&mut Self, &mut Context<Self>)| {
            div()
                .id(id)
                .h(px(28.0))
                .px(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .bg(if primary { p.accent } else { button_bg })
                .border_1()
                .border_color(if primary { p.accent } else { p.border_subtle })
                .hover(|s| {
                    if primary {
                        s.opacity(0.88)
                    } else if danger {
                        s.bg(c(0xef44441a))
                    } else {
                        s.bg(p.bg_hover)
                    }
                })
                .active(|s| s.opacity(0.75))
                .cursor_pointer()
                .flex_shrink_0()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if primary {
                    p.on_accent
                } else if danger {
                    c(0xef4444ff)
                } else {
                    p.text_primary
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    on_click(this, cx);
                    cx.notify();
                }))
                .child(label)
        };

        // ---- General: single-row host address display segmented control ----
        let ip_options = [
            (IpDisplayMode::Full, "完整显示", "host@203.0.113.8"),
            (IpDisplayMode::Masked, "IP 脱敏", "host@203.***.***.8"),
            (IpDisplayMode::NameOnly, "仅显示名称", "production"),
        ];
        let ip_idx = ip_options
            .iter()
            .position(|&(m, _, _)| m == self.ip_mode)
            .unwrap_or(0);
        let ip_example = ip_options[ip_idx].2;
        let ip_seg = seg_control(
            "settings-seg-ip-mode",
            ip_idx,
            78.0,
            ip_options
                .into_iter()
                .map(|(mode, label, _)| {
                    seg_item(
                        format!("settings-ip-{label}"),
                        label.to_string(),
                        78.0,
                        self.ip_mode == mode,
                        Box::new(move |this: &mut Self, _| {
                            this.ip_mode = mode;
                            this.save_prefs();
                        }),
                    )
                    .into_any_element()
                })
                .collect(),
        );
        let ip_rows = row(
            "主机地址显示",
            &format!("示例：{ip_example}（仅影响界面展示，不改变连接地址）"),
            ip_seg.into_any_element(),
        );

        // ---- Appearance: 2x2 visual mini-window theme preview gallery ----
        let themes = all_themes();
        let mut theme_gallery = div().flex().flex_col().gap(px(12.0));
        for pair in themes.chunks(2) {
            let mut row_pair = div().flex().gap(px(12.0));
            for &t in pair {
                let selected = self.theme_id == t.id;
                let tid = t.id;
                row_pair = row_pair.child(
                    div()
                        .id(SharedString::from(format!("theme-row-{}", t.name)))
                        .flex_1()
                        .p(px(10.0))
                        .rounded(px(11.0))
                        .bg(card_bg)
                        .border_1()
                        .border_color(if selected { p.accent } else { p.border_subtle })
                        .hover(|s| s.border_color(if selected { p.accent } else { p.border_strong }))
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.theme_id = tid;
                            this.save_prefs();
                            cx.notify();
                        }))
                        .child(
                            // Miniature macOS window preview
                            div()
                                .w_full()
                                .h(px(74.0))
                                .rounded(px(7.0))
                                .overflow_hidden()
                                .border_1()
                                .border_color(t.border_strong)
                                .bg(t.bg_base)
                                .flex()
                                .flex_col()
                                .child(
                                    // Mini titlebar
                                    div()
                                        .h(px(16.0))
                                        .px(px(6.0))
                                        .bg(t.bg_titlebar)
                                        .border_b_1()
                                        .border_color(t.border_subtle)
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(div().size(px(5.0)).rounded_full().bg(c(0xff5f57ff)))
                                        .child(div().size(px(5.0)).rounded_full().bg(c(0xfebc2eff)))
                                        .child(div().size(px(5.0)).rounded_full().bg(c(0x28c840ff)))
                                        .child(
                                            div()
                                                .ml(px(6.0))
                                                .w(px(42.0))
                                                .h(px(8.0))
                                                .rounded(px(3.0))
                                                .bg(t.bg_base),
                                        ),
                                )
                                .child(
                                    // Mini sidebar + terminal area
                                    div()
                                        .flex_1()
                                        .flex()
                                        .child(
                                            div()
                                                .w(px(54.0))
                                                .h_full()
                                                .bg(t.bg_sidebar)
                                                .border_r_1()
                                                .border_color(t.border_subtle)
                                                .p(px(6.0))
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.0))
                                                .child(
                                                    div()
                                                        .w(px(36.0))
                                                        .h(px(5.0))
                                                        .rounded(px(2.0))
                                                        .bg(t.accent),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(28.0))
                                                        .h(px(4.0))
                                                        .rounded(px(2.0))
                                                        .bg(t.text_muted.opacity(0.45)),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(32.0))
                                                        .h(px(4.0))
                                                        .rounded(px(2.0))
                                                        .bg(t.text_muted.opacity(0.35)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .p(px(7.0))
                                                .flex()
                                                .flex_col()
                                                .gap(px(5.0))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.0))
                                                        .child(
                                                            div()
                                                                .w(px(22.0))
                                                                .h(px(4.5))
                                                                .rounded(px(2.0))
                                                                .bg(c(0x22c55eff)),
                                                        )
                                                        .child(
                                                            div()
                                                                .w(px(54.0))
                                                                .h(px(4.5))
                                                                .rounded(px(2.0))
                                                                .bg(t.text_primary.opacity(0.7)),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(86.0))
                                                        .h(px(4.0))
                                                        .rounded(px(2.0))
                                                        .bg(t.text_secondary.opacity(0.45)),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(3.0))
                                                        .child(
                                                            div()
                                                                .w(px(18.0))
                                                                .h(px(4.5))
                                                                .rounded(px(2.0))
                                                                .bg(t.accent),
                                                        )
                                                        .child(
                                                            div()
                                                                .w(px(2.0))
                                                                .h(px(8.0))
                                                                .bg(t.accent),
                                                        ),
                                                ),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .px(px(2.0))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.0))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.text_primary)
                                                .child(t.name),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.text_muted)
                                                .child(t.subtitle),
                                        ),
                                )
                                .child(
                                    div()
                                        .size(px(18.0))
                                        .rounded_full()
                                        .bg(if selected {
                                            p.accent
                                        } else {
                                            c(0x00000000)
                                        })
                                        .border_1()
                                        .border_color(if selected {
                                            p.accent
                                        } else {
                                            p.border_strong
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(selected, |el| {
                                            el.child(icon("icons/check.svg", 11.0, p.on_accent))
                                        }),
                                ),
                        ),
                );
            }
            theme_gallery = theme_gallery.child(row_pair);
        }

        // ---- Transfer: download directory ----
        let dl_active = self.active_input == Some(ActiveField::DownloadDir);
        let download_row = div()
            .py(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(p.text_primary)
                            .child("保存目录"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text_muted)
                            .child("留空则每次下载时弹出目录选择。修改后立即保存。"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        self.bind_input_mouse(
                            div()
                                .id("pref-download-dir-input")
                                .flex_1()
                                .min_w_0()
                                .h(px(28.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(6.0))
                                .bg(field_bg)
                                .border_1()
                                .border_color(if dl_active { p.accent } else { p.border_subtle })
                                .cursor_text()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(px(12.5))
                                .child(render_input_value(
                                    &self.download_dir_text,
                                    "~/Downloads（留空则每次下载时选择）",
                                    dl_active,
                                    false,
                                    self.cursor_blink_on,
                                    p,
                                    self.input_ime(ActiveField::DownloadDir, cx),
                                )),
                            ActiveField::DownloadDir,
                            cx,
                        ),
                    )
                    .child(
                        div()
                            .id("pref-download-dir-browse")
                            .w(px(76.0))
                            .h(px(28.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .bg(button_bg)
                            .border_1()
                            .border_color(p.border_subtle)
                            .hover(|s| s.bg(p.bg_hover))
                            .active(|s| s.opacity(0.75))
                            .cursor_pointer()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.commit_download_dir_text();
                                let rx = cx.prompt_for_paths(PathPromptOptions {
                                    files: false,
                                    directories: true,
                                    multiple: false,
                                    prompt: Some("选择下载保存目录".into()),
                                });
                                let _ = cx.spawn(async move |this, cx| {
                                    let chosen = rx
                                        .await
                                        .ok()
                                        .and_then(|r| r.ok())
                                        .flatten()
                                        .and_then(|mut v| v.pop());
                                    let _ = this.update(cx, |this, cx| {
                                        if let Some(dir) = chosen {
                                            let disp = shorten_home(&dir.to_string_lossy());
                                            this.download_dir_text = disp.clone();
                                            this.download_dir = Some(disp);
                                            this.save_prefs();
                                        }
                                        cx.notify();
                                    });
                                });
                            }))
                            .child("选择…"),
                    ),
            );

        // ---- About / update states ----
        let spinner = spinner_char(self.spinner_frame);
        let update_body: gpui::AnyElement = match &self.update_state {
            UpdateUiState::Idle => row(
                "软件更新",
                "从 GitHub Releases 获取，发布后的版本才会被发现。",
                button("update-check", "检查更新", false, false, |this, _| {
                    this.start_update_check()
                })
                .into_any_element(),
            )
            .into_any_element(),
            UpdateUiState::Checking => row(
                "软件更新",
                "正在检查更新…",
                div()
                    .text_size(px(14.0))
                    .text_color(p.accent)
                    .child(spinner)
                    .into_any_element(),
            )
            .into_any_element(),
            UpdateUiState::UpToDate => row(
                "软件更新",
                "已是最新版本。",
                button("update-check", "检查更新", false, false, |this, _| {
                    this.start_update_check()
                })
                .into_any_element(),
            )
            .into_any_element(),
            UpdateUiState::Available(info) => {
                let notes = if info.notes.trim().is_empty() {
                    "（无更新说明）".to_string()
                } else {
                    info.notes.trim().to_string()
                };
                div()
                    .h(px(189.0))
                    .px(px(14.0))
                    .py(px(14.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child(format!("发现新版本 v{}", info.version)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_muted)
                                    .child("下载后会校验 SHA-256，校验通过才替换当前程序，旧版本保留为 .bak。"),
                            ),
                    )
                    .child(div().h(px(10.0)))
                    .child(
                        div()
                            .id("settings-update-notes")
                            .h(px(72.0))
                            .overflow_y_scroll()
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(field_bg)
                            .border_1()
                            .border_color(p.border_subtle)
                            .text_size(px(12.0))
                            .text_color(p.text_secondary)
                            .child(notes),
                    )
                    .child(div().h(px(12.0)))
                    .child(
                        div().flex().child(button(
                            "update-download",
                            "下载并升级",
                            true,
                            false,
                            |this, _| this.start_update_download(),
                        )),
                    )
                    .into_any_element()
            }
            UpdateUiState::Downloading { info, done, total } => {
                let pct = if *total > 0 {
                    (*done as f64 / *total as f64 * 100.0).min(100.0)
                } else {
                    0.0
                };
                div()
                    .h(px(129.0))
                    .px(px(14.0))
                    .py(px(14.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child(format!("正在下载 v{}…", info.version)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_muted)
                                    .child("下载完成后自动校验并替换，期间请不要关闭应用。"),
                            ),
                    )
                    .child(div().h(px(14.0)))
                    .child(
                        div()
                            .w_full()
                            .h(px(6.0))
                            .rounded_full()
                            .bg(p.bg_elevated)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative((pct / 100.0) as f32))
                                    .rounded_full()
                                    .bg(p.accent),
                            ),
                    )
                    .child(div().h(px(10.0)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.5))
                            .text_color(p.text_muted)
                            .child(format!("{pct:.0}%"))
                            .child("校验通过后才会替换当前程序，旧版本保留为 .bak"),
                    )
                    .into_any_element()
            }
            UpdateUiState::ReadyToRestart { version } => row(
                "升级完成",
                &format!("v{version} 已安装，重启后生效。旧版本保留为 .bak。"),
                button("update-restart", "立即重启", true, false, |_, cx| {
                    match update::restart_app() {
                        Ok(()) => cx.quit(),
                        Err(e) => eprintln!("{e}"),
                    }
                })
                .into_any_element(),
            )
            .into_any_element(),
            UpdateUiState::Failed(msg) => div()
                .h(px(189.0))
                .px(px(14.0))
                .py(px(14.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .child("更新失败"),
                )
                .child(div().h(px(10.0)))
                .child(
                    div()
                        .id("settings-update-error")
                        .h(px(72.0))
                        .overflow_y_scroll()
                        .p(px(10.0))
                        .rounded(px(6.0))
                        .bg(field_bg)
                        .border_1()
                        .border_color(p.border_subtle)
                        .text_size(px(12.0))
                        .text_color(p.text_secondary)
                        .child(msg.clone()),
                )
                .child(div().h(px(12.0)))
                .child(
                    div().flex().child(button(
                        "update-check",
                        "重新检查",
                        false,
                        false,
                        |this, _| this.start_update_check(),
                    )),
                )
                .into_any_element(),
        };

        let make_switch = |id: &'static str,
                           on: bool,
                           on_toggle: fn(&mut Self)| {
            div()
                .id(id)
                .w(px(38.0))
                .h(px(22.0))
                .rounded_full()
                .bg(if on { mono_ink } else { track_off })
                .cursor_pointer()
                .flex_shrink_0()
                .flex()
                .items_center()
                .px(px(3.0))
                .justify_end()
                .when(!on, |el| el.justify_start())
                .on_click(cx.listener(move |this, _, _, cx| {
                    on_toggle(this);
                    this.save_prefs();
                    cx.notify();
                }))
                .child(
                    div()
                        .size(px(16.0))
                        .rounded_full()
                        .bg(if on { mono_on_ink } else { c(0xffffffff) })
                        .shadow_sm(),
                )
        };

        let highlight_switch = make_switch(
            "pref-highlight-switch",
            self.highlight_enabled,
            |this| this.highlight_enabled = !this.highlight_enabled,
        );
        let logging_switch = make_switch(
            "pref-logging-switch",
            self.session_logging,
            |this| this.session_logging = !this.session_logging,
        );
        let strict_hk_switch = make_switch(
            "pref-strict-hk-switch",
            self.strict_host_key,
            |this| this.strict_host_key = !this.strict_host_key,
        );
        let known_hosts_count = load_known_hosts().len();

        // ---- Section content ----
        let content_body: gpui::AnyElement = match self.settings_section {
            SettingsSection::General => div()
                .flex()
                .flex_col()
                .gap(px(22.0))
                .child(group(
                    Some("主机显示"),
                    ip_rows.into_any_element(),
                    None,
                ))
                .child(group(
                    Some("SSH 配置与安全"),
                    div()
                        .flex()
                        .flex_col()
                        .child(row(
                            "同步本地 SSH 配置",
                            "从 ~/.ssh/config 导入新主机（支持 ProxyJump，不覆盖已有项）。",
                            button("pref-sync-ssh", "立即同步", false, false, |this, _| {
                                this.import_from_ssh_config();
                            })
                            .into_any_element(),
                        ))
                        .child(divider())
                        .child(row(
                            "严格主机指纹校验（known_hosts）",
                            &format!(
                                "已信任 {known_hosts_count} 台主机指纹，指纹变更时自动拦截防中间人攻击。"
                            ),
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(button(
                                    "pref-clear-kh",
                                    "清空指纹",
                                    false,
                                    false,
                                    |this, _| {
                                        let _ = clear_known_hosts();
                                        this.show_toast("已清空所有已知主机指纹".to_string());
                                    },
                                ))
                                .child(strict_hk_switch)
                                .into_any_element(),
                        ))
                        .child(divider())
                        .child(row(
                            "自动保存会话日志",
                            "将终端输出自动落盘至 weshell/logs/ 目录。",
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(button(
                                    "pref-open-logs",
                                    "打开目录",
                                    false,
                                    false,
                                    |_, _| {
                                        let dir = session_logs_dir();
                                        let _ = std::fs::create_dir_all(&dir);
                                        #[cfg(target_os = "macos")]
                                        let _ = std::process::Command::new("open").arg(&dir).spawn();
                                    },
                                ))
                                .child(logging_switch)
                                .into_any_element(),
                        ))
                        .into_any_element(),
                    Some("密码默认存入 macOS 钥匙串（非 macOS 平台采用本地加密保险库），绝不明文落盘。"),
                ))
                .into_any_element(),
            SettingsSection::Appearance => div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(theme_gallery)
                .child(
                    div()
                        .pl(px(2.0))
                        .text_size(px(11.5))
                        .text_color(p.text_muted)
                        .child("同时应用于终端配色，切换后立即生效。"),
                )
                .into_any_element(),
            SettingsSection::Terminal => {
                let preview_cursor = match self.cursor_style {
                    CursorStyle::Beam => div()
                        .w(px(2.0))
                        .h(px(self.font_size_px * 1.25))
                        .rounded(px(1.0))
                        .bg(p.accent),
                    CursorStyle::Block => div()
                        .w(px(self.font_size_px * 0.62))
                        .h(px(self.font_size_px * 1.25))
                        .rounded(px(1.5))
                        .bg(p.accent.opacity(0.85)),
                    CursorStyle::Underline => div()
                        .w(px(self.font_size_px * 0.62))
                        .h(px(2.0))
                        .mt(px(self.font_size_px * 1.05))
                        .bg(p.accent),
                };

                let terminal_preview = div()
                    .rounded(px(10.0))
                    .overflow_hidden()
                    .bg(p.bg_base)
                    .border_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(26.0))
                            .px(px(12.0))
                            .bg(p.bg_titlebar)
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(div().size(px(8.0)).rounded_full().bg(c(0xff5f57ff)))
                                    .child(div().size(px(8.0)).rounded_full().bg(c(0xfebc2eff)))
                                    .child(div().size(px(8.0)).rounded_full().bg(c(0x28c840ff))),
                            )
                            .child(
                                div()
                                    .font_family(self.font_family.clone())
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child(format!(
                                        "实时预览 · {} {}px",
                                        self.font_family, self.font_size_px
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(12.0))
                            .font_family(self.font_family.clone())
                            .text_size(px(self.font_size_px))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(div().text_color(c(0x22c55eff)).child("user@weshell"))
                                    .child(div().text_color(p.accent).child("~/app"))
                                    .child(div().text_color(p.text_primary).child("$ ls -la")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(14.0))
                                    .child(div().text_color(p.accent).child("src/"))
                                    .child(div().text_color(p.text_primary).child("Cargo.toml"))
                                    .child(div().text_color(p.text_muted).child("README.md")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(div().text_color(c(0x22c55eff)).child("user@weshell"))
                                    .child(div().text_color(p.text_primary).child("$"))
                                    .child(preview_cursor),
                            ),
                    );

                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .child(terminal_preview)
                    .child(group(
                        Some("字体与光标"),
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .py(px(12.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .text_color(p.text_primary)
                                                    .child("字体样式"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_muted)
                                                    .child("所有终端会话即时生效"),
                                            ),
                                    )
                                    .child(font_family_row),
                            )
                            .child(divider())
                            .child(row(
                                "字号",
                                "支持 ⌘+ / ⌘- / ⌘0 或双指缩放（10–28 px）。",
                                size_row.into_any_element(),
                            ))
                            .child(divider())
                            .child(row(
                                "光标样式",
                                "组字期间自动变为竖线。",
                                cursor_row.into_any_element(),
                            ))
                            .child(divider())
                            .child(row(
                                "关键词高亮集",
                                "自动着色 ERROR / FATAL / Exception / WARN / SUCCESS 等运维日志关键词。",
                                highlight_switch.into_any_element(),
                            ))
                            .into_any_element(),
                        None,
                    ))
                    .child(group(
                        Some("鼠标与剪贴板"),
                        div()
                            .flex()
                            .flex_col()
                            .child(row(
                                "选中即自动复制",
                                "拖选或双击选词松手后自动复制到剪贴板（iTerm2 / Xshell 风格）。",
                                make_switch(
                                    "pref-copy-on-select",
                                    self.copy_on_select,
                                    |this| this.copy_on_select = !this.copy_on_select,
                                )
                                .into_any_element(),
                            ))
                            .child(divider())
                            .child(row(
                                "终端输入联想补全",
                                "行内灰色虚字实时联想历史命令、当前会话上下文与目录路径（按 Tab 或 → 一键补全，⌥→ 逐词补全）。",
                                make_switch(
                                    "pref-autosuggest",
                                    self.autosuggest_enabled,
                                    |this| this.autosuggest_enabled = !this.autosuggest_enabled,
                                )
                                .into_any_element(),
                            ))
                            .child(divider())
                            .child(row(
                                "终端右键行为",
                                "弹出菜单，或使用 Xshell/PuTTY 经典模式（有选区复制、无选区粘贴）。",
                                seg_control(
                                    "settings-seg-right-click",
                                    if self.right_click_mode == RightClickMode::Menu {
                                        0
                                    } else {
                                        1
                                    },
                                    96.0,
                                    vec![
                                        seg_item(
                                            "pref-rc-menu".to_string(),
                                            "弹出菜单".to_string(),
                                            96.0,
                                            self.right_click_mode == RightClickMode::Menu,
                                            Box::new(|this: &mut Self, _| {
                                                this.right_click_mode = RightClickMode::Menu;
                                                this.save_prefs();
                                            }),
                                        )
                                        .into_any_element(),
                                        seg_item(
                                            "pref-rc-smart".to_string(),
                                            "智能复制/粘贴".to_string(),
                                            96.0,
                                            self.right_click_mode == RightClickMode::SmartCopyPaste,
                                            Box::new(|this: &mut Self, _| {
                                                this.right_click_mode =
                                                    RightClickMode::SmartCopyPaste;
                                                this.save_prefs();
                                            }),
                                        )
                                        .into_any_element(),
                                    ],
                                )
                                .into_any_element(),
                            ))
                            .into_any_element(),
                        None,
                    ))
                    .child({
                        let total_items = self.context_menu_items.len();
                        let mut menu_rows = div().flex().flex_col();
                        for (idx, item) in self.context_menu_items.iter().enumerate() {
                            if idx > 0 {
                                menu_rows = menu_rows.child(divider());
                            }
                            let enabled = item.enabled;
                            let label = item.action.label();
                            let item_icon = match item.action {
                                ContextMenuAction::Copy => "icons/file.svg",
                                ContextMenuAction::Paste => "icons/terminal.svg",
                                ContextMenuAction::Find => "icons/search.svg",
                                ContextMenuAction::FinderMode => "icons/folder-open.svg",
                                ContextMenuAction::OpenUrl => "icons/info.svg",
                                ContextMenuAction::SelectAll => "icons/search.svg",
                                ContextMenuAction::ClearScreen => "icons/refresh-cw.svg",
                                ContextMenuAction::SplitRight => "icons/columns-2.svg",
                                ContextMenuAction::SplitDown => "icons/panel-left.svg",
                                ContextMenuAction::ClosePane => "icons/x.svg",
                            };
                            menu_rows = menu_rows.child(
                                div()
                                    .py(px(9.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .rounded(px(5.0))
                                                    .bg(seg_track_bg)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_muted)
                                                    .child(format!("{}", idx + 1)),
                                            )
                                            .child(icon(
                                                item_icon,
                                                13.5,
                                                if enabled { p.text_primary } else { p.text_muted },
                                            ))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(if enabled {
                                                        FontWeight::MEDIUM
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(if enabled {
                                                        p.text_primary
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .child(label),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ctx-ord-up-{idx}"
                                                    )))
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded(px(5.0))
                                                    .bg(p.bg_base)
                                                    .border_1()
                                                    .border_color(p.border_subtle)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(11.0))
                                                    .text_color(if idx > 0 {
                                                        p.text_secondary
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .when(idx > 0, |el| {
                                                        el.cursor_pointer()
                                                            .hover(|s| s.bg(p.bg_hover))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if idx > 0
                                                                        && idx
                                                                            < this
                                                                                .context_menu_items
                                                                                .len()
                                                                    {
                                                                        this.context_menu_items
                                                                            .swap(idx - 1, idx);
                                                                        this.save_prefs();
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                    })
                                                    .child("↑"),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ctx-ord-dn-{idx}"
                                                    )))
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded(px(5.0))
                                                    .bg(p.bg_base)
                                                    .border_1()
                                                    .border_color(p.border_subtle)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(11.0))
                                                    .text_color(if idx + 1 < total_items {
                                                        p.text_secondary
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .when(idx + 1 < total_items, |el| {
                                                        el.cursor_pointer()
                                                            .hover(|s| s.bg(p.bg_hover))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if idx + 1
                                                                        < this
                                                                            .context_menu_items
                                                                            .len()
                                                                    {
                                                                        this.context_menu_items
                                                                            .swap(idx, idx + 1);
                                                                        this.save_prefs();
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                    })
                                                    .child("↓"),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ctx-ord-tog-{idx}"
                                                    )))
                                                    .w(px(34.0))
                                                    .h(px(20.0))
                                                    .p(px(2.5))
                                                    .rounded(px(999.0))
                                                    .bg(if enabled { mono_ink } else { track_off })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .when(enabled, |el| el.justify_end())
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if let Some(it) = this
                                                                .context_menu_items
                                                                .get_mut(idx)
                                                            {
                                                                it.enabled = !it.enabled;
                                                                this.save_prefs();
                                                                cx.notify();
                                                            }
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .w(px(14.0))
                                                            .h(px(14.0))
                                                            .rounded(px(999.0))
                                                            .bg(if enabled {
                                                                mono_on_ink
                                                            } else {
                                                                c(0xffffffff)
                                                            }),
                                                    ),
                                            ),
                                    ),
                            );
                        }
                        menu_rows = menu_rows.child(divider()).child(
                            div()
                                .py(px(10.0))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.text_muted)
                                        .child("点击 ↑ / ↓ 调整菜单顺序，开关控制显示"),
                                )
                                .child(
                                    div()
                                        .id("ctx-ord-reset")
                                        .px_2()
                                        .py(px(3.0))
                                        .rounded(px(5.0))
                                        .bg(p.bg_base)
                                        .border_1()
                                        .border_color(p.border_subtle)
                                        .hover(|s| s.bg(p.bg_hover))
                                        .cursor_pointer()
                                        .text_size(px(11.0))
                                        .text_color(p.text_secondary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.context_menu_items = default_context_menu_items();
                                            this.save_prefs();
                                            this.show_toast("已恢复默认右键菜单".to_string());
                                            cx.notify();
                                        }))
                                        .child("恢复默认"),
                                ),
                        );
                        group(Some("右键菜单自定义与排序"), menu_rows.into_any_element(), None)
                    })
                    .into_any_element()
            }
            SettingsSection::FileManager => div()
                .flex()
                .flex_col()
                .gap(px(22.0))
                .child(group(
                    Some("抽屉"),
                    row(
                        "停靠位置",
                        "停靠在终端右侧或下方。",
                        drawer_row.into_any_element(),
                    )
                    .into_any_element(),
                    None,
                ))
                .child(group(
                    Some("本地文件"),
                    row(
                        "本地文件浏览",
                        "在抽屉中浏览本地文件，方便拖拽上传。",
                        local_switch.into_any_element(),
                    )
                    .into_any_element(),
                    Some("关闭后只显示服务器文件。"),
                ))
                .into_any_element(),
            SettingsSection::Transfer => div()
                .flex()
                .flex_col()
                .gap(px(22.0))
                .child(group(Some("下载"), download_row.into_any_element(), None))
                .child(group(
                    Some("记录"),
                    row(
                        "传输历史",
                        "上传与下载的历史记录。",
                        button("pref-clear-history", "清空记录", false, true, |this, _| {
                            this.sftp.history.clear();
                            let _ = save_transfer_history(&this.sftp.history);
                            this.show_toast("已清空全部传输记录".to_string());
                        })
                        .into_any_element(),
                    )
                    .into_any_element(),
                    Some("清空不影响正在进行的传输。"),
                ))
                .into_any_element(),
            SettingsSection::Shortcuts => {
                let shortcuts: &[(&str, &str, &str)] = &[
                    ("终端日志搜索", "全量滚动历史实时检索，支持大小写与正则", if cfg!(target_os = "macos") { "⌘ F" } else { "Ctrl+Shift+F" }),
                    ("下一个 / 上一个搜索结果", "在匹配项间快速跳转并居中滚动", if cfg!(target_os = "macos") { "Enter / ⇧Enter" } else { "Enter / Shift+Enter" }),
                    ("快速切换主机面板", "模糊搜索并一键连接任意主机", if cfg!(target_os = "macos") { "⌘ P" } else { "Ctrl+P" }),
                    ("新建本地终端", "打开一个新的本地 Shell 标签页", if cfg!(target_os = "macos") { "⌘ T" } else { "Ctrl+T" }),
                    ("关闭当前标签页", "关闭当前活动会话", if cfg!(target_os = "macos") { "⌘ W" } else { "Ctrl+W" }),
                    ("切换侧边栏", "显示或隐藏会话与命令片段面板", if cfg!(target_os = "macos") { "⌘ B" } else { "Ctrl+B" }),
                    ("批量广播命令", "向当前标签页所有分屏同步发送命令", if cfg!(target_os = "macos") { "⇧ ⌘ I" } else { "Ctrl+Shift+I" }),
                    ("缩放终端字号", "放大 / 缩小 / 恢复默认字号", if cfg!(target_os = "macos") { "⌘ + / - / 0" } else { "Ctrl + / - / 0" }),
                    ("打开设置", "打开或关闭全局偏好设置", if cfg!(target_os = "macos") { "⌘ ," } else { "Ctrl+," }),
                    ("切换全屏", "进入或退出窗口全屏模式", if cfg!(target_os = "macos") { "⌃ ⌘ F" } else { "F11" }),
                ];
                let mut rows = div().flex().flex_col();
                for (i, &(name, desc, keys)) in shortcuts.iter().enumerate() {
                    if i > 0 {
                        rows = rows.child(divider());
                    }
                    rows = rows.child(row(
                        name,
                        desc,
                        div()
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(6.0))
                            .bg(seg_track_bg)
                            .border_1()
                            .border_color(p.border_subtle)
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .child(keys)
                            .into_any_element(),
                    ));
                }
                group(Some("全局与终端快捷键"), rows.into_any_element(), None)
            }
            SettingsSection::About => div()
                .flex()
                .flex_col()
                .gap(px(22.0))
                .child(
                    // App identity, centred cleanly.
                    div()
                        .h(px(116.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .size(px(52.0))
                                .rounded(px(13.0))
                                .bg(seg_track_bg)
                                .border_1()
                                .border_color(p.border_subtle)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon("icons/terminal.svg", 26.0, p.text_primary)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_size(px(18.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_primary)
                                        .child("WeShell"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(p.text_muted)
                                        .child(format!("版本 v{CURRENT_VERSION}")),
                                ),
                        ),
                )
                .child(group(Some("软件更新"), update_body, None))
                .into_any_element(),
        };

        // ---- Left sidebar navigation (monochrome neutral active pill) ----
        let mut nav = div().flex().flex_col().gap(px(2.0));
        for (sec, label, icon_path) in sections {
            let selected = self.settings_section == sec;
            nav = nav.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{label}")))
                    .mx(px(10.0))
                    .h(px(32.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .rounded(px(7.0))
                    .when(selected, |el| {
                        el.bg(nav_active_bg)
                            .border_1()
                            .border_color(p.border_subtle)
                            .shadow_xs()
                    })
                    .when(!selected, |el| el.hover(|s| s.bg(p.bg_hover)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.commit_download_dir_text();
                        this.settings_section = sec;
                        cx.notify();
                    }))
                    .child(icon(
                        icon_path,
                        14.5,
                        if selected { p.text_primary } else { p.text_muted },
                    ))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if selected {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if selected {
                                p.text_primary
                            } else {
                                p.text_secondary
                            })
                            .child(label),
                    ),
            );
        }

        let sidebar = div()
            .w(px(172.0))
            .flex_shrink_0()
            .bg(p.bg_sidebar)
            .rounded_bl(px(11.0))
            .border_r_1()
            .border_color(p.border_subtle)
            .pt(px(12.0))
            .pb(px(10.0))
            .flex()
            .flex_col()
            .child(nav)
            .child(div().flex_1())
            .child(div().mx(px(14.0)).h(px(1.0)).bg(p.border_subtle))
            .child(div().h(px(8.0)))
            .child(
                div()
                    .id("settings-reset-prefs")
                    .mx(px(10.0))
                    .h(px(30.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .rounded(px(7.0))
                    .hover(|s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.75))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.reset_prefs_confirm = true;
                        cx.notify();
                    }))
                    .child(icon("icons/refresh-cw.svg", 13.0, p.text_muted))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(p.text_muted)
                            .child("恢复默认设置"),
                    ),
            );

        // Unified compact 44px top header bar (WePost / Linear aesthetic).
        let top_bar = div()
            .h(px(44.0))
            .flex_shrink_0()
            .px(px(18.0))
            .bg(content_bg)
            .rounded_tl(px(11.0))
            .rounded_tr(px(11.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("设置"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(p.text_muted)
                            .child(format!("· {section_title}")),
                    ),
            )
            .child(
                div()
                    .id("settings-close")
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(p.bg_hover))
                    .active(|s| s.opacity(0.75))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_settings();
                        cx.notify();
                    }))
                    .child(icon("icons/x.svg", 13.0, p.text_muted)),
            );

        let content = div()
            .id("settings-content-scroll")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(content_bg)
            .rounded_br(px(11.0))
            .overflow_y_scroll()
            .px(px(28.0))
            .pt(px(20.0))
            .pb(px(28.0))
            .child(content_body);

        swallow_mouse_events(
            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .bg(c(0x00000038))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_settings();
                    cx.notify();
                })),
        )
        .with_spring(
            "settings-backdrop-fade",
            SpringAnimation::new(SLIDE_SPRING).to(fade_target).from(0.0),
            |el, v: f32| el.opacity(v.clamp(0.0, 1.0)),
        )
        .child(
            swallow_mouse_events(
                div()
                    .id("settings-sheet")
                    .w(px(820.0))
                    .h(px(560.0))
                    .rounded(px(12.0))
                    .bg(content_bg)
                    .border_1()
                    .border_color(if p.is_light {
                        c(0x00000024)
                    } else {
                        c(0xffffff1c)
                    })
                    .shadow(vec![
                        gpui::BoxShadow {
                            color: gpui::hsla(0.0, 0.0, 0.0, if p.is_light { 0.10 } else { 0.35 }),
                            offset: point(px(0.0), px(2.0)),
                            blur_radius: px(8.0),
                            spread_radius: px(0.0),
                            inset: false,
                        },
                        gpui::BoxShadow {
                            color: gpui::hsla(0.0, 0.0, 0.0, if p.is_light { 0.22 } else { 0.55 }),
                            offset: point(px(0.0), px(22.0)),
                            blur_radius: px(56.0),
                            spread_radius: px(-8.0),
                            inset: false,
                        },
                    ])
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(top_bar)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .child(sidebar)
                            .child(content),
                    ),
            )
            .with_spring(
                "settings-sheet-fade",
                SpringAnimation::new(SLIDE_SPRING).to(fade_target).from(0.0),
                |el, v: f32| {
                    let t = if v >= 0.995 {
                        1.0
                    } else if v <= 0.005 {
                        0.0
                    } else {
                        v
                    };
                    let dy = ((1.0 - t) * 14.0).round();
                    el.opacity(t).mt(px(dy))
                },
            ),
        )
    }

    fn render_pane_node(
        &self,
        node: &PaneNode,
        tab_idx: usize,
        active_pane_id: &str,
        multi_pane: bool,
        path: &[bool],
        extent_w: f32,
        extent_h: f32,
        p: AppTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match node {
            PaneNode::Empty => div().flex_1().into_any_element(),
            PaneNode::Leaf(pane) => {
                let pane_id = pane.id.clone();
                let pane_id_down = pane_id.clone();
                let pane_id_move = pane_id.clone();
                let pane_id_up = pane_id.clone();
                let pane_id_scroll = pane_id.clone();
                let pane_id_close = pane_id.clone();
                let pane_id_cancel = pane_id.clone();
                let pane_id_hover = pane_id.clone();
                let pane_id_hover_local = pane_id.clone();
                let is_active_pane = pane.id == active_pane_id;
                let connecting = pane.is_connecting();
                let conn_state = pane.conn_state.clone();
                let backend_for_banner = pane.backend.clone();
                let pane_id_banner = pane_id.clone();
                let drop_hover_here =
                    self.drop_hover == Some(DropTarget::Terminal(pane_id.clone()));
                let portal_burst_here = self
                    .portal_burst
                    .as_ref()
                    .filter(|(t, _, _)| *t == DropTarget::Terminal(pane_id.clone()))
                    .map(|(_, pos, at)| (*pos, (at.elapsed().as_secs_f32() / 0.42).min(1.0)));
                let pane_id_drop_ext = pane_id.clone();
                let pane_id_drop_local = pane_id.clone();
                // Show THIS pane's own live working directory (e.g. `~` vs `/opt`),
                // never leaking a sibling pane's directory.
                let drop_dir = pane
                    .prompt_cwd()
                    .map(|c| Self::display_remote_dir(&c))
                    .unwrap_or_else(|| {
                        if pane.profile.kind == SessionKind::Ssh {
                            "~".to_string()
                        } else {
                            Self::display_remote_dir(&self.sftp.current_path)
                        }
                    });
                // Pane title for the title bar (same rule as the tab
                // strip: live terminal title, else the profile name).
                let pane_title = pane
                    .engine
                    .lock()
                    .ok()
                    .and_then(|e| e.snapshot(self.theme_id).title)
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| pane.profile.name.clone());
                // Drop highlights for the two internal drags.
                let pane_drop_here = self
                    .pane_drop_target
                    .clone()
                    .filter(|(id, _)| id == &pane.id);
                let tab_drop_here = self
                    .tab_drop_target
                    .clone()
                    .filter(|(id, _)| id == &pane.id);
                let pane_id_swap = pane_id.clone();
                let _pane_id_swap_drop = pane_id.clone();
                let pane_id_tab_move = pane_id.clone();
                let pane_id_tab_drop = pane_id.clone();
                let pane_id_drag = pane_id.clone();
                let pane_id_right = pane_id.clone();
                let pane_title_drag = pane_title.clone();

                // IME: the canvas registers the app's input handler
                // only for the active pane while no overlay / input box
                // is active; the marked text is painted at the cursor
                // cell (terminal_view.rs). Both are decided here, per
                // frame, so a stale composition can never be registered
                // or painted in the wrong pane.
                let ime_enabled = is_active_pane && self.terminal_ime_allowed();
                let marked_text = if is_active_pane {
                    self.term_marked_for_active_pane().map(|s| s.to_string())
                } else {
                    None
                };

                let ghost_suffix = if is_active_pane
                    && self.autosuggest_enabled
                    && !self.term_search_open
                    && !self.any_overlay_open()
                    && self.active_input.is_none()
                    && !self.pane_finders.contains_key(&pane.id)
                {
                    self.active_ghost_suffix(pane)
                } else {
                    None
                };

                let canvas = TerminalCanvasElement {
                    engine: pane.engine.clone(),
                    backend: pane.backend.clone(),
                    focus_handle: self.focus_handle.clone(),
                    selection: pane.selection,
                    last_bounds: pane.last_bounds.clone(),
                    theme_id: self.theme_id,
                    font_size_px: self.font_size_px,
                    font_family: self.font_family.clone(),
                    cursor_style: self.cursor_style,
                    is_active_pane,
                    cursor_blink_on: self.cursor_blink_on,
                    app: cx.entity(),
                    marked_text,
                    ime_enabled,
                    vi_search_term: pane.vi_search_term.clone(),
                    search_matches: if is_active_pane && self.term_search_open {
                        self.term_search_matches.clone()
                    } else {
                        Vec::new()
                    },
                    active_search_match: if is_active_pane
                        && self.term_search_open
                        && !self.term_search_matches.is_empty()
                    {
                        Some(self.term_search_idx)
                    } else {
                        None
                    },
                    highlight_rules: if self.highlight_enabled {
                        self.highlight_rules.clone()
                    } else {
                        Vec::new()
                    },
                    ghost_suffix,
                };

                div()
                    .id(SharedString::from(format!("pane-{}", pane.id)))
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .when(multi_pane && pane_drop_here.is_some(), |el| {
                        el.border_1().border_color(p.accent)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            // A modal / menu above the terminal owns
                            // the mouse: never start a selection (or
                            // steal focus) through it.
                            if this.any_overlay_open() {
                                return;
                            }
                            this.active_input = None;
                            // Clicking cancels any live composition
                            // (macOS discards marked text on click).
                            this.ime.clear_all();
                            this.focus_handle.focus(window, cx);
                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                g.active_pane_id = pane_id_down.clone();
                                if let Some(t) = g.root.find_mut(&pane_id_down) {
                                    // Clicks on the pane title bar (above
                                    // the canvas) must not start a
                                    // terminal selection: pixel_to_cell
                                    // clamps them to (0,0), so a drag
                                    // from the title bar would paint a
                                    // selection from the top line. The
                                    // title bar is the pane-drag handle,
                                    // not text.
                                    let in_canvas = t
                                        .last_bounds
                                        .lock()
                                        .ok()
                                        .and_then(|g| *g)
                                        .map(|(b, _, _)| {
                                            ev.position.x >= b.left()
                                                && ev.position.x < b.right()
                                                && ev.position.y >= b.top()
                                                && ev.position.y < b.bottom()
                                        })
                                        .unwrap_or(true);
                                    if in_canvas {
                                        handle_mouse_down(t, ev);
                                    }
                                }
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            if this.any_overlay_open() {
                                return;
                            }
                            cx.stop_propagation();
                            this.active_input = None;
                            this.focus_handle.focus(window, cx);
                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                g.active_pane_id = pane_id_right.clone();
                                if this.right_click_mode == RightClickMode::SmartCopyPaste {
                                    if let Some(t) = g.root.find_mut(&pane_id_right) {
                                        if let Some(text) = copy_selection_text(t) {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                            t.selection = None;
                                            this.show_toast("已复制到剪贴板".to_string());
                                        } else if let Some(text) = cx
                                            .read_from_clipboard()
                                            .and_then(|item| item.text())
                                        {
                                            paste_clipboard_to_tab(t, &text);
                                        }
                                    }
                                    cx.notify();
                                    return;
                                }
                                let multi = g.root.count() > 1;
                                let (has_selection, clicked_url) = g
                                    .root
                                    .find(&pane_id_right)
                                    .map(|t| {
                                        (
                                            copy_selection_text(t).is_some(),
                                            url_at_position(t, ev.position),
                                        )
                                    })
                                    .unwrap_or((false, None));
                                this.context_menu = Some(ContextMenuState {
                                    target: ContextTarget::TerminalPane {
                                        tab_idx,
                                        pane_id: pane_id_right.clone(),
                                        has_selection,
                                        clicked_url,
                                        multi_pane: multi,
                                    },
                                    x: ev.position.x,
                                    y: ev.position.y,
                                });
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                        if this.any_overlay_open() {
                            // An overlay opened mid-drag: end the
                            // selection instead of extending it
                            // behind the modal.
                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                if let Some(t) = g.root.find_mut(&pane_id_move) {
                                    t.selecting = false;
                                }
                            }
                            return;
                        }
                        if let Some(g) = this.tabs.get_mut(tab_idx) {
                            if let Some(t) = g.root.find_mut(&pane_id_move) {
                                if t.selecting {
                                    handle_mouse_move(t, ev);
                                    cx.notify();
                                }
                            }
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                            if this.any_overlay_open() {
                                if let Some(g) = this.tabs.get_mut(tab_idx) {
                                    if let Some(t) = g.root.find_mut(&pane_id_up) {
                                        t.selecting = false;
                                    }
                                }
                                return;
                            }
                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                if let Some(t) = g.root.find_mut(&pane_id_up) {
                                    handle_mouse_up(t, ev);
                                    if this.copy_on_select {
                                        if let Some(text) = copy_selection_text(t) {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                            this.show_toast("已自动复制".to_string());
                                        }
                                    }
                                    cx.notify();
                                }
                            }
                        }),
                    )
                    .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                        if this.any_overlay_open() {
                            return;
                        }
                        if let Some(g) = this.tabs.get_mut(tab_idx) {
                            if let Some(t) = g.root.find_mut(&pane_id_scroll) {
                                handle_scroll_wheel(t, ev);
                                cx.notify();
                            }
                        }
                    }))
                    .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                        if this.any_overlay_open() {
                            cx.stop_propagation();
                            return;
                        }
                        let is_ssh = this
                            .tabs
                            .get(tab_idx)
                            .and_then(|g| g.root.find(&pane_id_hover))
                            .is_some_and(|p| p.profile.kind == SessionKind::Ssh);
                        if !is_ssh {
                            return;
                        }
                        let target = DropTarget::Terminal(pane_id_hover.clone());
                        if !event.bounds.contains(&event.event.position) {
                            if this.drop_hover == Some(target) {
                                this.drop_hover = None;
                                this.drop_cursor_pos = None;
                                cx.notify();
                            }
                            return;
                        }
                        let local = point(
                            event.event.position.x - event.bounds.origin.x,
                            event.event.position.y - event.bounds.origin.y,
                        );
                        this.drop_hover = Some(target);
                        this.drop_cursor_pos = Some(local);
                        cx.notify();
                        cx.stop_propagation();
                    }))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                        if this.any_overlay_open() {
                            return;
                        }
                        let pos = this.drop_cursor_pos.take();
                        this.drop_hover = None;
                        this.portal_burst = Some((
                            DropTarget::Terminal(pane_id_drop_ext.clone()),
                            pos,
                            Instant::now(),
                        ));
                        this.handle_dropped_paths_for_pane(
                            tab_idx,
                            &pane_id_drop_ext,
                            paths.paths().to_vec(),
                        );
                        cx.notify();
                    }))
                    // Internal drag from a local file browser: only activate
                    // the spacetime portal vortex on SSH panes (dropping back
                    // onto a local pane silently cancels with zero toast).
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DragLocalFile>, _, cx| {
                            if this.any_overlay_open() {
                                cx.stop_propagation();
                                return;
                            }
                            let is_ssh = this
                                .tabs
                                .get(tab_idx)
                                .and_then(|g| g.root.find(&pane_id_hover_local))
                                .is_some_and(|p| p.profile.kind == SessionKind::Ssh);
                            if !is_ssh {
                                return;
                            }
                            let target = DropTarget::Terminal(pane_id_hover_local.clone());
                            if !event.bounds.contains(&event.event.position) {
                                if this.drop_hover == Some(target) {
                                    this.drop_hover = None;
                                    this.drop_cursor_pos = None;
                                    cx.notify();
                                }
                                return;
                            }
                            let local = point(
                                event.event.position.x - event.bounds.origin.x,
                                event.event.position.y - event.bounds.origin.y,
                            );
                            this.drop_hover = Some(target);
                            this.drop_cursor_pos = Some(local);
                            cx.notify();
                            cx.stop_propagation();
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &DragLocalFile, _, cx| {
                        if this.any_overlay_open() {
                            return;
                        }
                        let is_ssh = this
                            .tabs
                            .get(tab_idx)
                            .and_then(|g| g.root.find(&pane_id_drop_local))
                            .is_some_and(|p| p.profile.kind == SessionKind::Ssh);
                        if !is_ssh {
                            this.drop_hover = None;
                            this.drop_cursor_pos = None;
                            cx.notify();
                            return;
                        }
                        let pos = this.drop_cursor_pos.take();
                        this.drop_hover = None;
                        this.portal_burst = Some((
                            DropTarget::Terminal(pane_id_drop_local.clone()),
                            pos,
                            Instant::now(),
                        ));
                        this.handle_dropped_paths_for_pane(
                            tab_idx,
                            &pane_id_drop_local,
                            vec![drag.path.clone()],
                        );
                        cx.notify();
                    }))
                    // Internal drag from a remote Finder pane onto either:
                    // 1) a Local Terminal pane -> download into that terminal's cwd
                    // 2) a DIFFERENT Remote SSH Terminal pane -> direct server-to-server relay!
                    .on_drag_move(cx.listener({
                        let pid = pane_id.clone();
                        move |this, event: &DragMoveEvent<DragRemoteFile>, _, cx| {
                            if this.any_overlay_open() {
                                cx.stop_propagation();
                                return;
                            }
                            let drag = event.drag(cx);
                            if drag.source_pane_id == pid {
                                return;
                            }
                            let accepts = this
                                .tabs
                                .get(tab_idx)
                                .and_then(|g| g.root.find(&pid))
                                .is_some_and(|p| {
                                    matches!(
                                        p.profile.kind,
                                        SessionKind::LocalShell | SessionKind::Ssh
                                    )
                                });
                            if !accepts {
                                return;
                            }
                            let target = DropTarget::Terminal(pid.clone());
                            if !event.bounds.contains(&event.event.position) {
                                if this.drop_hover == Some(target) {
                                    this.drop_hover = None;
                                    this.drop_cursor_pos = None;
                                    cx.notify();
                                }
                                return;
                            }
                            let local = point(
                                event.event.position.x - event.bounds.origin.x,
                                event.event.position.y - event.bounds.origin.y,
                            );
                            this.drop_hover = Some(target);
                            this.drop_cursor_pos = Some(local);
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }))
                    .on_drop(cx.listener({
                        let pid = pane_id.clone();
                        move |this, drag: &DragRemoteFile, _, cx| {
                            if this.any_overlay_open() || drag.source_pane_id == pid {
                                return;
                            }
                            let pane_kind = this
                                .tabs
                                .get(tab_idx)
                                .and_then(|g| g.root.find(&pid))
                                .map(|p| p.profile.kind.clone());
                            let pos = this.drop_cursor_pos.take();
                            this.drop_hover = None;
                            match pane_kind {
                                Some(SessionKind::LocalShell) => {
                                    let dest_dir = this
                                        .tabs
                                        .get(tab_idx)
                                        .and_then(|g| g.root.find(&pid))
                                        .and_then(|p| p.prompt_cwd())
                                        .map(|c| expand_tilde_path(&c))
                                        .filter(|dir| dir.is_dir())
                                        .or_else(dirs::home_dir)
                                        .unwrap_or_else(|| PathBuf::from("."));
                                    this.portal_burst = Some((
                                        DropTarget::Terminal(pid.clone()),
                                        pos,
                                        Instant::now(),
                                    ));
                                    if let Some(prof) =
                                        this.pane_ssh_profile(tab_idx, &drag.source_pane_id)
                                    {
                                        let local_target = dest_dir.join(&drag.name);
                                        if drag.is_dir {
                                            this.start_sftp_download_dir(
                                                prof,
                                                drag.remote_path.clone(),
                                                local_target,
                                            );
                                            this.show_toast(format!(
                                                "开始下载文件夹 {}",
                                                drag.name
                                            ));
                                        } else {
                                            this.queue_download_with_check(
                                                prof,
                                                drag.remote_path.clone(),
                                                local_target,
                                                drag.name.clone(),
                                            );
                                        }
                                    }
                                }
                                Some(SessionKind::Ssh) => {
                                    this.portal_burst = Some((
                                        DropTarget::Terminal(pid.clone()),
                                        pos,
                                        Instant::now(),
                                    ));
                                    if let (Some(src_prof), Some(dst_prof)) = (
                                        this.pane_ssh_profile(tab_idx, &drag.source_pane_id),
                                        this.pane_ssh_profile(tab_idx, &pid),
                                    ) {
                                        let dst_dir = this
                                            .tabs
                                            .get(tab_idx)
                                            .and_then(|g| g.root.find(&pid))
                                            .and_then(|p| p.prompt_cwd())
                                            .map(|c| {
                                                normalize_remote_path(
                                                    &c,
                                                    this.sftp.remote_home.as_deref(),
                                                )
                                            })
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| ".".to_string());
                                        let dst_remote = Self::remote_join(&dst_dir, &drag.name);
                                        let dst_label = dst_prof.name.clone();
                                        if drag.is_dir {
                                            this.start_sftp_relay_dir(
                                                src_prof,
                                                drag.remote_path.clone(),
                                                dst_prof,
                                                dst_remote,
                                            );
                                            this.show_toast(format!(
                                                "开始跨机传输文件夹 {} → {}",
                                                drag.name, dst_label
                                            ));
                                        } else {
                                            this.start_sftp_relay(
                                                src_prof,
                                                drag.remote_path.clone(),
                                                dst_prof,
                                                dst_remote,
                                            );
                                            this.show_toast(format!(
                                                "开始跨机传输 {} → {}",
                                                drag.name, dst_label
                                            ));
                                        }
                                    }
                                }
                                _ => {}
                            }
                            cx.notify();
                        }
                    }))
                    // VS Code / Zed / iTerm2 style pane drag: keep the layout
                    // 100% stationary during drag and show a crisp snap-preview
                    // overlay; only commit the split/swap on drop (zero oscillation).
                    .on_drag_move(cx.listener(
                        move |this, ev: &DragMoveEvent<DragPane>, _, cx| {
                            if this.any_overlay_open() {
                                cx.stop_propagation();
                                return;
                            }
                            let b = ev.bounds;
                            let pos = ev.event.position;
                            if !b.contains(&pos) {
                                return;
                            }
                            let drag = ev.drag(cx);
                            let w = f32::from(b.size.width).max(1.0);
                            let h = f32::from(b.size.height).max(1.0);
                            let fx = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
                            let fy = ((f32::from(pos.y) - f32::from(b.origin.y)) / h).clamp(0.0, 1.0);
                            let dl = fx;
                            let dr = 1.0 - fx;
                            let dt = fy;
                            let db = 1.0 - fy;
                            let min_d = dl.min(dr).min(dt).min(db);
                            let zone = if min_d > 0.28 {
                                DropZone::Center
                            } else if (min_d - dl).abs() < 1e-4 {
                                DropZone::Left
                            } else if (min_d - dr).abs() < 1e-4 {
                                DropZone::Right
                            } else if (min_d - dt).abs() < 1e-4 {
                                DropZone::Top
                            } else {
                                DropZone::Bottom
                            };

                            let effective_target = if drag.pane_id == pane_id_swap {
                                let pane_count = this
                                    .tabs
                                    .get(tab_idx)
                                    .map(|g| g.root.count())
                                    .unwrap_or(0);
                                if pane_count != 2 || zone == DropZone::Center {
                                    if this.pane_drop_target.is_some() {
                                        this.pane_drop_target = None;
                                        cx.notify();
                                    }
                                    cx.stop_propagation();
                                    return;
                                }
                                match this
                                    .tabs
                                    .get(tab_idx)
                                    .and_then(|g| g.root.other_id(&drag.pane_id))
                                {
                                    Some(sib) => sib,
                                    None => return,
                                }
                            } else {
                                pane_id_swap.clone()
                            };

                            let next_target = Some((effective_target, zone));
                            if this.pane_drop_target != next_target {
                                this.pane_drop_target = next_target;
                                cx.notify();
                            }
                            cx.stop_propagation();
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &DragPane, _, cx| {
                        let target = this.pane_drop_target.take();
                        this.pane_drag_last_move = None;
                        this.pane_drag_cooldown = None;
                        if let Some((effective_target, zone)) = target {
                            match zone {
                                DropZone::Center => {
                                    if drag.pane_id != effective_target {
                                        this.swap_panes(tab_idx, &drag.pane_id, &effective_target);
                                    }
                                }
                                DropZone::Left => {
                                    this.move_pane_to_edge(
                                        tab_idx,
                                        &drag.pane_id,
                                        &effective_target,
                                        SplitDir::Horizontal,
                                        true,
                                    );
                                }
                                DropZone::Right => {
                                    this.move_pane_to_edge(
                                        tab_idx,
                                        &drag.pane_id,
                                        &effective_target,
                                        SplitDir::Horizontal,
                                        false,
                                    );
                                }
                                DropZone::Top => {
                                    this.move_pane_to_edge(
                                        tab_idx,
                                        &drag.pane_id,
                                        &effective_target,
                                        SplitDir::Vertical,
                                        true,
                                    );
                                }
                                DropZone::Bottom => {
                                    this.move_pane_to_edge(
                                        tab_idx,
                                        &drag.pane_id,
                                        &effective_target,
                                        SplitDir::Vertical,
                                        false,
                                    );
                                }
                            }
                        }
                        cx.notify();
                    }))
                    // Drag a tab onto a pane to split it: the hovered
                    // pane shows four edge zones (each ~25%); dropping
                    // on an edge opens the tab's session in a new pane
                    // on that side, dropping in the center does
                    // nothing — never silently replacing the session
                    // under the cursor.
                    .on_drag_move(cx.listener(
                        move |this, ev: &DragMoveEvent<DragTab>, _, cx| {
                            if this.any_overlay_open() {
                                cx.stop_propagation();
                                return;
                            }
                            let b = ev.bounds;
                            let pos = ev.event.position;
                            if !b.contains(&pos) {
                                if this
                                    .tab_drop_target
                                    .as_ref()
                                    .is_some_and(|(id, _)| id == &pane_id_tab_move)
                                {
                                    this.tab_drop_target = None;
                                    cx.notify();
                                }
                                return;
                            }
                            let drag = ev.drag(cx);
                            let src_idx = this
                                .tabs
                                .iter()
                                .position(|g| g.root.find(&drag.pane_id).is_some());
                            // If the user grabbed the currently active tab and dragged it
                            // down onto the terminal, automatically reveal an adjacent tab
                            // underneath so they can drop it into a split effortlessly!
                            if src_idx == Some(tab_idx) {
                                if this.tabs.len() >= 2 && f32::from(pos.y) > 54.0 {
                                    let next_tab = if tab_idx > 0 { tab_idx - 1 } else { 1 };
                                    this.active_tab = next_tab;
                                    this.tab_drop_target = None;
                                    cx.notify();
                                }
                                cx.stop_propagation();
                                return;
                            }
                            let w = f32::from(b.size.width).max(1.0);
                            let h = f32::from(b.size.height).max(1.0);
                            let fx = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
                            let fy = ((f32::from(pos.y) - f32::from(b.origin.y)) / h).clamp(0.0, 1.0);
                            let dl = fx;
                            let dr = 1.0 - fx;
                            let dt = fy;
                            let db = 1.0 - fy;
                            let min_d = dl.min(dr).min(dt).min(db);
                            let zone = if min_d > 0.34 {
                                DropZone::Center
                            } else if (min_d - dl).abs() < 1e-4 {
                                DropZone::Left
                            } else if (min_d - dr).abs() < 1e-4 {
                                DropZone::Right
                            } else if (min_d - dt).abs() < 1e-4 {
                                DropZone::Top
                            } else {
                                DropZone::Bottom
                            };
                            let next = Some((pane_id_tab_move.clone(), zone));
                            if this.tab_drop_target != next {
                                this.tab_drop_target = next;
                                cx.notify();
                            }
                            cx.stop_propagation();
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &DragTab, _, cx| {
                        if this.any_overlay_open() {
                            return;
                        }
                        let target = this.tab_drop_target.take();
                        if let Some((pane_id, zone)) = target {
                            if pane_id == pane_id_tab_drop {
                                let edge = match zone {
                                    DropZone::Left => {
                                        Some((SplitDir::Horizontal, true))
                                    }
                                    DropZone::Right => {
                                        Some((SplitDir::Horizontal, false))
                                    }
                                    DropZone::Top => Some((SplitDir::Vertical, true)),
                                    DropZone::Bottom => {
                                        Some((SplitDir::Vertical, false))
                                    }
                                    DropZone::Center => None,
                                };
                                if let Some((dir, new_first)) = edge {
                                    this.move_tab_pane_to(
                                        drag,
                                        tab_idx,
                                        &pane_id_tab_drop,
                                        dir,
                                        new_first,
                                    );
                                }
                            }
                        }
                        cx.notify();
                    }))
                    // Pane title bar (multi-pane only): the drag
                    // handle for swapping panes, the pane title, and
                    // the close button. Replaces the old floating ×
                    // that sat alone on a strip of top padding and
                    // made the first terminal line look cut off.
                    .when(multi_pane, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!(
                                    "pane-title-{}",
                                    pane.id
                                )))
                                .h(px(28.0))
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .bg(p.bg_titlebar)
                                .border_b_1()
                                .border_color(p.border_subtle)
                                .cursor_pointer()
                                .on_drag(
                                    DragPane {
                                        pane_id: pane_id_drag.clone(),
                                        title: pane_title_drag.clone(),
                                        is_light: p.is_light,
                                    },
                                    |info, _, _, cx| cx.new(|_| info.clone()),
                                )
                                .child(icon(
                                    "icons/more-vertical.svg",
                                    12.0,
                                    p.text_muted,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(12.0))
                                        .font_weight(if is_active_pane {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if is_active_pane {
                                            p.text_primary
                                        } else {
                                            p.text_secondary
                                        })
                                        .child(pane_title),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "close-pane-{}",
                                            pane.id
                                        )))
                                        .p_1()
                                        .rounded(px(4.0))
                                        .hover(|s| s.bg(p.bg_hover))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.close_pane_by_id(tab_idx, &pane_id_close);
                                            cx.notify();
                                        }))
                                        .child(icon("icons/x.svg", 10.5, p.text_muted)),
                                ),
                        )
                    })
                    .when(multi_pane && self.monitor.open && pane.profile.kind == SessionKind::Ssh, |el| {
                        el.child(self.render_monitor_strip(
                            self.monitor.pane_stats.get(&pane.id),
                            p,
                            true,
                        ))
                    })
                    .child(
                        if self.pane_finders.contains_key(&pane.id) {
                            self.render_pane_finder(pane, tab_idx, p, cx)
                        } else {
                            div()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .relative()
                                .overflow_hidden()
                                .child(canvas)
                                .when(is_active_pane && self.term_search_open, |el| {
                                    el.child(self.render_term_search_bar(p, cx))
                                })
                                .into_any_element()
                        },
                    )
                    .when(connecting, |el| {
                        let frame = self.spinner_frame;
                        let spinner =
                            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                                [(frame / 5 % 10) as usize];
                        let elapsed = pane.started_at.elapsed().as_secs_f32();
                        let bar_w = 56.0 + 40.0 * ((frame as f32 / 28.0).sin());
                        el.child(
                            div()
                                .absolute()
                                .size_full()
                                .bg(p.bg_base)
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap_3()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    div()
                                        .text_size(px(28.0))
                                        .text_color(p.accent)
                                        .child(spinner),
                                )
                                .child(
                                    div()
                                        .font_family("Menlo")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_primary)
                                        .child(format!(
                                            "{}@{}:{}",
                                            pane.profile.username,
                                            pane.profile.host,
                                            pane.profile.port
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(p.text_secondary)
                                        .child(pane.status.clone()),
                                )
                                .child(
                                    div()
                                        .font_family("Menlo")
                                        .text_size(px(11.0))
                                        .text_color(p.text_muted)
                                        .child(format!("已等待 {elapsed:.1} 秒")),
                                )
                                .child(
                                    div()
                                        .w(px(200.0))
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(p.bg_elevated)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .rounded_full()
                                                .bg(p.accent)
                                                .w(px(bar_w)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "cancel-connect-{}",
                                            pane_id_cancel
                                        )))
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(6.0))
                                        .border_1()
                                        .border_color(p.accent_border)
                                        .text_size(px(12.0))
                                        .text_color(p.accent)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(p.accent_soft))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.close_pane_by_id(tab_idx, &pane_id_cancel);
                                            cx.notify();
                                        }))
                                        .child("取消连接"),
                                ),
                        )
                    })
                    // Reconnect banner: the old terminal content stays
                    // visible underneath; the banner says the
                    // connection dropped, what the supervisor is
                    // doing, and offers 立即重连 / 取消重连 (or a manual
                    // 重新连接 once the user cancelled auto-retry).
                    .when(
                        matches!(
                            conn_state,
                            ConnState::Reconnecting { .. } | ConnState::Disconnected { .. }
                        ),
                        |el| {
                            let (title, sub, waiting, retrying) = match &conn_state {
                                ConnState::Reconnecting {
                                    attempt,
                                    delay_secs,
                                    reason,
                                } => (
                                    match delay_secs {
                                        Some(d) => format!(
                                            "连接已断开，{d} 秒后第 {attempt} 次重新连接…"
                                        ),
                                        None => format!(
                                            "连接已断开，正在重新连接（第 {attempt} 次尝试）…"
                                        ),
                                    },
                                    format!(
                                        "{reason}。重连后是新的 shell 会话，旧的远端进程不会恢复。"
                                    ),
                                    delay_secs.is_some(),
                                    true,
                                ),
                                ConnState::Disconnected { reason } => (
                                    "连接已断开".to_string(),
                                    format!(
                                        "{reason}。点「重新连接」可再次尝试，旧的远端进程不会恢复。"
                                    ),
                                    false,
                                    false,
                                ),
                                _ => (String::new(), String::new(), false, false),
                            };
                            let frame = self.spinner_frame;
                            let spinner = [
                                "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏",
                            ][(frame / 5 % 10) as usize];
                            let backend_now = backend_for_banner.clone();
                            let backend_cancel = backend_for_banner.clone();
                            let backend_manual = backend_for_banner.clone();
                            let id_now = pane_id_banner.clone();
                            let id_cancel = pane_id_banner.clone();
                            let id_manual = pane_id_banner.clone();
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(10.0))
                                    .left(px(10.0))
                                    .right(px(10.0))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .px_3()
                                    .py_2p5()
                                    .rounded(px(8.0))
                                    .bg(p.bg_elevated)
                                    .border_1()
                                    .border_color(c(0xf59e0b66))
                                    .flex()
                                    .items_center()
                                    .gap_2p5()
                                    .when(retrying, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(16.0))
                                                .text_color(c(0xf59e0bff))
                                                .child(spinner),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text_primary)
                                                    .child(title),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.text_secondary)
                                                    .child(sub),
                                            ),
                                    )
                                    .when(waiting, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "reconnect-now-{id_now}"
                                                )))
                                                .px_3()
                                                .py_1p5()
                                                .rounded(px(6.0))
                                                .bg(p.accent)
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(c(0xffffffff))
                                                .cursor_pointer()
                                                .hover(|s| s.opacity(0.88))
                                                .on_click(cx.listener(
                                                    move |_, _, _, cx| {
                                                        cx.stop_propagation();
                                                        backend_now.reconnect_now();
                                                        cx.notify();
                                                    },
                                                ))
                                                .child("立即重连"),
                                        )
                                    })
                                    .when(retrying, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "reconnect-cancel-{id_cancel}"
                                                )))
                                                .px_3()
                                                .py_1p5()
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(p.border_strong)
                                                .text_size(px(12.0))
                                                .text_color(p.text_secondary)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(p.bg_hover))
                                                .on_click(cx.listener(
                                                    move |_, _, _, cx| {
                                                        cx.stop_propagation();
                                                        backend_cancel
                                                            .cancel_reconnect();
                                                        cx.notify();
                                                    },
                                                ))
                                                .child("取消重连"),
                                        )
                                    })
                                    .when(!retrying, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "reconnect-manual-{id_manual}"
                                                )))
                                                .px_3()
                                                .py_1p5()
                                                .rounded(px(6.0))
                                                .bg(p.accent)
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(c(0xffffffff))
                                                .cursor_pointer()
                                                .hover(|s| s.opacity(0.88))
                                                .on_click(cx.listener(
                                                    move |_, _, _, cx| {
                                                        cx.stop_propagation();
                                                        backend_manual
                                                            .reconnect_now();
                                                        cx.notify();
                                                    },
                                                ))
                                                .child("重新连接"),
                                        )
                                    }),
                            )
                        },
                    )
                    .when(drop_hover_here || portal_burst_here.is_some(), |el| {
                        let (pos, burst) = if drop_hover_here {
                            (self.drop_cursor_pos, None)
                        } else {
                            let (bp, prog) = portal_burst_here.unwrap();
                            (bp, Some(prog))
                        };
                        el.child(self.render_drop_overlay(
                            "term-pane-drop-anim",
                            drop_dir,
                            pos,
                            burst,
                            p,
                        ))
                    })
                    // Pane-drag hover: VS Code style half-pane preview for 4 edges,
                    // full-pane highlight for Center swap. For 2-pane splits, edge
                    // previews are painted across the full outer workspace container
                    // so the preview matches the exact resulting Top/Bottom or Left/Right
                    // split 1:1.
                    .when(
                        pane_drop_here.as_ref().is_some_and(|(_, zone)| {
                            let pane_count = self
                                .tabs
                                .get(tab_idx)
                                .map(|g| g.root.count())
                                .unwrap_or(0);
                            !(pane_count == 2 && *zone != DropZone::Center)
                        }),
                        |el| {
                        let zone = pane_drop_here.unwrap().1;
                        let (label, edge) = match zone {
                            DropZone::Left => ("松手改为左右分屏（左）", 0),
                            DropZone::Right => ("松手改为左右分屏（右）", 1),
                            DropZone::Top => ("松手改为上下分屏（上）", 2),
                            DropZone::Bottom => ("松手改为上下分屏（下）", 3),
                            DropZone::Center => ("松手交换位置", 4),
                        };
                        let preview_region = match edge {
                            0 => div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(gpui::relative(0.5))
                                .bg(p.accent_soft)
                                .border_r_2()
                                .border_color(p.accent),
                            1 => div()
                                .absolute()
                                .right_0()
                                .top_0()
                                .bottom_0()
                                .w(gpui::relative(0.5))
                                .bg(p.accent_soft)
                                .border_l_2()
                                .border_color(p.accent),
                            2 => div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(gpui::relative(0.5))
                                .bg(p.accent_soft)
                                .border_b_2()
                                .border_color(p.accent),
                            3 => div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(gpui::relative(0.5))
                                .bg(p.accent_soft)
                                .border_t_2()
                                .border_color(p.accent),
                            _ => div()
                                .absolute()
                                .inset_0()
                                .bg(p.accent_soft)
                                .border_2()
                                .border_color(p.accent),
                        };
                        let overlay = div()
                            .absolute()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(preview_region)
                            .child(
                                div()
                                    .relative()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(8.0))
                                    .bg(p.bg_surface)
                                    .border_1()
                                    .border_color(p.accent_border)
                                    .shadow_md()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_primary)
                                    .child(label),
                            );
                        el.child(overlay)
                    })
                    // Tab-drag hover: VS Code style half-pane preview for 4 edges.
                    .when(tab_drop_here.is_some(), |el| {
                        let zone = tab_drop_here.unwrap().1;
                        let (label, preview_region) = match zone {
                            DropZone::Left => (
                                "松手分屏到左侧",
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_r_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Right => (
                                "松手分屏到右侧",
                                div()
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_l_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Top => (
                                "松手分屏到上方",
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_b_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Bottom => (
                                "松手分屏到下方",
                                div()
                                    .absolute()
                                    .bottom_0()
                                    .left_0()
                                    .right_0()
                                    .h(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_t_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Center => (
                                "移至边缘以分屏",
                                div().absolute().inset_0().bg(p.accent_soft),
                            ),
                        };
                        el.child(
                            div()
                                .absolute()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(preview_region)
                                .child(
                                    div()
                                        .relative()
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(8.0))
                                        .bg(p.bg_surface)
                                        .border_1()
                                        .border_color(p.accent_border)
                                        .shadow_md()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_primary)
                                        .child(label),
                                ),
                        )
                    })
                    .into_any_element()
            }
            PaneNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let r = ratio.clamp(0.15, 0.85);
                let mut first_path = path.to_vec();
                first_path.push(false);
                let mut second_path = path.to_vec();
                second_path.push(true);
                let (w1, h1, w2, h2) = match dir {
                    SplitDir::Horizontal => (
                        (extent_w * r).max(80.0),
                        extent_h,
                        (extent_w * (1.0 - r)).max(80.0),
                        extent_h,
                    ),
                    SplitDir::Vertical => (
                        extent_w,
                        (extent_h * r).max(60.0),
                        extent_w,
                        (extent_h * (1.0 - r)).max(60.0),
                    ),
                };
                let first_el = self.render_pane_node(
                    first,
                    tab_idx,
                    active_pane_id,
                    multi_pane,
                    &first_path,
                    w1,
                    h1,
                    p,
                    cx,
                );
                let second_el = self.render_pane_node(
                    second,
                    tab_idx,
                    active_pane_id,
                    multi_pane,
                    &second_path,
                    w2,
                    h2,
                    p,
                    cx,
                );
                let path_key: String = path
                    .iter()
                    .map(|b| if *b { '1' } else { '0' })
                    .collect();
                let is_resizing = self
                    .split_resize
                    .as_ref()
                    .is_some_and(|rs| rs.tab_idx == tab_idx && rs.path == path);
                let drag_path = path.to_vec();
                let split_dir = *dir;
                let axis_extent = match dir {
                    SplitDir::Horizontal => extent_w.max(120.0),
                    SplitDir::Vertical => extent_h.max(120.0),
                };

                // Seamless 1px hairline divider visually, with an invisible 7px
                // interactive hit strip centered on top so resizing is effortless
                // without any ugly double-border gap between split panes.
                let divider = match dir {
                    SplitDir::Horizontal => div()
                        .relative()
                        .w(px(1.0))
                        .h_full()
                        .flex_shrink_0()
                        .bg(if is_resizing {
                            p.accent
                        } else {
                            p.border_subtle
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("split-div-h-{tab_idx}-{path_key}")))
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(px(-3.0))
                                .w(px(7.0))
                                .cursor_col_resize()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        if ev.click_count >= 2 {
                                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                                g.root.set_split_ratio(&drag_path, 0.5);
                                            }
                                            this.split_resize = None;
                                            cx.notify();
                                            return;
                                        }
                                        this.split_resize = Some(SplitResizeState {
                                            tab_idx,
                                            path: drag_path.clone(),
                                            dir: split_dir,
                                            start_pos: f32::from(ev.position.x),
                                            start_ratio: r,
                                            extent_px: axis_extent,
                                        });
                                        cx.notify();
                                    }),
                                )
                                .when(is_resizing, |el| {
                                    el.child(div().w(px(2.0)).h_full().bg(p.accent))
                                }),
                        ),
                    SplitDir::Vertical => div()
                        .relative()
                        .h(px(1.0))
                        .w_full()
                        .flex_shrink_0()
                        .bg(if is_resizing {
                            p.accent
                        } else {
                            p.border_subtle
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("split-div-v-{tab_idx}-{path_key}")))
                                .absolute()
                                .left_0()
                                .right_0()
                                .top(px(-3.0))
                                .h(px(7.0))
                                .cursor_row_resize()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        if ev.click_count >= 2 {
                                            if let Some(g) = this.tabs.get_mut(tab_idx) {
                                                g.root.set_split_ratio(&drag_path, 0.5);
                                            }
                                            this.split_resize = None;
                                            cx.notify();
                                            return;
                                        }
                                        this.split_resize = Some(SplitResizeState {
                                            tab_idx,
                                            path: drag_path.clone(),
                                            dir: split_dir,
                                            start_pos: f32::from(ev.position.y),
                                            start_ratio: r,
                                            extent_px: axis_extent,
                                        });
                                        cx.notify();
                                    }),
                                )
                                .when(is_resizing, |el| {
                                    el.child(div().h(px(2.0)).w_full().bg(p.accent))
                                }),
                        ),
                };

                match dir {
                    SplitDir::Horizontal => div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .w_full()
                        .h_full()
                        .flex()
                        .flex_row()
                        .child(
                            div()
                                .w(gpui::relative(r))
                                .h_full()
                                .min_w_0()
                                .min_h_0()
                                .flex_shrink_0()
                                .flex()
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .min_w_0()
                                .min_h_0()
                                .flex()
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                    SplitDir::Vertical => div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .w_full()
                        .h_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(gpui::relative(r))
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .flex_shrink_0()
                                .flex()
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(divider)
                        .child(
                            div()
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .flex()
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                }
            }
        }
    }

    fn host_history_key(pane: &TerminalTab) -> String {
        if pane.profile.kind == SessionKind::LocalShell {
            "local".to_string()
        } else {
            format!(
                "{}@{}:{}",
                pane.profile.username, pane.profile.host, pane.profile.port
            )
        }
    }

    /// Record a submitted shell command into THIS host's persisted most-recent-first
    /// history (skips 1-char inputs and sensitive secrets).
    fn record_command_history(&mut self, host_key: &str, raw: &str) {
        let cmd = raw.trim();
        if cmd.len() < 2 {
            return;
        }
        let lower = cmd.to_ascii_lowercase();
        if lower.contains("password")
            || lower.contains("passwd")
            || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("api_key")
            || lower.contains("ghp_")
        {
            return;
        }
        let list = self
            .command_history
            .entry(host_key.to_string())
            .or_default();
        list.retain(|c| c != cmd);
        list.insert(0, cmd.to_string());
        list.truncate(500);
        let _ = save_command_history_map(&self.command_history);
    }

    /// Return the single best inline ghost-text suffix for the active pane,
    /// or `None` when dismissed / no match.
    fn active_ghost_suffix(&self, pane: &TerminalTab) -> Option<String> {
        let ctx = pane.current_prompt_input()?;
        if self.suggest_dismissed_input.as_deref() == Some(ctx.input.as_str()) {
            return None;
        }
        let suggestions = self.compute_terminal_suggestions(pane, &ctx.input);
        if suggestions.is_empty() {
            return None;
        }
        let idx = if self.suggest_last_input == ctx.input {
            self.suggest_selected.min(suggestions.len() - 1)
        } else {
            0
        };
        Some(suggestions[idx].suffix.clone())
    }

    /// Rank up to 5 high-confidence inline ghost autosuggestions for THIS host:
    /// 1. Current pane's recent non-failed commands
    /// 2. THIS host's persisted history (`"local"` includes `~/.zsh_history`; SSH is isolated per host!)
    /// 3. Saved Snippets
    /// 4. Real directory entries matching command semantics (`cd` -> dirs ONLY; `cat`/`vim` -> files ONLY)
    /// 5. Safe universal ops commands (never guessed paths!)
    fn compute_terminal_suggestions(
        &self,
        pane: &TerminalTab,
        input: &str,
    ) -> Vec<TermSuggestion> {
        let mut out: Vec<TermSuggestion> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut push_cand = |full: String, source: &'static str, detail: Option<String>| -> bool {
            if out.len() >= 5 || full.len() <= input.len() {
                return out.len() >= 5;
            }
            if let Some(suf) = full.strip_prefix(input) {
                if !suf.is_empty() && seen.insert(full.clone()) {
                    let suffix = suf.to_string();
                    out.push(TermSuggestion {
                        full_text: full,
                        suffix,
                        source,
                        detail,
                    });
                }
            }
            out.len() >= 5
        };

        // 1. Verified non-failed commands recently run in THIS exact terminal pane
        for cmd in &pane.recent_successful_commands() {
            if push_cand(cmd.clone(), "会话", None) {
                return out;
            }
        }

        // 2. THIS host's persisted history (local zsh history NEVER leaks to remote SSH servers)
        let host_key = Self::host_history_key(pane);
        if let Some(host_hist) = self.command_history.get(&host_key) {
            for cmd in host_hist {
                if push_cand(cmd.clone(), "历史", None) {
                    return out;
                }
            }
        }

        // 3. Saved command snippets
        for snip in &self.snippets {
            let cmd = snip.command.trim().to_string();
            if push_cand(cmd, "片段", Some(snip.title.clone())) {
                return out;
            }
        }

        // 4. Real local / SFTP directory entries with strict dir-vs-file semantics
        if let Some((head, arg)) = input.rsplit_once(' ') {
            if !arg.is_empty() && !arg.starts_with('-') {
                let first_word = head.split_whitespace().next().unwrap_or("");
                let dirs_only = matches!(first_word, "cd" | "pushd" | "rmdir");
                let files_only = matches!(
                    first_word,
                    "cat" | "vim" | "vi" | "nano" | "tail" | "head" | "less" | "more"
                );
                if pane.profile.kind == SessionKind::LocalShell {
                    let (dir_prefix, file_prefix) = match arg.rsplit_once('/') {
                        Some((d, f)) => (format!("{d}/"), f),
                        None => (String::new(), arg),
                    };
                    let search_dir = if dir_prefix.is_empty() {
                        pane.prompt_cwd()
                            .map(|c| expand_tilde_path(&c))
                            .filter(|p| p.is_dir())
                            .or_else(dirs::home_dir)
                            .unwrap_or_else(|| PathBuf::from("."))
                    } else {
                        expand_tilde_path(&dir_prefix)
                    };
                    if let Ok(rd) = std::fs::read_dir(&search_dir) {
                        let mut matches: Vec<(String, bool)> = rd
                            .flatten()
                            .filter_map(|e| {
                                let name = e.file_name().to_string_lossy().into_owned();
                                if !file_prefix.starts_with('.') && name.starts_with('.') {
                                    return None;
                                }
                                if name.starts_with(file_prefix) && name.len() > file_prefix.len() {
                                    let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                                    if dirs_only && !is_dir {
                                        return None;
                                    }
                                    if files_only && is_dir {
                                        return None;
                                    }
                                    Some((name, is_dir))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        matches.sort_by(|a, b| a.0.cmp(&b.0));
                        for (name, is_dir) in matches {
                            let slash = if is_dir { "/" } else { "" };
                            let full = format!("{head} {dir_prefix}{name}{slash}");
                            if push_cand(full, "目录", None) {
                                return out;
                            }
                        }
                    }
                } else if !arg.contains('/') {
                    let entries: &[RemoteEntry] = self
                        .pane_finders
                        .get(&pane.id)
                        .map(|st| st.entries.as_slice())
                        .unwrap_or(self.sftp.entries.as_slice());
                    for e in entries {
                        if dirs_only && !e.is_dir {
                            continue;
                        }
                        if files_only && e.is_dir {
                            continue;
                        }
                        if e.name.starts_with(arg) && e.name.len() > arg.len() {
                            let slash = if e.is_dir { "/" } else { "" };
                            let full = format!("{head} {}{slash}", e.name);
                            if push_cand(full, "目录", None) {
                                return out;
                            }
                        }
                    }
                }
            }
        }

        // 5. Safe universal ops commands (no guessed paths!)
        for &cmd in BUILTIN_OPS_COMMANDS {
            if push_cand(cmd.to_string(), "常用", None) {
                return out;
            }
        }

        out
    }

    /// Take the next word / path segment from a ghost suffix for `⌥→` partial accept.
    fn next_ghost_word(suffix: &str) -> String {
        let mut end = 0usize;
        let mut saw_non_sep = false;
        for (idx, ch) in suffix.char_indices() {
            let is_sep = ch.is_whitespace() || ch == '/' || ch == '-' || ch == '_';
            if is_sep && saw_non_sep {
                // Include trailing `/` so path segments feel natural (`foo/`).
                if ch == '/' {
                    end = idx + ch.len_utf8();
                }
                break;
            }
            if !is_sep {
                saw_non_sep = true;
            }
            end = idx + ch.len_utf8();
        }
        if end == 0 {
            suffix.to_string()
        } else {
            suffix[..end].to_string()
        }
    }

    /// Floating editor-grade `⌘F` search bar anchored top-right of the active
    /// terminal pane. Searches the full scrollback history + visible viewport
    /// in real time with `Aa` (case), `.*` (regex), match counter, and `↑`/`↓`
    /// navigation.
    fn render_term_search_bar(
        &self,
        p: AppTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_alt_screen = self
            .tabs
            .get(self.active_tab)
            .and_then(|g| g.active_pane())
            .and_then(|pane| pane.engine.lock().ok())
            .map(|e| e.snapshot(self.theme_id).alt_screen)
            .unwrap_or(false);
        let active = self.active_input == Some(ActiveField::TermSearch);
        let has_query = !self.term_search_query.is_empty();
        let has_matches = !self.term_search_matches.is_empty();
        let count_text = if self.term_search_regex_err {
            "正则错误".to_string()
        } else if !has_query {
            String::new()
        } else if !has_matches {
            "无结果".to_string()
        } else {
            format!("{} / {}", self.term_search_idx + 1, self.term_search_matches.len())
        };
        let count_color = if self.term_search_regex_err || (has_query && !has_matches) {
            c(0xef4444ff)
        } else {
            p.text_muted
        };
        let toggle_active_bg = if p.is_light {
            c(0x18181bff)
        } else {
            c(0xf4f4f5ff)
        };
        let toggle_active_fg = if p.is_light {
            c(0xffffffff)
        } else {
            c(0x18181bff)
        };

        div()
            .id("term-search-bar")
            .absolute()
            .top(px(10.0))
            .right(px(14.0))
            .h(px(36.0))
            .px_2()
            .rounded(px(9.0))
            .bg(p.bg_surface)
            .border_1()
            .border_color(if self.term_search_regex_err {
                c(0xef4444aa)
            } else {
                p.border_strong
            })
            .shadow_lg()
            .flex()
            .items_center()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            // Search icon + input box
            .child(
                self.bind_input_mouse(
                    div()
                        .id("term-search-input")
                        .w(px(192.0))
                        .h(px(26.0))
                        .px_2()
                        .rounded(px(6.0))
                        .bg(p.bg_elevated)
                        .border_1()
                        .border_color(if active {
                            p.border_strong
                        } else {
                            c(0x00000000)
                        })
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .cursor_text()
                        .child(icon("icons/search.svg", 12.0, p.text_muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .font_family("Menlo")
                                .text_size(px(12.0))
                                .child(render_input_value(
                                    &self.term_search_query,
                                    "搜索终端日志…",
                                    active,
                                    false,
                                    self.cursor_blink_on,
                                    p,
                                    self.input_ime(ActiveField::TermSearch, cx),
                                )),
                        ),
                    ActiveField::TermSearch,
                    cx,
                ),
            )
            // Match count badge
            .when(!count_text.is_empty(), |el| {
                el.child(
                    div()
                        .px_1()
                        .font_family("Menlo")
                        .text_size(px(11.0))
                        .text_color(count_color)
                        .whitespace_nowrap()
                        .child(count_text),
                )
            })
            // Inside vim/less (alternate screen), offer a 1-click full-file `/` bridge
            .when(in_alt_screen && has_query, |el| {
                el.child(
                    div()
                        .id("term-search-vi-full")
                        .h(px(22.0))
                        .px_1p5()
                        .rounded(px(5.0))
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent_border)
                        .hover(|s| s.opacity(0.85))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.accent)
                        .on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            let q = this.term_search_query.clone();
                            if !q.is_empty() {
                                if let Some(pane) = this
                                    .tabs
                                    .get_mut(this.active_tab)
                                    .and_then(|g| g.active_pane_mut())
                                {
                                    pane.vi_search_term = Some(q.clone());
                                    pane.write_str(&format!("\x1b/{q}\r"));
                                }
                                this.active_input = None;
                                this.input_selected_all = false;
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }
                        }))
                        .child("全文 /"),
                )
            })
            // Case-sensitive toggle (Aa)
            .child(
                div()
                    .id("term-search-case")
                    .h(px(22.0))
                    .px_1p5()
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .font_family("Menlo")
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if self.term_search_case {
                        toggle_active_bg
                    } else {
                        c(0x00000000)
                    })
                    .text_color(if self.term_search_case {
                        toggle_active_fg
                    } else {
                        p.text_muted
                    })
                    .when(!self.term_search_case, |el| el.hover(|s| s.bg(p.bg_hover)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.term_search_case = !this.term_search_case;
                        this.recompute_term_search(true);
                        this.active_input = Some(ActiveField::TermSearch);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child("Aa"),
            )
            // Regex toggle (.*)
            .child(
                div()
                    .id("term-search-regex")
                    .h(px(22.0))
                    .px_1p5()
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .font_family("Menlo")
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if self.term_search_regex {
                        toggle_active_bg
                    } else {
                        c(0x00000000)
                    })
                    .text_color(if self.term_search_regex {
                        toggle_active_fg
                    } else {
                        p.text_muted
                    })
                    .when(!self.term_search_regex, |el| el.hover(|s| s.bg(p.bg_hover)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.term_search_regex = !this.term_search_regex;
                        this.recompute_term_search(true);
                        this.active_input = Some(ActiveField::TermSearch);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(".*"),
            )
            // Hairline separator
            .child(div().w(px(1.0)).h(px(14.0)).mx_0p5().bg(p.border_subtle))
            // Prev match (↑)
            .child(
                div()
                    .id("term-search-prev")
                    .size(px(22.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(if has_matches {
                        p.text_primary
                    } else {
                        p.text_muted
                    })
                    .hover(|s| s.bg(p.bg_hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.step_term_search(-1);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child("↑"),
            )
            // Next match (↓)
            .child(
                div()
                    .id("term-search-next")
                    .size(px(22.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(if has_matches {
                        p.text_primary
                    } else {
                        p.text_muted
                    })
                    .hover(|s| s.bg(p.bg_hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.step_term_search(1);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child("↓"),
            )
            // Close (×)
            .child(
                div()
                    .id("term-search-close")
                    .size(px(22.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.bg_hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_term_search();
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(icon("icons/x.svg", 11.0, p.text_muted)),
            )
    }

    fn render_context_menu(
        &self,
        p: AppTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(menu) = &self.context_menu else {
            return div().into_any_element();
        };

        let menu_item = |id: &'static str,
                         svg_path: &'static str,
                         label: &'static str,
                         danger: bool,
                         on_click: Box<dyn Fn(&mut Self, &mut Window, &mut Context<Self>)>| {
            let text_col = if danger {
                c(0xf43f5eff)
            } else {
                p.text_primary
            };
            div()
                .id(id)
                .h(px(28.0))
                .px_2p5()
                .rounded(px(6.0))
                .hover(|s| s.bg(p.bg_hover))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.0))
                .text_color(text_col)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    on_click(this, window, cx);
                    this.context_menu = None;
                    cx.notify();
                }))
                .child(icon(svg_path, 13.0, text_col))
                .child(label)
        };

        let card = match &menu.target {
            ContextTarget::Host(host_id) => {
                let id_conn = host_id.clone();
                let id_edit = host_id.clone();
                let id_ren = host_id.clone();
                let id_del = host_id.clone();
                div()
                    .w(px(156.0))
                    .p_1()
                    .rounded(px(9.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_md()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(menu_item(
                        "ctx-host-connect",
                        "icons/terminal.svg",
                        "连接主机",
                        false,
                        Box::new(move |this, window, cx| {
                            if let Some(prof) = this.profiles.iter().find(|p| p.id == id_conn).cloned() {
                                this.open_profile(prof);
                                this.focus_handle.focus(window, cx);
                            }
                        }),
                    ))
                    .child(menu_item(
                        "ctx-host-edit",
                        "icons/settings.svg",
                        "编辑主机",
                        false,
                        Box::new(move |this, window, cx| {
                            this.open_edit_host(&id_edit);
                            this.focus_handle.focus(window, cx);
                        }),
                    ))
                    .child(menu_item(
                        "ctx-host-rename",
                        "icons/pencil.svg",
                        "重命名",
                        false,
                        Box::new(move |this, window, cx| {
                            if let Some(prof) = this.profiles.iter().find(|p| p.id == id_ren) {
                                this.renaming_host = Some(id_ren.clone());
                                this.renaming_host_text = prof.name.clone();
                                this.active_input = Some(ActiveField::RenameHost);
                                this.focus_handle.focus(window, cx);
                            }
                        }),
                    ))
                    .child(div().h(px(1.0)).my(px(2.0)).bg(p.border_subtle))
                    .child(menu_item(
                        "ctx-host-delete",
                        "icons/trash-2.svg",
                        "删除主机",
                        true,
                        Box::new(move |this, _, _| {
                            this.confirm_delete_host(&id_del);
                        }),
                    ))
            }
            ContextTarget::Group(group_name) => {
                let grp_ren = group_name.clone();
                let grp_del = group_name.clone();
                div()
                    .w(px(164.0))
                    .p_1()
                    .rounded(px(9.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_md()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(menu_item(
                        "ctx-grp-new-host",
                        "icons/plus.svg",
                        "新建服务器",
                        false,
                        Box::new(move |this, window, cx| {
                            this.ssh_form.open = true;
                            this.active_input = Some(ActiveField::FormHost);
                            this.focus_handle.focus(window, cx);
                        }),
                    ))
                    .child(menu_item(
                        "ctx-grp-new-folder",
                        "icons/folder-plus.svg",
                        "新建文件夹",
                        false,
                        Box::new(move |this, window, cx| {
                            this.new_folder_open = true;
                            this.new_folder_name.clear();
                            this.active_input = Some(ActiveField::NewFolder);
                            this.focus_handle.focus(window, cx);
                        }),
                    ))
                    .child(menu_item(
                        "ctx-grp-rename",
                        "icons/pencil.svg",
                        "重命名文件夹",
                        false,
                        Box::new(move |this, window, cx| {
                            this.renaming_group = Some(grp_ren.clone());
                            this.renaming_group_text = grp_ren.clone();
                            this.active_input = Some(ActiveField::RenameGroup);
                            this.focus_handle.focus(window, cx);
                        }),
                    ))
                    .child(menu_item(
                        "ctx-grp-refresh",
                        "icons/refresh-cw.svg",
                        "刷新列表",
                        false,
                        Box::new(move |this, _, _| {
                            this.import_from_ssh_config();
                        }),
                    ))
                    .child(div().h(px(1.0)).my(px(2.0)).bg(p.border_subtle))
                    .child(menu_item(
                        "ctx-grp-delete",
                        "icons/trash-2.svg",
                        "删除文件夹",
                        true,
                        Box::new(move |this, _, _| {
                            this.confirm_delete_group(&grp_del);
                        }),
                    ))
            }
            ContextTarget::SidebarBlank => div()
                .w(px(164.0))
                .p_1()
                .rounded(px(9.0))
                .bg(p.bg_surface)
                .border_1()
                .border_color(p.border_strong)
                .shadow_md()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(menu_item(
                    "ctx-blank-folder",
                    "icons/folder-plus.svg",
                    "新建文件夹",
                    false,
                    Box::new(move |this, window, cx| {
                        this.new_folder_open = true;
                        this.new_folder_name.clear();
                        this.active_input = Some(ActiveField::NewFolder);
                        this.focus_handle.focus(window, cx);
                    }),
                ))
                .child(menu_item(
                    "ctx-blank-host",
                    "icons/plus.svg",
                    "新建服务器",
                    false,
                    Box::new(move |this, window, cx| {
                        this.ssh_form.open = true;
                        this.active_input = Some(ActiveField::FormHost);
                        this.focus_handle.focus(window, cx);
                    }),
                ))
                .child(menu_item(
                    "ctx-blank-refresh",
                    "icons/refresh-cw.svg",
                    "刷新 / 导入 SSH",
                    false,
                    Box::new(move |this, _, _| {
                        this.import_from_ssh_config();
                    }),
                )),
            ContextTarget::Tab(tab_id) => {
                let is_pinned = self
                    .tabs
                    .iter()
                    .find(|g| g.id == *tab_id)
                    .map(|g| g.pinned)
                    .unwrap_or(false);
                let id_pin = tab_id.clone();
                let id_close = tab_id.clone();
                let id_others = tab_id.clone();
                div()
                    .w(px(162.0))
                    .p_1()
                    .rounded(px(9.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_md()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(menu_item(
                        "ctx-tab-pin",
                        "icons/pin.svg",
                        if is_pinned { "取消固定" } else { "固定标签页" },
                        false,
                        Box::new(move |this, _, _| {
                            this.toggle_pin_tab(&id_pin);
                        }),
                    ))
                    .child(div().h(px(1.0)).my(px(2.0)).bg(p.border_subtle))
                    .child(menu_item(
                        "ctx-tab-others",
                        "icons/x.svg",
                        "关闭其他标签",
                        false,
                        Box::new(move |this, _, _| {
                            this.close_other_tabs(&id_others);
                        }),
                    ))
                    .when(!is_pinned, |el| {
                        el.child(menu_item(
                            "ctx-tab-close",
                            "icons/trash-2.svg",
                            "关闭当前标签",
                            true,
                            Box::new(move |this, _, _| {
                                if let Some(idx) = this.tabs.iter().position(|g| g.id == id_close) {
                                    this.close_tab(idx);
                                }
                            }),
                        ))
                    })
            }
            ContextTarget::TerminalPane {
                tab_idx,
                pane_id,
                has_selection,
                clicked_url,
                multi_pane,
            } => {
                let t_idx = *tab_idx;
                let has_sel = *has_selection;
                let is_multi = *multi_pane;
                let mut box_el = div()
                    .w(px(176.0))
                    .p_1()
                    .rounded(px(9.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_md()
                    .flex()
                    .flex_col()
                    .gap(px(2.0));

                for item in &self.context_menu_items {
                    if !item.enabled {
                        continue;
                    }
                    let pid = pane_id.clone();
                    match item.action {
                        ContextMenuAction::Copy if has_sel => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-copy",
                                "icons/file.svg",
                                "复制",
                                false,
                                Box::new(move |this, window, cx| {
                                    if let Some(t) = this
                                        .tabs
                                        .get_mut(t_idx)
                                        .and_then(|g| g.root.find_mut(&pid))
                                    {
                                        if let Some(text) = copy_selection_text(t) {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                            t.selection = None;
                                            this.show_toast("已复制到剪贴板".to_string());
                                        }
                                    }
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::Paste => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-paste",
                                "icons/terminal.svg",
                                "粘贴",
                                false,
                                Box::new(move |this, window, cx| {
                                    if let Some(text) =
                                        cx.read_from_clipboard().and_then(|item| item.text())
                                    {
                                        if let Some(t) = this
                                            .tabs
                                            .get_mut(t_idx)
                                            .and_then(|g| g.root.find_mut(&pid))
                                        {
                                            paste_clipboard_to_tab(t, &text);
                                        }
                                    }
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::Find => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-find",
                                "icons/search.svg",
                                if cfg!(target_os = "macos") {
                                    "搜索日志  ⌘F"
                                } else {
                                    "搜索日志  Ctrl+Shift+F"
                                },
                                false,
                                Box::new(move |this, window, cx| {
                                    this.open_term_search();
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::FinderMode => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-finder-mode",
                                "icons/folder-open.svg",
                                "访达文件模式",
                                false,
                                Box::new(move |this, window, cx| {
                                    this.enter_pane_finder(t_idx, &pid);
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::OpenUrl => {
                            if let Some(url_to_open) = clicked_url.clone() {
                                box_el = box_el.child(menu_item(
                                    "ctx-term-open-url",
                                    "icons/info.svg",
                                    "打开链接",
                                    false,
                                    Box::new(move |this, window, cx| {
                                        open_url_in_browser(&url_to_open);
                                        this.focus_handle.focus(window, cx);
                                    }),
                                ));
                            }
                        }
                        ContextMenuAction::SelectAll => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-select-all",
                                "icons/search.svg",
                                "全选当前屏",
                                false,
                                Box::new(move |this, window, cx| {
                                    if let Some(t) = this
                                        .tabs
                                        .get_mut(t_idx)
                                        .and_then(|g| g.root.find_mut(&pid))
                                    {
                                        select_all_visible(t);
                                    }
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::ClearScreen => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-clear",
                                "icons/refresh-cw.svg",
                                "清空屏幕",
                                false,
                                Box::new(move |this, window, cx| {
                                    if let Some(t) = this
                                        .tabs
                                        .get_mut(t_idx)
                                        .and_then(|g| g.root.find_mut(&pid))
                                    {
                                        t.selection = None;
                                        t.write_bytes(vec![0x0c]);
                                    }
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::SplitRight => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-split-h",
                                "icons/columns-2.svg",
                                "向右分屏",
                                false,
                                Box::new(move |this, window, cx| {
                                    this.split_pane_clone(t_idx, &pid, SplitDir::Horizontal);
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::SplitDown => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-split-v",
                                "icons/panel-left.svg",
                                "向下分屏",
                                false,
                                Box::new(move |this, window, cx| {
                                    this.split_pane_clone(t_idx, &pid, SplitDir::Vertical);
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        ContextMenuAction::ClosePane if is_multi => {
                            box_el = box_el.child(menu_item(
                                "ctx-term-close-pane",
                                "icons/x.svg",
                                "关闭当前窗格",
                                true,
                                Box::new(move |this, window, cx| {
                                    this.close_pane_by_id(t_idx, &pid);
                                    this.focus_handle.focus(window, cx);
                                }),
                            ));
                        }
                        _ => {}
                    }
                }
                box_el
            }
            ContextTarget::FinderFile {
                pane_id,
                name,
                full_path,
                is_dir,
                is_local,
            } => {
                let mut box_el = div()
                    .w(px(214.0))
                    .p_1()
                    .rounded(px(9.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap(px(2.0));
                let pid = pane_id.clone();
                let fname = name.clone();
                let fpath = full_path.clone();
                let is_dir = *is_dir;
                let is_local = *is_local;

                if is_dir {
                    let pid_open = pid.clone();
                    let fpath_open = fpath.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-open-dir",
                        "icons/folder-open.svg",
                        "打开文件夹",
                        false,
                        Box::new(move |this, _, _| {
                            let tab_idx = this.active_tab;
                            if let Some(st) = this.pane_finders.get_mut(&pid_open) {
                                st.path = fpath_open.clone();
                                st.selected_name = None;
                            }
                            this.refresh_pane_finder(tab_idx, &pid_open);
                        }),
                    ));
                } else if is_local {
                    let fpath_open = fpath.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-open-local",
                        "icons/file.svg",
                        "用默认应用打开",
                        false,
                        Box::new(move |_, _, _| {
                            #[cfg(target_os = "macos")]
                            let _ = std::process::Command::new("open").arg(&fpath_open).spawn();
                        }),
                    ));
                    let fpath_reveal = fpath.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-reveal",
                        "icons/folder.svg",
                        "在系统访达中显示",
                        false,
                        Box::new(move |_, _, _| {
                            #[cfg(target_os = "macos")]
                            let _ = std::process::Command::new("open")
                                .args(["-R", &fpath_reveal])
                                .spawn();
                        }),
                    ));
                } else {
                    let pid_edit = pid.clone();
                    let fpath_edit = fpath.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-edit",
                        "icons/pencil.svg",
                        "本地编辑器打开（自动回传）",
                        false,
                        Box::new(move |this, _, _| {
                            let tab_idx = this.active_tab;
                            if let Some(pane) =
                                this.tabs.get(tab_idx).and_then(|g| g.root.find(&pid_edit))
                            {
                                let mut prof = pane.profile.clone();
                                if let Some(pwd) = &pane.learned_password {
                                    prof.password = Some(pwd.clone());
                                }
                                let (tx, rx) = mpsc::channel();
                                this.sftp.edit_rxs.push(rx);
                                spawn_sftp_edit_remote(prof, fpath_edit.clone(), false, tx);
                                this.show_toast("正在拉取远程文件并用本地编辑器打开…".to_string());
                            }
                        }),
                    ));
                    let pid_dl = pid.clone();
                    let fpath_dl = fpath.clone();
                    let fname_dl = fname.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-download",
                        "icons/download.svg",
                        "下载到本地",
                        false,
                        Box::new(move |this, _, _| {
                            let tab_idx = this.active_tab;
                            if let Some(pane) =
                                this.tabs.get(tab_idx).and_then(|g| g.root.find(&pid_dl))
                            {
                                let mut prof = pane.profile.clone();
                                if let Some(pwd) = &pane.learned_password {
                                    prof.password = Some(pwd.clone());
                                }
                                let dir = resolve_download_dir(&this.download_dir)
                                    .unwrap_or_else(|| {
                                        dirs::download_dir().unwrap_or_else(|| PathBuf::from("."))
                                    });
                                let local_target = dir.join(&fname_dl);
                                this.queue_download_with_check(
                                    prof,
                                    fpath_dl.clone(),
                                    local_target,
                                    fname_dl.clone(),
                                );
                            }
                        }),
                    ));
                }

                let fpath_cp = fpath.clone();
                box_el = box_el.child(menu_item(
                    "ctx-ff-copy-path",
                    "icons/file.svg",
                    "复制路径",
                    false,
                    Box::new(move |this, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(fpath_cp.clone()));
                        this.show_toast("已复制路径".to_string());
                    }),
                ));

                if is_local {
                    let pid_mkdir = pid.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-local-mkdir",
                        "icons/folder-plus.svg",
                        "新建文件夹",
                        false,
                        Box::new(move |this, _, _| {
                            if let Some(dir) =
                                this.pane_finders.get(&pid_mkdir).map(|s| PathBuf::from(&s.path))
                            {
                                let mut name = "新建文件夹".to_string();
                                let mut idx = 2usize;
                                while dir.join(&name).exists() {
                                    name = format!("新建文件夹 {idx}");
                                    idx += 1;
                                }
                                match std::fs::create_dir(dir.join(&name)) {
                                    Ok(()) => {
                                        this.show_toast(format!("已新建文件夹「{name}」"));
                                        this.refresh_all_pane_finders();
                                    }
                                    Err(e) => {
                                        this.show_toast(format!("新建失败：{e}"));
                                    }
                                }
                            }
                        }),
                    ));
                    let fpath_del = fpath.clone();
                    let fname_del = fname.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-local-trash",
                        "icons/trash-2.svg",
                        "移到废纸篓",
                        true,
                        Box::new(move |this, _, _| {
                            let src = PathBuf::from(&fpath_del);
                            let trashed = dirs::home_dir().and_then(|home| {
                                let trash = home.join(".Trash");
                                if !trash.is_dir() {
                                    return None;
                                }
                                let mut dst = trash.join(&fname_del);
                                let mut idx = 1usize;
                                while dst.exists() {
                                    dst = trash.join(append_unique_suffix(&fname_del, idx));
                                    idx += 1;
                                }
                                std::fs::rename(&src, &dst).ok()
                            });
                            let res = if trashed.is_some() {
                                Ok(())
                            } else if is_dir {
                                std::fs::remove_dir_all(&src)
                            } else {
                                std::fs::remove_file(&src)
                            };
                            match res {
                                Ok(()) => {
                                    this.show_toast(format!("已移到废纸篓：{fname_del}"));
                                    this.refresh_local();
                                    this.refresh_all_pane_finders();
                                }
                                Err(e) => {
                                    this.show_toast(format!("删除失败：{e}"));
                                }
                            }
                        }),
                    ));
                } else {
                    let pid_del = pid.clone();
                    let fpath_del = fpath.clone();
                    let fname_del = fname.clone();
                    box_el = box_el.child(menu_item(
                        "ctx-ff-delete",
                        "icons/trash-2.svg",
                        "删除",
                        true,
                        Box::new(move |this, _, _| {
                            this.sftp.confirm_delete = Some(PendingDelete {
                                path: fpath_del.clone(),
                                name: fname_del.clone(),
                                is_dir,
                                pane_id: Some(pid_del.clone()),
                            });
                        }),
                    ));
                }
                box_el
            }
        };

        let (est_w, est_h): (f32, f32) = match &menu.target {
            ContextTarget::Host(_) => (160.0, 140.0),
            ContextTarget::Group(_) => (168.0, 140.0),
            ContextTarget::SidebarBlank => (168.0, 110.0),
            ContextTarget::Tab(_) => (168.0, 130.0),
            ContextTarget::FinderFile { .. } => (210.0, 150.0),
            ContextTarget::TerminalPane {
                has_selection,
                clicked_url,
                multi_pane,
                ..
            } => {
                let mut rows = 5usize; // paste, select-all, clear, split-h, split-v
                if *has_selection {
                    rows += 1;
                }
                if clicked_url.is_some() {
                    rows += 1;
                }
                if *multi_pane {
                    rows += 1;
                }
                (180.0, (rows as f32) * 30.0 + 28.0)
            }
        };
        let vp = window.viewport_size();
        let vp_w = f32::from(vp.width);
        let vp_h = f32::from(vp.height);
        let margin = 8.0_f32;
        let raw_x = f32::from(menu.x);
        let raw_y = f32::from(menu.y);
        let clamped_x = if raw_x + est_w + margin > vp_w {
            (raw_x - est_w).max(margin).min((vp_w - est_w - margin).max(margin))
        } else {
            raw_x.max(margin)
        };
        let clamped_y = if raw_y + est_h + margin > vp_h {
            (raw_y - est_h).max(margin).min((vp_h - est_h - margin).max(margin))
        } else {
            raw_y.max(margin)
        };

        swallow_mouse_events(div().id("ctx-menu-backdrop").absolute().inset_0())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }),
            )
        .child(
            swallow_mouse_events(
                div()
                    .id("ctx-menu-card-wrap")
                    .absolute()
                    .left(px(clamped_x))
                    .top(px(clamped_y)),
            )
            .child(card),
        )
            .into_any_element()
    }

    fn render_palette_overlay(&self, p: AppTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let q = self.palette_query.trim().to_lowercase();
        let matched: Vec<SessionProfile> = self
            .profiles
            .iter()
            .filter(|item| {
                q.is_empty()
                    || item.name.to_lowercase().contains(&q)
                    || item.host.to_lowercase().contains(&q)
                    || item.username.to_lowercase().contains(&q)
            })
            .take(6)
            .cloned()
            .collect();

        let mut rows = div().flex().flex_col().gap_0p5().p_1p5();
        for item in matched {
            let p_clone = item.clone();
            let sub = self.host_subtitle(&item);
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("pal-{}", item.id)))
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(6.0))
                    .hover(|s| s.bg(p.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_profile(p_clone.clone());
                        this.palette_open = false;
                        this.active_input = None;
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .child(item.name.clone()),
                    )
                    .when_some(sub, |el, s| {
                        el.child(
                            div()
                                .font_family("Menlo")
                                .text_size(px(11.0))
                                .text_color(p.text_muted)
                                .child(s),
                        )
                    }),
            );
        }

        swallow_mouse_events(
            div().id("palette-backdrop")
            .absolute()
            .inset_0()
            .bg(c(0x00000044))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(72.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.palette_open = false;
                this.active_input = None;
                cx.notify();
            })),
        )
        .child(
            swallow_mouse_events(
                div().id("palette-card")
                    .w(px(420.0))
                    .rounded(px(11.0))
                    .bg(p.bg_surface)
                    .border_1()
                    .border_color(p.border_strong)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    // Stop clicks inside the card from bubbling to the
                    // backdrop: before this fix, clicking the search
                    // area closed the palette, and row selection only
                    // worked because the click bubbled up to the
                    // backdrop's close handler.
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon("icons/search.svg", 13.5, p.text_muted))
                            .child(
                                self.bind_input_mouse(
                                    div()
                                        .id("palette-query-input")
                                        .flex_1()
                                        .cursor_text()
                                        .text_size(px(12.5))
                                        .child(render_input_value(
                                            &self.palette_query,
                                            "输入主机名或 IP 快速连接 (Enter 确认, Esc 关闭)...",
                                            true,
                                            false,
                                            self.cursor_blink_on,
                                            p,
                                            self.input_ime(ActiveField::PaletteQuery, cx),
                                        )),
                                    ActiveField::PaletteQuery,
                                    cx,
                                ),
                            ),
                    )
                    .child(rows),
            ))
    }
}

impl EntityInputHandler for WeShellApp {
    /// The IME document. Two modes, decided by `active_input`:
    /// - Terminal (no input box active): the document is just the
    ///   live marked text — committed text has already been sent to
    ///   the pty and is no longer part of the document.
    /// - Input box: the document is the box's value followed by its
    ///   marked text (the caret is always at the end).
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let doc = if self.active_input.is_some() {
            let value = self.active_input_text().unwrap_or("");
            let marked = self.ime.input_marked.clone().unwrap_or_default();
            format!("{value}{marked}")
        } else {
            self.term_marked_for_active_pane()
                .unwrap_or("")
                .to_string()
        };
        let len = utf16_len(&doc);
        if range.start > len {
            return None;
        }
        let end = range.end.min(len);
        *adjusted_range = Some(range.start..end);
        utf16_substring(&doc, range.start..end)
    }

    /// Caret position: end of the marked text (terminal) or end of
    /// value + marked (input box). Empty when nothing is composing.
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let pos = if self.active_input.is_some() {
            let value_len = self.active_input_text().map(utf16_len).unwrap_or(0);
            let marked_len = utf16_len(self.ime.input_marked.as_deref().unwrap_or(""));
            value_len + marked_len
        } else {
            if !ignore_disabled_input && !self.terminal_ime_allowed() {
                return None;
            }
            self.term_marked_for_active_pane()
                .map(utf16_len)
                .unwrap_or(0)
        };
        Some(UTF16Selection {
            range: pos..pos,
            reversed: false,
        })
    }

    /// Live marked range: `0..len` in the terminal document, or the
    /// tail of the value in an input box. `None` when not composing —
    /// this is also what the macOS backend reads to decide whether
    /// keys go to the IME (`is_composing`), so a stale composition
    /// (wrong pane, overlay open) must read as `None` here.
    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.active_input.is_some() {
            let marked = self.ime.input_marked.as_deref().unwrap_or("");
            if marked.is_empty() {
                return None;
            }
            let value_len = self.active_input_text().map(utf16_len).unwrap_or(0);
            let marked_len = utf16_len(marked);
            Some(value_len..value_len + marked_len)
        } else {
            if !self.terminal_ime_allowed() || self.term_marked_for_active_pane().is_none() {
                return None;
            }
            self.ime.term_marked_range()
        }
    }

    /// Cancel composition (Esc while composing, mouse click, input
    /// source switch): drop the marked text, send nothing.
    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("[weshell] IME unmark_text (composition cancelled)");
        self.ime.clear_all();
        let focus = self.focus_handle.clone();
        window.notify_text_input_changed(&focus);
        cx.notify();
    }

    /// `insertText`: commit. Terminal mode writes the text verbatim
    /// into the active pane (local pty stdin and SSH channel stdin
    /// share the `write_str` path) and drops the marked text.
    /// Input-box mode appends it to the value — or replaces the
    /// marked range / a range inside the value when the IME names
    /// one — and drops the marked text. An empty insert just ends
    /// the composition.
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        eprintln!("[weshell] IME insertText: {text:?}");
        if self.active_input.is_some() {
            let value_len = self.active_input_text().map(utf16_len).unwrap_or(0);
            let marked_len = utf16_len(self.ime.input_marked.as_deref().unwrap_or(""));
            let marked_range = value_len..value_len + marked_len;
            if let Some(target) = self.active_input_text_mut() {
                match range {
                    None => target.push_str(text),
                    Some(r) if r == marked_range || r.start >= value_len => {
                        target.push_str(text)
                    }
                    Some(r) => {
                        if let Some(new) = utf16_replace(target, r, text) {
                            *target = new;
                        }
                    }
                }
            }
            self.ime.clear_all();
            if self.active_input == Some(ActiveField::TermSearch) {
                self.recompute_term_search(true);
            }
        } else {
            if self.terminal_ime_allowed() && !text.is_empty() {
                if let Some(group) = self.tabs.get_mut(self.active_tab) {
                    if let Some(pane) = group.active_pane_mut() {
                        if let Ok(mut eng) = pane.engine.lock() {
                            eng.scroll_to_bottom();
                        }
                        pane.write_str(text);
                    }
                }
            }
            // Commit consumes the composition; the text itself comes
            // from the insertText parameter, not the stored marked text.
            let _ = self.ime.take_term_commit();
        }
        let focus = self.focus_handle.clone();
        window.notify_text_input_changed(&focus);
        cx.notify();
    }

    /// `setMarkedText`: store the composition (and which pane / box
    /// it belongs to) and repaint. Nothing is sent to the pty or the
    /// input value yet. Empty text ends the composition.
    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        eprintln!("[weshell] IME setMarkedText: {new_text:?}");
        if self.active_input.is_some() {
            self.ime.set_input_marked(new_text);
        } else if self.terminal_ime_allowed() {
            if let Some(pane_id) = self.active_pane_id().map(|s| s.to_string()) {
                self.ime.set_term_marked(&pane_id, new_text);
            } else {
                self.ime.clear_term();
            }
        } else {
            self.ime.clear_term();
        }
        let focus = self.focus_handle.clone();
        window.notify_text_input_changed(&focus);
        cx.notify();
    }

    /// Candidate-window anchor. Terminal: the cursor cell's pixel
    /// rect, from the active pane's last paint bounds + engine
    /// cursor; the element bounds are the fallback when no cursor
    /// is known. Input box: the registrar's bounds (a 1px rect at
    /// the caret), which is close enough for the candidate window.
    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.active_input.is_some() {
            return Some(element_bounds);
        }
        let pane = self.tabs.get(self.active_tab)?.active_pane()?;
        let (bounds, cw, lh) = pane.last_bounds.lock().ok().and_then(|g| *g)?;
        let (col, row) = pane
            .engine
            .lock()
            .ok()
            .map(|e| {
                let s = e.snapshot(self.theme_id);
                (s.cursor_col, s.cursor_row)
            })?;
        // Same padding as the canvas paint (terminal_view.rs).
        let x = bounds.left() + px(14.0) + cw * col as f32;
        let y = bounds.top() + px(10.0) + lh * row as f32;
        Some(Bounds::new(point(x, y), size(cw, lh)))
    }

    /// No character-to-point mapping: the terminal owns mouse
    /// selection itself (click-drag), and input boxes keep their
    /// caret at the end. Returning `None` is a valid "unknown".
    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        if self.active_input.is_some() {
            let value_len = self.active_input_text().map(utf16_len).unwrap_or(0);
            let marked_len = utf16_len(self.ime.input_marked.as_deref().unwrap_or(""));
            Some(value_len + marked_len)
        } else {
            Some(if self.term_marked_for_active_pane().is_some() {
                self.ime.term_utf16_len()
            } else {
                0
            })
        }
    }

    /// The platform asks this to decide whether the registered
    /// handler is the focused text input (which also drives
    /// `prefers_ime_for_printable_keys`, i.e. whether printable keys
    /// go to the IME first while a CJK input source is active).
    /// Terminal mode is only live while the terminal actually owns
    /// the IME; input-box mode is always live while a box is active.
    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        if self.active_input.is_some() {
            true
        } else {
            self.terminal_ime_allowed()
        }
    }
}

impl Render for WeShellApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.theme();
        // Live fullscreen state (NSWindow styleMask): drives the tab
        // strip's left padding spring below, and Esc-to-exit.
        let fullscreen = window.is_fullscreen();

        let mut tab_scroll = div()
            .id("tab-scroll-strip")
            .max_w(px(860.0))
            .h_full()
            .flex()
            .items_center()
            .gap_1()
            .overflow_x_scroll();

        for (idx, group) in self.tabs.iter().enumerate() {
            let is_selected = idx == self.active_tab;
            let is_pinned = group.pinned;
            let tab_id_ctx = group.id.clone();
            let active_pane = group.active_pane();
            let dot_color = match active_pane {
                Some(pane) if pane.closed || pane.is_disconnected() => c(0xf43f5eff),
                Some(pane) if pane.is_connected() => match pane.profile.kind {
                    SessionKind::LocalShell => c(0x10b981ff),
                    SessionKind::Ssh => p.accent,
                    SessionKind::Telnet => c(0xf59e0bff),
                    SessionKind::Serial => c(0x8b5cf6ff),
                    SessionKind::Mosh => c(0x06b6d4ff),
                },
                // Connecting / reconnecting: amber.
                _ => c(0xf59e0bff),
            };
            let title = active_pane
                .and_then(|pane| {
                    pane.engine
                        .lock()
                        .ok()
                        .and_then(|e| e.snapshot(self.theme_id).title)
                        .filter(|t| !t.is_empty())
                        .or_else(|| Some(pane.profile.name.clone()))
                })
                .unwrap_or_else(|| "Terminal".to_string());

            let pane_count = group.root.count();
            // Dragging a tab splits a pane: the payload carries the
            // group's ACTIVE pane (a multi-pane tab keeps its other
            // panes behind); the drop side decides where it lands.
            let drag_pane_id = group.active_pane().map(|p| p.id.clone());
            let drag_title = title.clone();

            tab_scroll = tab_scroll.child(
                div()
                    .id(SharedString::from(format!("tab-{}", group.id)))
                    .flex_shrink_0()
                    .h(px(28.0))
                    .w(px(152.0))
                    .px_2p5()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded(px(7.0))
                    .bg(if is_selected {
                        p.bg_base
                    } else {
                        p.bg_elevated.opacity(0.45)
                    })
                    .border_1()
                    .border_color(if self.tab_bar_drop_idx == Some(idx) {
                        p.accent
                    } else if is_selected {
                        p.border_strong
                    } else {
                        p.border_subtle
                    })
                    .hover(|s| s.bg(if is_selected { p.bg_base } else { p.bg_hover }))
                    .cursor_pointer()
                    .when(drag_pane_id.is_some(), |el| {
                        el.on_drag(
                            DragTab {
                                group_idx: idx,
                                pane_id: drag_pane_id.clone().unwrap(),
                                title: drag_title.clone(),
                                is_light: p.is_light,
                            },
                            |info, _, _, cx| cx.new(|_| info.clone()),
                        )
                    })
                    .on_drag_move(cx.listener(move |this, ev: &DragMoveEvent<DragTab>, _, cx| {
                        if !ev.bounds.contains(&ev.event.position) {
                            return;
                        }
                        if this
                            .tab_reorder_cooldown
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(160))
                        {
                            cx.stop_propagation();
                            return;
                        }
                        let drag = ev.drag(cx);
                        let Some(from) = this
                            .tabs
                            .iter()
                            .position(|g| g.root.find(&drag.pane_id).is_some())
                        else {
                            return;
                        };
                        let to = idx;
                        if from != to && from < this.tabs.len() && to < this.tabs.len() {
                            let active_id = this
                                .tabs
                                .get(this.active_tab)
                                .map(|g| g.id.clone());
                            let item = this.tabs.remove(from);
                            this.tabs.insert(to, item);
                            if let Some(aid) = active_id {
                                if let Some(new_idx) = this.tabs.iter().position(|g| g.id == aid) {
                                    this.active_tab = new_idx;
                                }
                            }
                            this.tab_reorder_cooldown = Some(Instant::now());
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }))
                    .on_drop(cx.listener(move |this, _drag: &DragTab, _, cx| {
                        this.tab_bar_drop_idx = None;
                        this.tab_reorder_cooldown = None;
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            this.context_menu = Some(ContextMenuState {
                                target: ContextTarget::Tab(tab_id_ctx.clone()),
                                x: ev.position.x,
                                y: ev.position.y,
                            });
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        this.active_tab = idx;
                        this.active_input = None;
                        this.ime.clear_all();
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(div().size(px(6.5)).rounded_full().bg(dot_color).flex_shrink_0())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.0))
                            .font_weight(if is_selected {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_selected {
                                p.text_primary
                            } else {
                                p.text_secondary
                            })
                            .child(title),
                    )
                    .when(pane_count > 1, |el| {
                        el.child(
                            div()
                                .px_1()
                                .rounded(px(4.0))
                                .bg(p.bg_elevated)
                                .font_family("Menlo")
                                .text_size(px(10.0))
                                .text_color(p.text_secondary)
                                .child(format!("{pane_count}")),
                        )
                    })
                    .child(if is_pinned {
                        div()
                            .flex_shrink_0()
                            .p_0p5()
                            .child(icon("icons/pin.svg", 11.0, p.accent))
                            .into_any_element()
                    } else {
                        div()
                            .id(SharedString::from(format!("close-tab-{}", group.id)))
                            .flex_shrink_0()
                            .p_0p5()
                            .rounded(px(4.0))
                            .hover(|s| s.bg(p.bg_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_tab(idx);
                                cx.notify();
                            }))
                            .child(icon("icons/x.svg", 11.0, p.text_muted))
                            .into_any_element()
                    }),
            );
        }

        let tab_strip = div()
            .id("top-tab-strip-drop")
            .flex_1()
            .h_full()
            .pr_2()
            .flex()
            .items_center()
            .gap_1p5()
            .overflow_hidden()
            // Drag a split pane UP onto the top tab bar to detach it into its own tab!
            .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<DragPane>, _, cx| {
                let inside = ev.bounds.contains(&ev.event.position);
                if this.tab_strip_pane_drop != inside {
                    this.tab_strip_pane_drop = inside;
                    if inside {
                        this.pane_drop_target = None;
                    }
                    cx.notify();
                }
                if inside {
                    cx.stop_propagation();
                }
            }))
            .on_drop(cx.listener(|this, drag: &DragPane, _, cx| {
                this.tab_strip_pane_drop = false;
                this.pane_drop_target = None;
                this.pane_drag_last_move = None;
                this.pane_drag_cooldown = None;
                this.detach_pane_to_tab(&drag.pane_id);
                cx.notify();
            }))
            .child(tab_scroll)
            .when(self.tab_strip_pane_drop, |el| {
                el.child(
                    div()
                        .h(px(26.0))
                        .px_2p5()
                        .rounded(px(7.0))
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.accent)
                        .child("+ 拆分为独立标签"),
                )
            })
            .child(
                div()
                    .id("titlebar-zoom-spacer")
                    .flex_1()
                    .min_w(px(24.0))
                    .h_full()
                    .on_mouse_down(MouseButton::Left, |ev, window, _| {
                        if ev.click_count == 2 {
                            window.zoom_window();
                        } else {
                            window.start_window_move();
                        }
                    }),
            )
            // The strip glides left to fill the traffic-light gap on
            // entering fullscreen (and back out on leaving): a spring
            // retargeted from the live fullscreen state each frame.
            // A plain `with_animation` would NOT work here — it only
            // runs once on mount and never restarts on state change.
            .with_spring(
                "tab-strip-pad",
                SpringAnimation::new(SLIDE_SPRING).to(tab_strip_padding_px(fullscreen)),
                |el, pad: f32| el.pl(px(pad)),
            );

        let tool_icon_btn = |id: &'static str,
                             svg_path: &'static str,
                             active: bool,
                             cx: &mut Context<Self>,
                             on_click: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            div()
                .id(id)
                .p_1p5()
                .rounded(px(6.0))
                .bg(if active { p.accent_soft } else { c(0x00000000) })
                .hover(|s| s.bg(p.bg_hover))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_click(this, window, cx);
                    cx.notify();
                }))
                .child(icon(
                    svg_path,
                    14.0,
                    if active { p.accent } else { p.text_secondary },
                ))
        };

        let divider = || {
            div()
                .w(px(1.0))
                .h(px(14.0))
                .mx_1()
                .bg(p.border_subtle)
        };

        let right_toolbar = div()
            .pr_2p5()
            .flex()
            .items_center()
            .gap_0p5()
            .child(tool_icon_btn(
                "btn-top-local",
                "icons/terminal.svg",
                false,
                cx,
                |this, window, cx| {
                    this.open_profile(SessionProfile::local_default());
                    this.focus_handle.focus(window, cx);
                },
            ))
            .child(tool_icon_btn(
                "toggle-sidebar",
                "icons/panel-left.svg",
                self.sidebar_open,
                cx,
                |this, _, _| {
                    this.sidebar_open = !this.sidebar_open;
                },
            ))
            .child(divider())
            .when(!self.tabs.is_empty(), |el| {
                el.child(tool_icon_btn(
                    "btn-compose-broadcast",
                    "icons/zap.svg",
                    self.compose_open,
                    cx,
                    |this, window, cx| {
                        this.compose_open = !this.compose_open;
                        if this.compose_open {
                            this.active_input = Some(ActiveField::ComposeInput);
                        } else if this.active_input == Some(ActiveField::ComposeInput) {
                            this.active_input = None;
                        }
                        this.focus_handle.focus(window, cx);
                    },
                ))
                .child(tool_icon_btn(
                    "btn-monitor",
                    "icons/activity.svg",
                    self.monitor.open,
                    cx,
                    |this, _, _| {
                        this.monitor.open = !this.monitor.open;
                        if this.monitor.open {
                            this.trigger_monitor_fetch();
                        }
                    },
                ))
            })
            .child(tool_icon_btn(
                "btn-sftp",
                "icons/hard-drive.svg",
                self.sftp.open,
                cx,
                |this, _, _| {
                    this.sftp.open = !this.sftp.open;
                    if this.sftp.open {
                        this.refresh_sftp();
                    }
                },
            ))
            .child(divider())
            .child(tool_icon_btn(
                "btn-theme-quick",
                if p.is_light {
                    "icons/moon.svg"
                } else {
                    "icons/sun.svg"
                },
                false,
                cx,
                |this, _, _| {
                    this.theme_id = if this.theme_id == ThemeId::MacOsLight {
                        ThemeId::SlateDark
                    } else {
                        ThemeId::MacOsLight
                    };
                    this.save_prefs();
                },
            ))
            .child(tool_icon_btn(
                "btn-settings",
                "icons/settings.svg",
                self.settings_open,
                cx,
                |this, _, _| {
                    if this.settings_open && !this.settings_closing {
                        this.close_settings();
                    } else {
                        this.open_settings();
                    }
                },
            ));

        #[cfg(not(target_os = "macos"))]
        let win_controls = {
            let maximized = window.is_maximized();
            div()
                .h_full()
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .mr_1()
                        .bg(p.border_subtle),
                )
                .child(
                    div()
                        .id("win-ctrl-min")
                        .w(px(40.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(p.bg_hover))
                        .on_click(cx.listener(|_, _, window, _| {
                            window.minimize_window();
                        }))
                        .child(div().w(px(10.0)).h(px(1.2)).bg(p.text_secondary)),
                )
                .child(
                    div()
                        .id("win-ctrl-max")
                        .w(px(40.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(p.bg_hover))
                        .on_click(cx.listener(|_, _, window, _| {
                            window.zoom_window();
                        }))
                        .child(if maximized {
                            div()
                                .relative()
                                .size(px(10.0))
                                .child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .right_0()
                                        .size(px(8.0))
                                        .border_1()
                                        .border_color(p.text_secondary),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .bottom_0()
                                        .left_0()
                                        .size(px(8.0))
                                        .bg(p.bg_titlebar)
                                        .border_1()
                                        .border_color(p.text_secondary),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .size(px(9.5))
                                .border_1()
                                .border_color(p.text_secondary)
                                .into_any_element()
                        }),
                )
                .child(
                    div()
                        .id("win-ctrl-close")
                        .w(px(44.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(p.text_secondary)
                        .hover(|s| s.bg(c(0xe81123ff)).text_color(c(0xffffffff)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.settings_open {
                                this.commit_download_dir_text();
                            }
                            window.remove_window();
                            cx.quit();
                        }))
                        .text_size(px(13.0))
                        .child("✕"),
                )
        };

        #[allow(unused_mut)]
        let mut titlebar = div()
            .h(px(38.0))
            .w_full()
            .flex()
            .items_center()
            .bg(p.bg_titlebar)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(tab_strip)
            .child(right_toolbar);
        #[cfg(not(target_os = "macos"))]
        {
            titlebar = titlebar.child(win_controls);
        }

        // Main center area (Welcome OR Split Terminal / Per-Pane Finder Panes)
        let main_area = if let Some(group) = self.tabs.get(self.active_tab) {
            let pane_count = group.root.count();
            let multi_pane = pane_count > 1;
            let vp = window.viewport_size();
            let main_w = (f32::from(vp.width)
                - sidebar_width_px(self.sidebar_open)
                - if self.sftp.open { 336.0 } else { 0.0 })
            .max(240.0);
            let main_h = (f32::from(vp.height) - 38.0 - 24.0).max(200.0);
            let panes_tree = self.render_pane_node(
                &group.root,
                self.active_tab,
                &group.active_pane_id,
                multi_pane,
                &[],
                main_w,
                main_h,
                p,
                cx,
            );

            let mut col = div()
                .flex_1()
                .h_full()
                .flex()
                .flex_col()
                .overflow_hidden();
            if self.monitor.open && !multi_pane {
                col = col.child(self.render_monitor_bar(p));
            }
            let two_pane_edge_preview = if pane_count == 2 {
                self.pane_drop_target
                    .as_ref()
                    .filter(|(_, z)| *z != DropZone::Center)
                    .map(|(_, z)| *z)
            } else {
                None
            };
            col = col.child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(panes_tree)
                    .when_some(two_pane_edge_preview, |el, zone| {
                        let (label, preview_region) = match zone {
                            DropZone::Left => (
                                "松手改为左右分屏（左）",
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_r_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Right => (
                                "松手改为左右分屏（右）",
                                div()
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_l_2()
                                    .border_color(p.accent),
                            ),
                            DropZone::Top => (
                                "松手改为上下分屏（上）",
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_b_2()
                                    .border_color(p.accent),
                            ),
                            _ => (
                                "松手改为上下分屏（下）",
                                div()
                                    .absolute()
                                    .bottom_0()
                                    .left_0()
                                    .right_0()
                                    .h(gpui::relative(0.5))
                                    .bg(p.accent_soft)
                                    .border_t_2()
                                    .border_color(p.accent),
                            ),
                        };
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(preview_region)
                                .child(
                                    div()
                                        .relative()
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(8.0))
                                        .bg(p.bg_surface)
                                        .border_1()
                                        .border_color(p.accent_border)
                                        .shadow_md()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_primary)
                                        .child(label),
                                ),
                        )
                    }),
            );
            if self.compose_open {
                let split_cnt = group.root.connected_count();
                let all_cnt: usize = self.tabs.iter().map(|g| g.root.connected_count()).sum();
                let is_all = self.compose_scope == BroadcastScope::AllConnectedTabs;
                let compose_active = self.active_input == Some(ActiveField::ComposeInput);
                col = col.child(
                    div()
                        .h(px(40.0))
                        .px_3()
                        .bg(p.bg_titlebar)
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .id("compose-scope-tab")
                                        .h(px(24.0))
                                        .px_2()
                                        .rounded(px(5.0))
                                        .bg(if !is_all { p.accent_soft } else { p.bg_elevated })
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .text_size(px(11.0))
                                        .text_color(if !is_all { p.accent } else { p.text_muted })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.compose_scope = BroadcastScope::CurrentTabSplits;
                                            cx.notify();
                                        }))
                                        .child(format!("当前分屏 ({split_cnt})")),
                                )
                                .child(
                                    div()
                                        .id("compose-scope-all")
                                        .h(px(24.0))
                                        .px_2()
                                        .rounded(px(5.0))
                                        .bg(if is_all { p.accent_soft } else { p.bg_elevated })
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .text_size(px(11.0))
                                        .text_color(if is_all { p.accent } else { p.text_muted })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.compose_scope = BroadcastScope::AllConnectedTabs;
                                            cx.notify();
                                        }))
                                        .child(format!("全部标签 ({all_cnt})")),
                                ),
                        )
                        .child(
                            div()
                                .id("compose-input-box")
                                .flex_1()
                                .h(px(28.0))
                                .px_2p5()
                                .rounded(px(6.0))
                                .bg(p.bg_base)
                                .border_1()
                                .border_color(if compose_active { p.accent } else { p.border_subtle })
                                .cursor_text()
                                .overflow_hidden()
                                .flex()
                                .items_center()
                                .font_family("Menlo")
                                .text_size(px(12.0))
                                .cursor_text()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.active_input = Some(ActiveField::ComposeInput);
                                        let char_len = this.compose_input.chars().count();
                                        if ev.click_count >= 2 && char_len > 0 {
                                            this.input_selected_all = true;
                                            this.input_sel_range = Some((0, char_len));
                                            this.input_drag_field = None;
                                        } else {
                                            this.input_selected_all = false;
                                            this.input_sel_range = None;
                                            this.input_drag_field = Some(ActiveField::ComposeInput);
                                            this.input_drag_start_x = f32::from(ev.position.x);
                                        }
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(render_input_value(
                                    &self.compose_input,
                                    "撰写广播命令，Enter 同步发送到选定会话…",
                                    compose_active,
                                    false,
                                    self.cursor_blink_on,
                                    p,
                                    self.input_ime(ActiveField::ComposeInput, cx),
                                )),
                        )
                        .child(
                            div()
                                .id("compose-send-btn")
                                .h(px(28.0))
                                .px_3()
                                .rounded(px(6.0))
                                .bg(p.accent)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.on_accent)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_compose_broadcast();
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }))
                                .child("广播发送"),
                        )
                        .child(
                            div()
                                .id("compose-close-btn")
                                .size(px(24.0))
                                .rounded(px(5.0))
                                .hover(|s| s.bg(p.bg_hover))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.compose_open = false;
                                    if this.active_input == Some(ActiveField::ComposeInput) {
                                        this.active_input = None;
                                    }
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }))
                                .child(icon("icons/x.svg", 12.0, p.text_muted)),
                        ),
                );
            }
            col
        } else {
            div()
                .flex_1()
                .h_full()
                .flex()
                .child(self.render_welcome_view(p, cx))
        };

        let (status_left, dims_text) = if let Some(pane) = self
            .tabs
            .get(self.active_tab)
            .and_then(|g| g.active_pane())
        {
            let dims = pane
                .engine
                .lock()
                .map(|e| format!("{}×{}  •  ", e.cols(), e.rows()))
                .unwrap_or_default();
            let mut left = pane.status.clone();
            if let Some(summary) = self.active_transfer_summary() {
                left.push_str("   ·   ");
                left.push_str(&summary);
            }
            (left, dims)
        } else {
            let mut left = format!("就绪 · {} 台主机", self.profiles.len());
            if let Some(summary) = self.active_transfer_summary() {
                left.push_str("   ·   ");
                left.push_str(&summary);
            }
            (left, String::new())
        };

        let has_update = matches!(self.update_state, UpdateUiState::Available(_));
        let version_btn = div()
            .id("status-version-pill")
            .px(px(4.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .hover(|s| s.bg(p.bg_hover).text_color(p.text_primary))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(4.0))
            .font_family("Menlo")
            .text_size(px(10.5))
            .text_color(if has_update { p.accent } else { p.text_muted })
            .on_click(cx.listener(|this, _, _, cx| {
                this.update_modal_open = true;
                if matches!(
                    this.update_state,
                    UpdateUiState::Idle | UpdateUiState::UpToDate | UpdateUiState::Failed(_)
                ) {
                    this.start_update_check();
                }
                cx.notify();
            }))
            .when(has_update, |el| {
                el.child(div().size(px(5.0)).rounded_full().bg(p.accent))
            })
            .child(if has_update {
                format!("v{CURRENT_VERSION} · 有更新")
            } else {
                format!("v{CURRENT_VERSION}")
            });

        let sep = || div().w(px(1.0)).h(px(10.0)).bg(p.border_subtle);
        let theme_btn = div()
            .id("status-theme-btn")
            .px(px(4.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .hover(|s| s.bg(p.bg_hover).text_color(p.text_primary))
            .cursor_pointer()
            .text_size(px(10.5))
            .text_color(p.text_muted)
            .on_click(cx.listener(|this, _, _, cx| {
                this.theme_id = if matches!(this.theme_id, ThemeId::MacOsLight) {
                    ThemeId::SlateDark
                } else {
                    ThemeId::MacOsLight
                };
                this.save_prefs();
                cx.notify();
            }))
            .child(p.name);

        let dims_clean = dims_text
            .trim()
            .trim_end_matches(|ch: char| ch == '·' || ch == '•' || ch.is_whitespace())
            .to_string();
        let status_bar = div()
            .h(px(24.0))
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .bg(p.bg_titlebar)
            .border_t_1()
            .border_color(p.border_subtle)
            .text_size(px(11.0))
            .text_color(p.text_muted)
            .child(status_left)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .when(!dims_clean.is_empty(), |el| {
                        el.child(
                            div()
                                .font_family("Menlo")
                                .text_size(px(10.5))
                                .text_color(p.text_muted)
                                .child(dims_clean.clone()),
                        )
                        .child(sep())
                    })
                    .child(theme_btn)
                    .child(sep())
                    .child(version_btn),
            );

        let mut body = div().flex_1().w_full().flex().overflow_hidden();
        body = body.child(self.render_sidebar(p, cx));
        body = body.child(main_area);
        body = body.child(self.render_sftp_drawer(p, cx));

        let _ = window;

        let mut root = div()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.bg_base)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(rs) = this.split_resize.clone() {
                    let cur = match rs.dir {
                        SplitDir::Horizontal => f32::from(ev.position.x),
                        SplitDir::Vertical => f32::from(ev.position.y),
                    };
                    let delta = (cur - rs.start_pos) / rs.extent_px.max(100.0);
                    let next_ratio = (rs.start_ratio + delta).clamp(0.15, 0.85);
                    if let Some(g) = this.tabs.get_mut(rs.tab_idx) {
                        g.root.set_split_ratio(&rs.path, next_ratio);
                        cx.notify();
                    }
                    return;
                }
                // Keep tracking terminal drag-selection even after the pointer
                // leaves the pane bounds (e.g. above titlebar or below statusbar)
                // so edge auto-scrolling stays responsive.
                if let Some(pane) = this
                    .tabs
                    .get_mut(this.active_tab)
                    .and_then(|g| g.active_pane_mut())
                {
                    if pane.selecting {
                        handle_mouse_move(pane, ev);
                        cx.notify();
                        return;
                    }
                }
                let Some(field) = this.input_drag_field else {
                    return;
                };
                if this.active_input != Some(field) {
                    this.input_drag_field = None;
                    return;
                }
                let char_len = this
                    .active_input_text()
                    .map(|t| t.chars().count())
                    .unwrap_or(0);
                if char_len == 0 {
                    return;
                }
                let dx = f32::from(ev.position.x) - this.input_drag_start_x;
                if dx.abs() < 4.0 {
                    return;
                }
                let delta_chars = (dx / 7.2).round() as isize;
                if delta_chars < 0 {
                    let start =
                        (char_len as isize + delta_chars).clamp(0, char_len as isize) as usize;
                    this.input_sel_range = Some((start, char_len));
                } else {
                    let end = (delta_chars as usize).min(char_len);
                    this.input_sel_range = Some((0, end));
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    let mut changed = false;
                    if let Some(pane) = this
                        .tabs
                        .get_mut(this.active_tab)
                        .and_then(|g| g.active_pane_mut())
                    {
                        if pane.selecting {
                            handle_mouse_up(pane, ev);
                            if this.copy_on_select {
                                if let Some(text) = copy_selection_text(pane) {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    this.show_toast("已自动复制".to_string());
                                }
                            }
                            changed = true;
                        }
                    }
                    if this.split_resize.is_some() {
                        this.split_resize = None;
                        changed = true;
                    }
                    if this.input_drag_field.is_some() {
                        this.input_drag_field = None;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_file_drop_exit(cx.listener(|this, _event: &FileDropEvent, _, cx| {
                if this.drop_hover.is_some() || this.drop_cursor_pos.is_some() {
                    this.drop_hover = None;
                    this.drop_cursor_pos = None;
                    cx.notify();
                }
            }))
            .on_pinch(cx.listener(|this, ev: &PinchEvent, _, cx| {
                if this.any_overlay_open() {
                    return;
                }
                match ev.phase {
                    TouchPhase::Ended => {
                        this.pinch_accum = 0.0;
                    }
                    _ => {
                        this.pinch_accum += ev.delta;
                        if this.pinch_accum >= 0.06 {
                            this.pinch_accum = 0.0;
                            this.set_font_size(this.font_size_px + 1.0);
                            cx.notify();
                        } else if this.pinch_accum <= -0.06 {
                            this.pinch_accum = 0.0;
                            this.set_font_size(this.font_size_px - 1.0);
                            cx.notify();
                        }
                    }
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.modifiers.platform {
                    match ev.keystroke.key.as_str() {
                        // Quit from anywhere (fullscreen, settings open,
                        // any overlay up): GPUI installs no app menu, so
                        // without this ⌘Q falls through to the terminal
                        // and is silently swallowed there.
                        "q" => {
                            if this.settings_open {
                                this.commit_download_dir_text();
                            }
                            cx.stop_propagation();
                            cx.quit();
                            return;
                        }
                        // Ctrl+⌘F: macOS fullscreen toggle; ⌘F: editor-grade log search.
                        "f" => {
                            if ev.keystroke.modifiers.control {
                                window.toggle_fullscreen();
                            } else {
                                this.open_term_search();
                                this.focus_handle.focus(window, cx);
                            }
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        // ⌘G / Shift+⌘G: next / previous search match.
                        "g" if this.term_search_open => {
                            if ev.keystroke.modifiers.shift {
                                this.step_term_search(-1);
                            } else {
                                this.step_term_search(1);
                            }
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "p" => {
                            this.palette_open = !this.palette_open;
                            if this.palette_open {
                                this.palette_query.clear();
                                this.active_input = Some(ActiveField::PaletteQuery);
                            } else {
                                this.active_input = None;
                            }
                            this.focus_handle.focus(window, cx);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "t" => {
                            this.open_profile(SessionProfile::local_default());
                            this.focus_handle.focus(window, cx);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "," => {
                            if this.settings_open && !this.settings_closing {
                                this.close_settings();
                            } else {
                                this.open_settings();
                            }
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "1" | "2" | "3" | "4" | "5" | "6" | "7"
                            if this.settings_open && !this.settings_closing =>
                        {
                            this.commit_download_dir_text();
                            this.settings_section = match ev.keystroke.key.as_str() {
                                "1" => SettingsSection::General,
                                "2" => SettingsSection::Appearance,
                                "3" => SettingsSection::Terminal,
                                "4" => SettingsSection::FileManager,
                                "5" => SettingsSection::Transfer,
                                "6" => SettingsSection::Shortcuts,
                                _ => SettingsSection::About,
                            };
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "w" => {
                            let idx = this.active_tab;
                            this.close_tab(idx);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "b" => {
                            this.sidebar_open = !this.sidebar_open;
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "i" if ev.keystroke.modifiers.shift => {
                            this.compose_open = !this.compose_open;
                            if this.compose_open {
                                this.active_input = Some(ActiveField::ComposeInput);
                            } else if this.active_input == Some(ActiveField::ComposeInput) {
                                this.active_input = None;
                            }
                            this.focus_handle.focus(window, cx);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "=" | "+" => {
                            this.set_font_size(this.font_size_px + 1.0);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "-" => {
                            this.set_font_size(this.font_size_px - 1.0);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "0" => {
                            this.set_font_size(13.5);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        _ => {}
                    }
                }

                // Ctrl+Shift+F (cross-platform) opens terminal log search.
                if ev.keystroke.modifiers.control
                    && ev.keystroke.modifiers.shift
                    && !ev.keystroke.modifiers.platform
                    && ev.keystroke.key.as_str().eq_ignore_ascii_case("f")
                {
                    this.open_term_search();
                    this.focus_handle.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                // The ⋮ drawer menu is open: Esc closes it; every other
                // key is swallowed so nothing leaks into the terminal
                // behind the menu.
                if this.sftp.menu_open {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.sftp.menu_open = false;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                // A right-click context menu is open: Esc closes it;
                // every other key is swallowed (previously Esc fell
                // through to the terminal and the menu stayed open).
                if this.context_menu.is_some() {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.context_menu = None;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                // A delete confirmation is open: Esc / Enter both mean
                // "cancel" (cancel is the default, so Enter can never
                // delete by accident); other keys are swallowed so the
                // terminal receives nothing while the modal is up.
                if this.sftp.confirm_delete.is_some() {
                    if matches!(ev.keystroke.key.as_str(), "escape" | "enter") {
                        this.sftp.confirm_delete = None;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                // A sidebar host / folder delete confirmation is open:
                // same contract as the SFTP one — Esc / Enter cancel,
                // other keys are swallowed. It sits above the
                // fullscreen Esc branch, so Esc closes the dialog
                // instead of exiting fullscreen or reaching the
                // terminal.
                if this.confirm_delete_host.is_some() {
                    if matches!(ev.keystroke.key.as_str(), "escape" | "enter") {
                        this.confirm_delete_host = None;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                if this.update_modal_open {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.update_modal_open = false;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                // The "恢复默认设置" confirmation is open: Esc cancels
                // it; other keys are swallowed so nothing reaches the
                // settings controls behind it.
                if this.reset_prefs_confirm {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.reset_prefs_confirm = false;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                // Settings window is open: an active text field inside
                // settings (e.g. the download dir) gets the key first;
                // Esc with no field active closes the window; every
                // other key is swallowed so nothing leaks into the
                // terminal behind the window.
                if this.settings_open {
                    if this.active_input.is_some() && this.handle_input_key(ev, cx) {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if ev.keystroke.key.as_str() == "escape" {
                        this.close_settings();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }

                if this.handle_input_key(ev, cx) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                // Fullscreen: Esc exits fullscreen instead of reaching
                // the terminal (where it would e.g. drop out of vim
                // insert mode). The overlays above have already had
                // their chance to consume Esc, so the priority is:
                // close overlay > exit fullscreen > send to terminal.
                if ev.keystroke.key.as_str() == "escape" && window.is_fullscreen() {
                    window.toggle_fullscreen();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                // Inline ghost-text autosuggestions (Fish / zsh-autosuggestions / Cursor Tab style):
                // - `Tab` or `→`: accept the entire inline ghost suggestion
                // - `⌥→`: accept one word / path segment at a time
                // - `⌥↑` / `⌥↓` (or `Ctrl+P` / `Ctrl+N`): cycle alternative ghost suggestions inline
                // - `Esc`: dismiss ghost text for this input (next `Tab` passes through natively)
                // - `Enter`: record submitted command into persisted history
                if this.autosuggest_enabled && !this.term_search_open {
                    let prompt_ctx = this
                        .tabs
                        .get(this.active_tab)
                        .and_then(|g| g.active_pane())
                        .and_then(|p| p.current_prompt_input());
                    if let Some(ctx) = prompt_ctx {
                        if this.suggest_last_input != ctx.input {
                            this.suggest_last_input = ctx.input.clone();
                            this.suggest_selected = 0;
                        }
                        let key = ev.keystroke.key.as_str();
                        let mods = ev.keystroke.modifiers;
                        if key == "enter" && !mods.control && !mods.alt && !mods.platform {
                            if let Some(host_key) = this
                                .tabs
                                .get(this.active_tab)
                                .and_then(|g| g.active_pane())
                                .map(Self::host_history_key)
                            {
                                this.record_command_history(&host_key, &ctx.input);
                            }
                            this.suggest_dismissed_input = None;
                            this.suggest_selected = 0;
                        } else if this.suggest_dismissed_input.as_deref()
                            != Some(ctx.input.as_str())
                        {
                            let suggestions = this
                                .tabs
                                .get(this.active_tab)
                                .and_then(|g| g.active_pane())
                                .map(|p| this.compute_terminal_suggestions(p, &ctx.input))
                                .unwrap_or_default();
                            if !suggestions.is_empty() {
                                let idx = this.suggest_selected.min(suggestions.len() - 1);
                                if (key == "tab" || key == "right")
                                    && !mods.control
                                    && !mods.alt
                                    && !mods.platform
                                    && !mods.shift
                                {
                                    let suffix = suggestions[idx].suffix.clone();
                                    if let Some(pane) = this
                                        .tabs
                                        .get_mut(this.active_tab)
                                        .and_then(|g| g.active_pane_mut())
                                    {
                                        pane.write_bytes(suffix.into_bytes());
                                    }
                                    this.suggest_selected = 0;
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                if key == "right" && mods.alt && !mods.control && !mods.platform {
                                    let chunk = Self::next_ghost_word(&suggestions[idx].suffix);
                                    if let Some(pane) = this
                                        .tabs
                                        .get_mut(this.active_tab)
                                        .and_then(|g| g.active_pane_mut())
                                    {
                                        pane.write_bytes(chunk.into_bytes());
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                if (mods.alt && key == "down")
                                    || (mods.control && !mods.platform && key == "n")
                                {
                                    this.suggest_selected = (idx + 1) % suggestions.len();
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                if (mods.alt && key == "up")
                                    || (mods.control && !mods.platform && key == "p")
                                {
                                    this.suggest_selected =
                                        (idx + suggestions.len() - 1) % suggestions.len();
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                if key == "escape" {
                                    this.suggest_dismissed_input = Some(ctx.input);
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                            }
                        }
                    }
                }

                if let Some(group) = this.tabs.get_mut(this.active_tab) {
                    if let Some(pane) = group.active_pane_mut() {
                        // GPUI drops Caps Lock from key_char; pass the live
                        // window state so handle_terminal_key can re-apply
                        // it to a-z.
                        if handle_terminal_key(pane, ev, window.capslock().on, cx) {
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                }
            }))
            .child(titlebar)
            .child(body);
        // Always mounted: the height spring inside animates 300 <-> 0.
        root = root.child(self.render_sftp_bottom_panel(p, cx));
        root = root.child(status_bar);

        if self.palette_open {
            root = root.child(self.render_palette_overlay(p, cx));
        }
        if self.settings_open {
            root = root.child(self.render_settings_modal(p, cx));
        }
        if self.update_modal_open {
            root = root.child(self.render_update_modal(p, cx));
        }
        if self.reset_prefs_confirm {
            root = root.child(self.render_reset_confirm(p, cx));
        }
        if let Some(pending) = &self.sftp.confirm_delete {
            root = root.child(self.render_delete_confirm(p, pending, cx));
        }
        if let Some(pending) = &self.confirm_delete_host {
            root = root.child(self.render_host_delete_confirm(p, pending, cx));
        }
        if self.confirm_overwrite.is_some() {
            root = root.child(self.render_overwrite_confirm(p, cx));
        }
        if self.context_menu.is_some() {
            root = root.child(self.render_context_menu(p, window, cx));
        }
        if self.zoom_hud_at.is_some() {
            let is_default_size = (self.font_size_px - 13.5).abs() < 0.05;
            let size_text = if self.font_size_px.fract().abs() < 0.05 {
                format!("{} px", self.font_size_px as i32)
            } else {
                format!("{:.1} px", self.font_size_px)
            };
            root = root.child(
                div()
                    .absolute()
                    .bottom(px(34.0))
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("zoom-hud")
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(999.0))
                            .bg(if p.is_light {
                                c(0xffffffeb)
                            } else {
                                c(0x282b33eb)
                            })
                            .shadow_md()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.5))
                                    .text_color(p.text_primary)
                                    .child(format!("字体 {size_text}")),
                            )
                            .when(!is_default_size, |el| {
                                el.child(div().w(px(1.0)).h(px(11.0)).bg(p.border_subtle))
                                    .child(
                                        div()
                                            .id("zoom-hud-reset")
                                            .cursor_pointer()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.accent)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_font_size(13.5);
                                                cx.notify();
                                            }))
                                            .child("重置"),
                                    )
                            }),
                    ),
            );
        } else if let Some(msg) = &self.toast_msg {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px(36.0))
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px_3()
                            .py_1p5()
                            .rounded(px(8.0))
                            .bg(c(0x1d1d1fe6))
                            .text_color(c(0xffffffff))
                            .text_size(px(12.0))
                            .child(msg.clone()),
                    ),
            );
        }

        root
    }
}

/// Expand a prompt-style remote path (`~`, `~/x`, `.`) with the known
/// remote home directory, and drop trailing slashes. With no known home
/// the path is returned unchanged so the remote shell can still expand
/// `~` itself.
fn normalize_remote_path(path: &str, home: Option<&str>) -> String {
    let t = path.trim();
    if t == "~" || t == "." {
        return home.map(|h| h.to_string()).unwrap_or_else(|| t.to_string());
    }
    if let Some(rest) = t.strip_prefix("~/") {
        if let Some(h) = home {
            return format!("{}/{}", h.trim_end_matches('/'), rest);
        }
        return t.to_string();
    }
    let stripped = t.trim_end_matches('/');
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

fn open_main_window(cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1240.0), px(780.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            app_owns_titlebar_drag: true,
            titlebar: Some(TitlebarOptions {
                title: Some("WeShell".into()),
                appears_transparent: true,
                #[cfg(target_os = "macos")]
                traffic_light_position: Some(point(px(14.0), px(11.0))),
                #[cfg(not(target_os = "macos"))]
                traffic_light_position: None,
            }),
            ..Default::default()
        },
        |window, cx| cx.new(|cx| WeShellApp::new(window, cx)),
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

fn main() {
    let app = application().with_assets(WeShellAssets);
    app.on_reopen(|cx: &mut App| {
        if cx.windows().is_empty() {
            open_main_window(cx);
        } else {
            cx.activate(true);
        }
    });
    app.run(|cx: &mut App| {
        open_main_window(cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_remote_path_expands_home() {
        let home = Some("/home/user");
        assert_eq!(normalize_remote_path("~", home), "/home/user");
        assert_eq!(
            normalize_remote_path("~/Developer", home),
            "/home/user/Developer"
        );
        assert_eq!(normalize_remote_path(".", home), "/home/user");
        assert_eq!(normalize_remote_path("/etc", home), "/etc");
        assert_eq!(normalize_remote_path("/etc/", home), "/etc");
        assert_eq!(normalize_remote_path("/", home), "/");
        // Unknown home: `~` stays as-is so the remote shell can expand it.
        assert_eq!(normalize_remote_path("~", None), "~");
        assert_eq!(normalize_remote_path("~/a", None), "~/a");
        assert_eq!(normalize_remote_path(".", None), ".");
    }

    #[test]
    fn prompt_home_and_resolved_home_compare_equal() {
        // The exact flip-flop that kept "正在加载远程目录..." on screen
        // forever: prompt `~` vs listing `/home/user`.
        let home = Some("/home/user");
        assert_eq!(
            normalize_remote_path("~", home),
            normalize_remote_path("/home/user", home)
        );
        assert_eq!(
            normalize_remote_path("~/Developer", home),
            normalize_remote_path("/home/user/Developer", home)
        );
    }

    #[test]
    fn tab_strip_padding_clears_traffic_lights_only_when_windowed() {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(tab_strip_padding_px(false), 78.0);
            assert_eq!(tab_strip_padding_px(true), 12.0);
            // Fullscreen padding must be smaller than the windowed one, so
            // the strip actually slides left when entering fullscreen.
            assert!(tab_strip_padding_px(true) < tab_strip_padding_px(false));
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(tab_strip_padding_px(false), 12.0);
            assert_eq!(tab_strip_padding_px(true), 12.0);
        }
    }

    #[test]
    fn sidebar_width_is_zero_when_closed() {
        assert_eq!(sidebar_width_px(true), 252.0);
        assert_eq!(sidebar_width_px(false), 0.0);
    }

    #[test]
    fn remote_join_keeps_root_absolute() {
        assert_eq!(WeShellApp::remote_join("/", "etc"), "/etc");
        assert_eq!(WeShellApp::remote_join("/home/user", "a"), "/home/user/a");
        assert_eq!(WeShellApp::remote_join("/home/user/", "a"), "/home/user/a");
        assert_eq!(WeShellApp::remote_join(".", "a"), "a");
    }

    #[test]
    fn expand_tilde_path_uses_home() {
        assert_eq!(
            expand_tilde_path("~/Downloads"),
            dirs::home_dir()
                .map(|h| h.join("Downloads"))
                .unwrap_or_else(|| PathBuf::from("~/Downloads"))
        );
        assert_eq!(expand_tilde_path("/tmp"), PathBuf::from("/tmp"));
        assert_eq!(expand_tilde_path("relative"), PathBuf::from("relative"));
    }

    #[test]
    fn resolve_download_dir_rules() {
        // Configured dir wins.
        let d = resolve_download_dir(&Some("~/Downloads".to_string()));
        assert_eq!(d, Some(expand_tilde_path("~/Downloads")));
        // Empty / whitespace config = unconfigured: caller pops the picker.
        assert_eq!(resolve_download_dir(&Some("   ".to_string())), None);
        assert_eq!(resolve_download_dir(&None), None);
    }

    #[test]
    fn download_dir_display_rules() {
        assert_eq!(download_dir_display(&Some("~/Downloads".to_string())), "~/Downloads");
        assert_eq!(download_dir_display(&None), "未配置（每次下载时选择）");
        assert_eq!(
            download_dir_display(&Some("   ".to_string())),
            "未配置（每次下载时选择）"
        );
    }

    #[test]
    fn remote_dir_target_needs_absolute_path() {
        // Listed from the resolved home: absolute, navigable.
        assert_eq!(
            WeShellApp::remote_dir_target("/home/user", "Developer", Some("/home/user")),
            Ok("/home/user/Developer".to_string())
        );
        // Listed from root: stays absolute.
        assert_eq!(
            WeShellApp::remote_dir_target("/", "etc", Some("/home/user")),
            Ok("/etc".to_string())
        );
        // Listed path still relative and home unknown (first listing
        // never resolved): refuse with a reason instead of sending a
        // path the remote shell could resolve against the wrong cwd.
        let err = WeShellApp::remote_dir_target(".", "Developer", None).unwrap_err();
        assert!(err.contains("还没确认"), "{err}");
        let err = WeShellApp::remote_dir_target("~", "Developer", None).unwrap_err();
        assert!(err.contains("还没确认"), "{err}");
    }
}
