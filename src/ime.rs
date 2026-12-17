//! IME (marked-text) document model for the terminal and the custom
//! input boxes.
//!
//! macOS Chinese input (pinyin etc.) goes through NSTextInputClient:
//! while the user is composing, the input method calls
//! `setMarkedText` (grouping) and only on confirmation `insertText`
//! (commit). This module holds that composition state and the UTF-16
//! helpers the NSTextInputClient protocol needs (all offsets are UTF-16
//! code units: CJK characters count 1, emoji count 2).
//!
//! Everything here is pure state — no GPUI types — so it is unit
//! testable. The GPUI `EntityInputHandler` implementation in `main.rs`
//! drives it; the terminal canvas in `terminal_view.rs` renders the
//! marked text from it.

use std::ops::Range;

/// Length of `s` in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Substring of `s` for a UTF-16 range. The end is clamped to the
/// document length; a start past the end returns `None` (the range
/// names no text). A range never splits a surrogate pair: offsets are
/// resolved per `char`, so a boundary inside an astral character
/// snaps to that character's start.
pub fn utf16_substring(s: &str, range: Range<usize>) -> Option<String> {
    let len = utf16_len(s);
    if range.start > len {
        return None;
    }
    let end = range.end.min(len);
    if range.start >= end {
        return Some(String::new());
    }
    let mut out = String::new();
    let mut offset = 0usize;
    for ch in s.chars() {
        let ch_len = ch.len_utf16();
        if offset >= range.start && offset < end {
            out.push(ch);
        }
        offset += ch_len;
        if offset >= end {
            break;
        }
    }
    Some(out)
}

/// Replace the UTF-16 `range` of `s` with `replacement`. The end is
/// clamped like in [`utf16_substring`]; a start past the end returns
/// `None`.
pub fn utf16_replace(s: &str, range: Range<usize>, replacement: &str) -> Option<String> {
    let len = utf16_len(s);
    if range.start > len {
        return None;
    }
    let end = range.end.min(len);
    let prefix = utf16_substring(s, 0..range.start)?;
    let suffix = utf16_substring(s, end..len).unwrap_or_default();
    Some(format!("{prefix}{replacement}{suffix}"))
}

/// Composition (marked-text) state. At most one composition is live:
/// either in a terminal pane or in the active custom input box. The
/// terminal side remembers which pane it belongs to, so switching
/// panes/tabs can drop a stale composition instead of showing it (or
/// committing it) in the wrong pane.
#[derive(Clone, Debug, Default)]
pub struct ImeState {
    /// Marked text for a terminal pane: composed but NOT yet sent to
    /// the pty. `None` means no terminal composition is live.
    pub term_marked: Option<String>,
    /// Pane id the terminal composition belongs to.
    pub term_pane_id: Option<String>,
    /// Marked text inside the active custom input box. `None` means
    /// no input-box composition is live.
    pub input_marked: Option<String>,
}

