//! The single-line text-field model every editor in the
//! window shares: search, the rate box, the text prompt and
//! the type-to-confirm field. Pure state, no Windows calls,
//! so the caret rules are unit-tested on any host.
//!
//! Positions are byte indices on char boundaries, in
//! logical order. Movement never splits a char (a scalar
//! value is the unit: a combining mark steps on its own),
//! and RTL text is edited in logical order, so it can
//! never be reversed or corrupted by caret movement; the
//! renderer shapes it. Selection is an anchor plus the
//! caret: equal means no selection, and Shift movement
//! moves only the caret, exactly like a Windows edit box.

use std::ops::Deref;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    text: String,
    caret: usize,
    anchor: usize,
    /// Byte index of the first visible char at the last
    /// paint: the scroll hint the next paint starts from,
    /// so the window only moves when the caret leaves it.
    scroll: usize,
}

impl Deref for TextEdit {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl From<String> for TextEdit {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for TextEdit {
    fn from(text: &str) -> Self {
        Self::new(text.to_string())
    }
}

/// The largest char boundary at or before `pos`, clamped
/// into the text. Every position entering the model is
/// snapped through here, so a stale offset from a replaced
/// value can never split a char or panic a slice.
fn snap(text: &str, pos: usize) -> usize {
    let mut pos = pos.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn prev_boundary(text: &str, pos: usize) -> usize {
    let pos = snap(text, pos);
    text[..pos]
        .char_indices()
        .next_back()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn next_boundary(text: &str, pos: usize) -> usize {
    let pos = snap(text, pos);
    text[pos..]
        .chars()
        .next()
        .map(|c| pos + c.len_utf8())
        .unwrap_or(text.len())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

/// Ctrl+Left / Ctrl+Backspace target: the start of the word
/// before `pos`. Trailing spaces belong to the word they
/// follow ("google chrome  " steps to the start of
/// "chrome"), a punctuation run is its own word ("foo.bar"
/// steps to "bar", then ".", then "foo"), and the space
/// before the word stays.
pub fn prev_word_boundary(text: &str, pos: usize) -> usize {
    let mut i = snap(text, pos);
    while i > 0 {
        let p = prev_boundary(text, i);
        if class(text[p..].chars().next().unwrap()) != Class::Space {
            break;
        }
        i = p;
    }
    if i == 0 {
        return 0;
    }
    let want = class(text[prev_boundary(text, i)..].chars().next().unwrap());
    while i > 0 {
        let p = prev_boundary(text, i);
        if class(text[p..].chars().next().unwrap()) != want {
            break;
        }
        i = p;
    }
    i
}

/// Ctrl+Right / Ctrl+Delete target: the start of the next
/// word after `pos`. From inside a word it skips the rest
/// of the word and the spaces after it ("foo bar" lands on
/// "bar"); from punctuation it lands past the run and its
/// spaces ("foo. bar" steps to ".", then "bar").
pub fn next_word_boundary(text: &str, pos: usize) -> usize {
    let mut i = snap(text, pos);
    if i >= text.len() {
        return text.len();
    }
    let first = class(text[i..].chars().next().unwrap());
    if first != Class::Space {
        while i < text.len() {
            let c = text[i..].chars().next().unwrap();
            if class(c) != first {
                break;
            }
            i += c.len_utf8();
        }
    }
    while i < text.len() {
        let c = text[i..].chars().next().unwrap();
        if class(c) != Class::Space {
            break;
        }
        i += c.len_utf8();
    }
    i
}

/// The caret position a click at `x` (relative to the text
/// origin) lands on, given the painted boundaries as
/// (byte position, x) pairs in order: the nearest boundary,
/// with the midpoint of a char belonging to its right side,
/// like a Windows edit box. Outside the ends it clamps to
/// the first or last visible boundary.
pub fn caret_at_x(bounds: &[(usize, i32)], x: i32) -> usize {
    let Some(&(first, _)) = bounds.first() else {
        return 0;
    };
    for pair in bounds.windows(2) {
        let (pos, bx) = pair[0];
        let next_x = pair[1].1;
        if 2 * x < bx + next_x {
            return pos;
        }
    }
    bounds.last().map(|&(pos, _)| pos).unwrap_or(first)
}

/// Join a UTF-16 surrogate pair from two WM_CHAR
/// messages into the char they encode. None for anything
/// that is not a high+low pair, so a lone surrogate is
/// dropped instead of inserted as a replacement char.
pub fn join_surrogates(high: u32, low: u32) -> Option<char> {
    if !(0xD800..0xDC00).contains(&high) || !(0xDC00..0xE000).contains(&low) {
        return None;
    }
    char::from_u32(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))
}

/// The system caret blink interval, sanitized: 0 and
/// INFINITE (u32::MAX) mean the caret never blinks, and a
/// near-zero interval is floored so a hostile or broken
/// setting cannot repaint the window in a storm.
pub fn blink_ms(raw: u32) -> Option<u32> {
    match raw {
        0 | u32::MAX => None,
        r => Some(r.max(100)),
    }
}

impl TextEdit {
    /// A field holding `text`, caret at the end, nothing
    /// selected: where typing continues.
    pub fn new(text: String) -> Self {
        let end = text.len();
        Self {
            text,
            caret: end,
            anchor: end,
            scroll: 0,
        }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn scroll(&self) -> usize {
        self.scroll
    }

    pub fn set_scroll(&mut self, scroll: usize) {
        self.scroll = snap(&self.text, scroll);
    }

    /// The selection as an ordered byte range; empty when
    /// the anchor sits on the caret.
    pub fn selection(&self) -> (usize, usize) {
        (self.anchor.min(self.caret), self.anchor.max(self.caret))
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.caret
    }

    pub fn selected_text(&self) -> &str {
        let (lo, hi) = self.selection();
        &self.text[lo..hi]
    }

    pub fn char_count(&self) -> usize {
        self.text.chars().count()
    }

    /// How many more characters fit under `cap`, counting
    /// the selection as already gone: typing or pasting
    /// over a selection in a full field still works.
    pub fn room(&self, cap: usize) -> usize {
        let kept = self.char_count() - self.selected_text().chars().count();
        cap.saturating_sub(kept)
    }

    /// Replace the whole value (a prefill, a clear). The
    /// caret lands at the end, selected whole when
    /// `select_all` — how a value field opens, so typing
    /// replaces the value it was prefilled with.
    pub fn set_text(&mut self, text: String, select_all: bool) {
        self.caret = text.len();
        self.anchor = if select_all { 0 } else { text.len() };
        self.text = text;
        self.scroll = 0;
    }

    pub fn clear(&mut self) {
        self.set_text(String::new(), false);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
    }

    /// Place the caret at `pos` with no selection: a click.
    pub fn collapse_to(&mut self, pos: usize) {
        self.caret = snap(&self.text, pos);
        self.anchor = self.caret;
    }

    /// Move only the caret to `pos`, keeping the anchor:
    /// Shift+click and selection drag.
    pub fn extend_to(&mut self, pos: usize) {
        self.caret = snap(&self.text, pos);
    }

    fn move_to(&mut self, pos: usize, extend: bool) {
        self.caret = snap(&self.text, pos);
        if !extend {
            self.anchor = self.caret;
        }
    }

    /// Left: one char back, or collapse a selection to its
    /// start. Shift extends instead.
    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (lo, _) = self.selection();
            self.move_to(lo, false);
        } else {
            let p = prev_boundary(&self.text, self.caret);
            self.move_to(p, extend);
        }
    }

    /// Right: one char forward, or collapse a selection to
    /// its end. Shift extends instead.
    pub fn move_right(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (_, hi) = self.selection();
            self.move_to(hi, false);
        } else {
            let p = next_boundary(&self.text, self.caret);
            self.move_to(p, extend);
        }
    }

    pub fn home(&mut self, extend: bool) {
        self.move_to(0, extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.move_to(self.text.len(), extend);
    }

    pub fn word_left(&mut self, extend: bool) {
        let p = prev_word_boundary(&self.text, self.caret);
        self.move_to(p, extend);
    }

    pub fn word_right(&mut self, extend: bool) {
        let p = next_word_boundary(&self.text, self.caret);
        self.move_to(p, extend);
    }

    /// Delete the selection, caret at its start. False
    /// when nothing was selected.
    pub fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (lo, hi) = self.selection();
        self.text.replace_range(lo..hi, "");
        self.caret = lo;
        self.anchor = lo;
        true
    }

    /// Insert `s` at the caret, replacing the selection,
    /// truncated to the room under `cap` characters. An
    /// insert that fits nothing changes nothing — the
    /// selection survives a keystroke the field refuses.
    pub fn insert_str(&mut self, s: &str, cap: usize) -> bool {
        let add: String = s.chars().take(self.room(cap)).collect();
        if add.is_empty() {
            return false;
        }
        self.delete_selection();
        let at = self.caret;
        self.text.insert_str(at, &add);
        self.caret = at + add.len();
        self.anchor = self.caret;
        true
    }

    pub fn insert_char(&mut self, ch: char, cap: usize) -> bool {
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf), cap)
    }

    /// Backspace: the selection, else the char before the
    /// caret.
    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret == 0 {
            return false;
        }
        let p = prev_boundary(&self.text, self.caret);
        self.text.replace_range(p..self.caret, "");
        self.caret = p;
        self.anchor = p;
        true
    }

    /// Delete: the selection, else the char after the
    /// caret.
    pub fn delete(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret >= self.text.len() {
            return false;
        }
        let n = next_boundary(&self.text, self.caret);
        self.text.replace_range(self.caret..n, "");
        true
    }

    /// Ctrl+Backspace: the selection, else back to the
    /// previous word boundary.
    pub fn delete_word_back(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let p = prev_word_boundary(&self.text, self.caret);
        if p == self.caret {
            return false;
        }
        self.text.replace_range(p..self.caret, "");
        self.caret = p;
        self.anchor = p;
        true
    }

    /// Ctrl+Delete: the selection, else forward to the
    /// next word boundary.
    pub fn delete_word_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let n = next_word_boundary(&self.text, self.caret);
        if n == self.caret {
            return false;
        }
        self.text.replace_range(self.caret..n, "");
        true
    }

    /// Ctrl+X: the selected text, removed. None (and no
    /// change) when nothing is selected, so the clipboard
    /// is never emptied by a cut that cut nothing.
    pub fn cut(&mut self) -> Option<String> {
        if !self.has_selection() {
            return None;
        }
        let s = self.selected_text().to_string();
        self.delete_selection();
        Some(s)
    }

    /// The visible byte window for a field `view_w` pixels
    /// wide, starting from the `hint` scroll offset of the
    /// last paint. The caret is always inside: the window
    /// keeps the hint while the caret stays in view, jumps
    /// the least it can when the caret leaves either side,
    /// and pulls back to fill the field when the tail
    /// shrinks under it, so no blank gap opens at the end.
    /// `measure` is the pixel width of a slice in the
    /// field's font.
    pub fn visible_range(
        &self,
        hint: usize,
        view_w: i32,
        measure: impl Fn(&str) -> i32,
    ) -> (usize, usize) {
        if view_w <= 0 {
            let at = snap(&self.text, self.caret);
            return (at, at);
        }
        let mut start = snap(&self.text, hint);
        if self.caret < start {
            start = self.caret;
        }
        // Caret past the right edge: advance the start
        // until the caret fits, landing it on the edge.
        while start < self.caret && measure(&self.text[start..self.caret]) > view_w {
            start = next_boundary(&self.text, start);
        }
        // Fill from the left only when the tail leaves a
        // blank gap: a tail that shrank (deletes, a wider
        // field) shows its context again instead of a gap,
        // but a caret clicked mid-text keeps the window it
        // was clicked in, context on both sides.
        while start > 0 && measure(&self.text[start..]) < view_w {
            start = prev_boundary(&self.text, start);
        }
        let mut end = self.caret;
        while end < self.text.len() {
            let n = next_boundary(&self.text, end);
            if measure(&self.text[start..n]) > view_w {
                break;
            }
            end = n;
        }
        // One char always shows, clipped by the field if
        // it alone is wider than the view: a blank field
        // with a caret in it reads as empty.
        if end == start && end < self.text.len() {
            end = next_boundary(&self.text, end);
        }
        (start, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(text: &str, caret: usize) -> TextEdit {
        let mut e = TextEdit::new(text.to_string());
        e.collapse_to(caret);
        e
    }

    #[test]
    fn typing_inserts_at_the_caret_and_replaces_the_selection() {
        let mut e = edit("chrome", 3);
        assert!(e.insert_char('X', 64));
        assert_eq!(e.text(), "chrXome");
        assert_eq!(e.caret(), 4);
        // Selection replaced whole, caret after the insert.
        e.anchor = 0;
        e.caret = 4;
        assert!(e.insert_str("fire", 64));
        assert_eq!(e.text(), "fireome");
        assert_eq!((e.anchor, e.caret()), (4, 4));
        // Empty insert is not a delete.
        e.select_all();
        assert!(!e.insert_str("", 64));
        assert_eq!(e.text(), "fireome");
        assert!(e.has_selection());
    }

    #[test]
    fn the_cap_counts_characters_and_credits_the_selection() {
        let mut e = edit("café", 5);
        assert_eq!(e.char_count(), 4);
        assert!(!e.insert_char('x', 4), "full field refuses");
        assert_eq!(e.text(), "café");
        // Selecting two chars in a full field frees two.
        e.anchor = 0;
        e.caret = 2;
        assert_eq!(e.room(4), 2);
        assert!(e.insert_str("xyz", 4), "truncated to the room");
        assert_eq!(e.text(), "xyfé");
        assert_eq!(e.caret(), 2);
        // A refused insert keeps the selection.
        let mut e = edit("abcd", 4);
        e.anchor = 2;
        assert!(!e.insert_str("z", 2), "cap below the kept text");
        assert_eq!(e.selected_text(), "cd");
    }

    #[test]
    fn arrows_collapse_a_selection_and_shift_extends_it() {
        let mut e = edit("abcdef", 5);
        e.anchor = 2;
        e.move_left(false);
        assert_eq!((e.anchor, e.caret()), (2, 2), "collapse to start");
        e.anchor = 2;
        e.caret = 5;
        e.move_right(false);
        assert_eq!((e.anchor, e.caret()), (5, 5), "collapse to end");
        // Shift+Right grows, Shift+Left shrinks past the
        // anchor to the other side.
        let mut e = edit("abcdef", 3);
        e.move_right(true);
        e.move_right(true);
        assert_eq!(e.selected_text(), "de");
        e.move_left(true);
        e.move_left(true);
        e.move_left(true);
        assert_eq!((e.anchor, e.caret()), (3, 2));
        assert_eq!(e.selected_text(), "c");
        // Ends clamp.
        e.home(true);
        assert_eq!(e.caret(), 0);
        e.move_left(true);
        assert_eq!(e.caret(), 0);
        e.end(false);
        assert_eq!((e.anchor, e.caret()), (6, 6));
        e.move_right(false);
        assert_eq!(e.caret(), 6);
        // Shift+Home / Shift+End select to the edges.
        let mut e = edit("abcdef", 3);
        e.home(true);
        assert_eq!(e.selected_text(), "abc");
        let mut e = edit("abcdef", 3);
        e.end(true);
        assert_eq!(e.selected_text(), "def");
    }

    #[test]
    fn backspace_and_delete_take_the_selection_or_one_char() {
        let mut e = edit("abcdef", 3);
        assert!(e.backspace());
        assert_eq!(e.text(), "abdef");
        assert_eq!(e.caret(), 2);
        assert!(e.delete());
        assert_eq!(e.text(), "abef");
        assert_eq!(e.caret(), 2);
        e.anchor = 0;
        e.caret = 4;
        assert!(e.backspace());
        assert_eq!(e.text(), "");
        assert!(!e.backspace());
        assert!(!e.delete());
        // Delete with a selection, caret at its start.
        let mut e = edit("abcdef", 5);
        e.anchor = 2;
        assert!(e.delete());
        assert_eq!(e.text(), "abf");
        assert_eq!(e.caret(), 2);
    }

    #[test]
    fn word_steps_and_word_deletes_match_windows() {
        // The exact cases the old end-only Ctrl+Backspace
        // was pinned to, now from any caret.
        let mut e = TextEdit::new("google chrome".into());
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "google ");
        let mut e = TextEdit::new("google chrome  ".into());
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "google ");
        let mut e = TextEdit::new("foo.bar".into());
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "foo.");
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "foo");
        let mut e = TextEdit::new("my_app café".into());
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "my_app ");
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "");
        let mut e = TextEdit::new("   ".into());
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "");
        // Ctrl+Left / Ctrl+Right land on word starts.
        let mut e = edit("foo. bar baz", 12);
        e.word_left(false);
        assert_eq!(e.caret(), 9);
        e.word_left(false);
        assert_eq!(e.caret(), 5);
        e.word_left(false);
        assert_eq!(e.caret(), 3, "the dot is its own word");
        e.word_left(false);
        assert_eq!(e.caret(), 0);
        e.word_right(false);
        assert_eq!(e.caret(), 3);
        e.word_right(false);
        assert_eq!(e.caret(), 5);
        e.word_right(false);
        assert_eq!(e.caret(), 9);
        e.word_right(false);
        assert_eq!(e.caret(), 12);
        // Mid-word, both directions.
        let mut e = edit("google chrome", 8);
        e.word_left(false);
        assert_eq!(e.caret(), 7);
        let mut e = edit("google chrome", 8);
        e.word_right(false);
        assert_eq!(e.caret(), 13);
        // Ctrl+Delete takes the word and its trailing space.
        let mut e = edit("foo bar", 0);
        assert!(e.delete_word_forward());
        assert_eq!(e.text(), "bar");
        let mut e = edit("foo.bar", 0);
        assert!(e.delete_word_forward());
        assert_eq!(e.text(), ".bar");
        assert!(e.delete_word_forward());
        assert_eq!(e.text(), "bar");
        // A selection beats the word rule, both ways.
        let mut e = edit("foo bar", 7);
        e.anchor = 4;
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "foo ");
        let mut e = edit("foo bar", 0);
        e.extend_to(3);
        assert!(e.delete_word_forward());
        assert_eq!(e.text(), " bar");
        // Shift+Ctrl+Left extends by words.
        let mut e = edit("foo bar baz", 11);
        e.word_left(true);
        assert_eq!(e.selected_text(), "baz");
    }

    #[test]
    fn unicode_and_rtl_never_split_a_char() {
        // 2-byte, 4-byte (surrogate pair) and combining
        // chars step whole; positions stay on boundaries.
        let mut e = TextEdit::new("aé\u{1F600}e\u{301}".into());
        assert_eq!(e.caret(), 1 + 2 + 4 + 1 + 2);
        e.move_left(false);
        assert_eq!(e.caret(), 8, "combining mark steps alone");
        e.move_left(false);
        assert_eq!(e.caret(), 7);
        e.move_left(false);
        assert_eq!(e.caret(), 3, "the emoji is one step");
        assert!(e.backspace());
        assert_eq!(e.text(), "a\u{1F600}e\u{301}");
        assert_eq!(e.caret(), 1);
        assert!(e.delete());
        assert_eq!(e.text(), "ae\u{301}");
        // A position inside a char snaps to its start.
        let mut e = edit("café", 4);
        assert_eq!(e.caret(), 3);
        e.extend_to(100);
        assert_eq!(e.caret(), 5);
        // Persian (RTL): logical order in, logical order
        // out; word steps and deletes keep it intact.
        let mut e = TextEdit::new("سلام دنیا".into());
        let end = e.caret();
        e.word_left(false);
        assert_eq!(e.selected_text(), "");
        assert_eq!(&e.text()[e.caret()..end], "دنیا");
        e.end(false);
        assert!(e.delete_word_back());
        assert_eq!(e.text(), "سلام ");
        e.select_all();
        assert_eq!(e.cut().as_deref(), Some("سلام "));
        assert_eq!(e.text(), "");
        // Mixed direction: selection is the logical range.
        let mut e = edit("abc سلام xyz", 4);
        e.extend_to(12);
        assert_eq!(e.selected_text(), "سلام");
    }

    #[test]
    fn cut_and_copy_need_a_selection() {
        let mut e = edit("abcdef", 3);
        assert_eq!(e.cut(), None);
        assert_eq!(e.text(), "abcdef");
        e.extend_to(5);
        assert_eq!(e.selected_text(), "de");
        assert_eq!(e.cut().as_deref(), Some("de"));
        assert_eq!(e.text(), "abcf");
        assert_eq!(e.caret(), 3);
    }

    #[test]
    fn select_all_and_prefill_land_where_windows_puts_them() {
        let mut e = edit("abcdef", 2);
        e.select_all();
        assert_eq!((e.anchor, e.caret()), (0, 6));
        e.set_text("100".into(), true);
        assert_eq!(e.selected_text(), "100");
        e.set_text("100".into(), false);
        assert_eq!((e.anchor, e.caret()), (3, 3));
        e.clear();
        assert_eq!((e.text(), e.caret()), ("", 0));
    }

    #[test]
    fn the_visible_window_follows_the_caret() {
        // Ten pixels a char, a 50px field: five chars show.
        let m = |s: &str| s.chars().count() as i32 * 10;
        let mut e = TextEdit::new("0123456789".into());
        assert_eq!(e.visible_range(0, 50, m), (5, 10), "tail, caret at end");
        e.home(false);
        assert_eq!(e.visible_range(5, 50, m), (0, 5), "Home shows the head");
        // Caret inside the window: the hint stands.
        let e = edit("0123456789", 7);
        assert_eq!(e.visible_range(5, 50, m), (5, 10));
        // Caret one past the edge: the least jump.
        let e = edit("0123456789", 10);
        assert_eq!(e.visible_range(4, 50, m), (5, 10));
        // Deleting down pulls the window back to fill.
        let e = edit("01234", 5);
        assert_eq!(e.visible_range(3, 50, m), (0, 5));
        // Short text never scrolls; empty stays empty.
        let e = edit("abc", 1);
        assert_eq!(e.visible_range(0, 50, m), (0, 3));
        let e = TextEdit::empty();
        assert_eq!(e.visible_range(0, 50, m), (0, 0));
        // A stale hint past the end clamps to the caret.
        let e = edit("abc", 3);
        assert_eq!(e.visible_range(99, 50, m), (0, 3));
        // One char wider than the field still shows.
        let e = edit("abcdef", 0);
        assert_eq!(e.visible_range(0, 5, m), (0, 1));
        // Zero width is a caret-only window, never a panic.
        let e = edit("abc", 2);
        assert_eq!(e.visible_range(0, 0, m), (2, 2));
    }

    #[test]
    fn a_click_lands_on_the_nearest_boundary() {
        let bounds = [(0, 0), (1, 10), (2, 25), (3, 35)];
        assert_eq!(caret_at_x(&bounds, -5), 0);
        assert_eq!(caret_at_x(&bounds, 4), 0);
        assert_eq!(caret_at_x(&bounds, 5), 1, "midpoint goes right");
        assert_eq!(caret_at_x(&bounds, 17), 1);
        assert_eq!(caret_at_x(&bounds, 18), 2);
        assert_eq!(caret_at_x(&bounds, 100), 3);
        assert_eq!(caret_at_x(&[], 10), 0);
    }

    #[test]
    fn surrogate_pairs_join_and_lone_ones_drop() {
        assert_eq!(join_surrogates(0xD83D, 0xDE00), Some('\u{1F600}'));
        assert_eq!(join_surrogates(0xD83D, 0x0041), None);
        assert_eq!(join_surrogates(0x0041, 0xDE00), None);
        assert_eq!(join_surrogates(0xDE00, 0xD83D), None);
    }

    #[test]
    fn blink_intervals_are_sanitized() {
        assert_eq!(blink_ms(530), Some(530));
        assert_eq!(blink_ms(0), None);
        assert_eq!(blink_ms(u32::MAX), None);
        assert_eq!(blink_ms(1), Some(100));
    }
}