impl ImeState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set (or replace) the terminal composition for `pane_id`. An
    /// empty text ends the composition — the input method sends an
    /// empty `setMarkedText` when composition is abandoned.
    pub fn set_term_marked(&mut self, pane_id: &str, text: &str) {
        self.input_marked = None;
        if text.is_empty() {
            self.term_marked = None;
            self.term_pane_id = None;
        } else {
            self.term_marked = Some(text.to_string());
            self.term_pane_id = Some(pane_id.to_string());
        }
    }

    /// Set (or replace) the input-box composition. Empty text ends it.
    pub fn set_input_marked(&mut self, text: &str) {
        self.term_marked = None;
        self.term_pane_id = None;
        if text.is_empty() {
            self.input_marked = None;
        } else {
            self.input_marked = Some(text.to_string());
        }
    }

    /// Cancel the terminal composition without sending anything.
    pub fn clear_term(&mut self) {
        self.term_marked = None;
        self.term_pane_id = None;
    }

    /// Cancel the input-box composition without sending anything.
    pub fn clear_input(&mut self) {
        self.input_marked = None;
    }

    /// Cancel every composition (pane/tab switch, mouse click,
    /// overlay opened mid-composition, …). Nothing is sent.
    pub fn clear_all(&mut self) {
        self.clear_term();
        self.clear_input();
    }

    /// Take the terminal composition text for commit (insertText):
    /// returns it and clears the state. `None` when nothing was
    /// composing.
    pub fn take_term_commit(&mut self) -> Option<String> {
        self.term_pane_id = None;
        self.term_marked.take()
    }

    /// UTF-16 length of the live terminal composition (0 when none).
    pub fn term_utf16_len(&self) -> usize {
        self.term_marked.as_deref().map(utf16_len).unwrap_or(0)
    }

    /// Marked range of the live terminal composition inside its
    /// document (the document is just the marked text, so it always
    /// starts at 0). `None` when not composing.
    pub fn term_marked_range(&self) -> Option<Range<usize>> {
        self.term_marked
            .as_deref()
            .map(|m| 0..utf16_len(m))
            .filter(|r| !r.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_len_counts_cjk_as_one_and_emoji_as_two() {
        assert_eq!(utf16_len(""), 0);
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("你好"), 2);
        assert_eq!(utf16_len("a你b"), 3);
        assert_eq!(utf16_len("😀"), 2);
        assert_eq!(utf16_len("你😀好"), 4);
    }

    #[test]
    fn utf16_substring_slices_by_code_units() {
        assert_eq!(utf16_substring("你好世界", 1..3), Some("好世".into()));
        assert_eq!(utf16_substring("你好世界", 0..4), Some("你好世界".into()));
        // End past the document clamps; empty range yields "".
        assert_eq!(utf16_substring("你好", 1..99), Some("好".into()));
        assert_eq!(utf16_substring("你好", 1..1), Some("".into()));
        // Start past the end names no text.
        assert_eq!(utf16_substring("你好", 3..4), None);
        // Astral characters are never split: 0..1 of "😀好" is the
        // emoji's first unit, which resolves to the whole emoji.
        assert_eq!(utf16_substring("😀好", 0..1), Some("😀".into()));
        assert_eq!(utf16_substring("😀好", 1..2), Some("".into()));
        assert_eq!(utf16_substring("😀好", 2..3), Some("好".into()));
    }

    #[test]
    fn utf16_replace_replaces_by_code_units() {
        assert_eq!(
            utf16_replace("你好世界", 1..3, "X"),
            Some("你X界".into())
        );
        assert_eq!(
            utf16_replace("abc", 3..3, "d"),
            Some("abcd".into())
        );
        // End clamps; start past the end is rejected.
        assert_eq!(utf16_replace("ab", 1..99, "c"), Some("ac".into()));
        assert_eq!(utf16_replace("ab", 5..6, "c"), None);
        // Astral safety: replacing the emoji's range keeps it whole.
        assert_eq!(
            utf16_replace("a😀b", 1..3, "好"),
            Some("a好b".into())
        );
    }

    #[test]
    fn term_marked_set_take_and_cancel() {
        let mut st = ImeState::new();
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
        st.set_term_marked("pane-1", "ni");
        assert!(st.term_marked.is_some() || st.input_marked.is_some());
        assert_eq!(st.term_utf16_len(), 2);
        assert_eq!(st.term_marked_range(), Some(0..2));
        // Commit takes the text and clears the state.
        assert_eq!(st.take_term_commit(), Some("ni".into()));
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
        assert_eq!(st.take_term_commit(), None);

        // Cancel drops the text without returning it.
        st.set_term_marked("pane-1", "你好");
        assert_eq!(st.term_marked_range(), Some(0..2));
        st.clear_term();
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
        assert_eq!(st.term_marked_range(), None);
        assert_eq!(st.term_utf16_len(), 0);
    }

    #[test]
    fn empty_marked_text_ends_composition() {
        let mut st = ImeState::new();
        st.set_term_marked("pane-1", "ni");
        st.set_term_marked("pane-1", "");
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
        st.set_input_marked("hao");
        assert!(st.term_marked.is_some() || st.input_marked.is_some());
        st.set_input_marked("");
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
    }

    #[test]
    fn term_and_input_compositions_are_exclusive() {
        let mut st = ImeState::new();
        st.set_term_marked("pane-1", "ni");
        assert_eq!(st.term_pane_id.as_deref(), Some("pane-1"));
        st.set_input_marked("hao");
        assert!(!st.term_marked.is_some());
        assert!(st.term_pane_id.is_none());
        assert_eq!(st.input_marked.as_deref(), Some("hao"));
        st.set_term_marked("pane-2", "wo");
        assert!(st.input_marked.is_none());
        assert_eq!(st.term_pane_id.as_deref(), Some("pane-2"));
    }

    #[test]
    fn clear_all_drops_both_sides() {
        let mut st = ImeState::new();
        st.set_term_marked("pane-1", "ni");
        st.clear_all();
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
        st.set_input_marked("hao");
        st.clear_all();
        assert!(st.term_marked.is_none() && st.input_marked.is_none());
    }
}
