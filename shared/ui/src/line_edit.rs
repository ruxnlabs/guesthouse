//! One line of text being edited: the text, the selection, and the part an input method is still
//! composing. No GPUI here: the window feeds it keys and the platform's input handler calls, and
//! draws what it holds (`text_field.rs`).
//!
//! Offsets are UTF-8 byte offsets on grapheme boundaries; the input handler's are UTF-16, and the
//! `utf16` helpers convert.

use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// The text of the field with the caret, and what is selected and composed in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineEdit {
    pub text: String,
    /// What is selected; empty is the caret. The caret is at its end, or its start when `reversed`.
    pub selection: Range<usize>,
    pub reversed: bool,
    /// What an input method is composing (preedit), shown underlined and not yet sent to the host.
    pub marked: Option<Range<usize>>,
}

/// What a key did to the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyEditOutcome {
    /// The text changed: send it to the host.
    Changed,
    /// Only the caret or the selection moved.
    Moved,
    /// Ctrl+C: this goes to the clipboard.
    Copy(String),
    /// Ctrl+X: this goes to the clipboard, and the text changed.
    Cut(String),
    /// Ctrl+V: the window reads the clipboard and calls `insert`.
    Paste,
    /// Enter.
    Submit,
    /// Escape.
    Escape,
    /// Not an editing key. A printable one reaches the line through the input handler instead.
    Ignored,
}

/// The modifiers that change what an editing key does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EditMods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl LineEdit {
    /// `text` with the caret at its end.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let end = text.len();
        Self { text, selection: end..end, reversed: false, marked: None }
    }

    /// Where the caret is.
    pub fn caret(&self) -> usize {
        if self.reversed { self.selection.start } else { self.selection.end }
    }

    /// The selected text.
    pub fn selected(&self) -> &str {
        &self.text[self.selection.clone()]
    }

    /// The host's value replaces the text; the caret stays where it was, or at the end if the
    /// text is now shorter.
    pub fn set_text(&mut self, text: String) {
        if text == self.text {
            return;
        }
        let at = self.caret().min(text.len());
        self.text = text;
        let at = self.boundary_at_or_before(at);
        self.selection = at..at;
        self.reversed = false;
        self.marked = None;
    }

    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.reversed = false;
    }

    /// Moves the caret to `to`; with `extend`, the selection's other end stays.
    pub fn move_to(&mut self, to: usize, extend: bool) {
        let to = self.boundary_at_or_before(to.min(self.text.len()));
        if !extend {
            self.selection = to..to;
            self.reversed = false;
            return;
        }
        let anchor = if self.reversed { self.selection.end } else { self.selection.start };
        if to < anchor {
            self.selection = to..anchor;
            self.reversed = true;
        } else {
            self.selection = anchor..to;
            self.reversed = false;
        }
    }

    /// Committed text in place of `range`, else of what is composed, else of the selection. Ends
    /// any composing. Line breaks and other control characters are dropped.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = self.target(range);
        let clean = clean(new);
        self.text.replace_range(range.clone(), &clean);
        let at = range.start + clean.len();
        self.selection = at..at;
        self.reversed = false;
        self.marked = None;
    }

    /// Text an input method is composing in place of `range` (else of what is composed, else of
    /// the selection), with `selected` inside it, relative to `new`.
    pub fn replace_and_mark(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        selected: Option<Range<usize>>,
    ) {
        let range = self.target(range);
        let clean = clean(new);
        self.text.replace_range(range.clone(), &clean);
        self.marked = (!clean.is_empty()).then(|| range.start..range.start + clean.len());
        let inner = selected.map(|s| s.start.min(clean.len())..s.end.min(clean.len()));
        self.selection = match inner {
            Some(s) => range.start + s.start..range.start + s.end.max(s.start),
            None => range.start + clean.len()..range.start + clean.len(),
        };
        self.reversed = false;
    }

    /// What was composed stays as it is, as committed text.
    pub fn unmark(&mut self) {
        self.marked = None;
    }

    /// Typed or pasted text at the caret.
    pub fn insert(&mut self, new: &str) {
        self.replace(None, new);
    }

    /// One key on the line, if it is an editing key.
    pub fn key(&mut self, key: &str, mods: EditMods) -> KeyEditOutcome {
        // On Windows/Linux, Alt is reserved for desktop/IME shortcuts; on macOS, Option+arrow/delete
        // moves and deletes by word while Option+printable still falls through to the input handler.
        let mac_option_nav = cfg!(target_os = "macos")
            && mods.alt
            && !mods.ctrl
            && matches!(key, "left" | "right" | "backspace" | "delete");
        if mods.alt && !mac_option_nav {
            return KeyEditOutcome::Ignored;
        }
        let shift = mods.shift;
        let line_jump = cfg!(target_os = "macos") && mods.ctrl;
        let word = if cfg!(target_os = "macos") { mods.alt } else { mods.ctrl };
        match key {
            "enter" => return KeyEditOutcome::Submit,
            "escape" => return KeyEditOutcome::Escape,
            _ => {}
        }
        if mods.ctrl && !shift {
            match key {
                "a" => {
                    self.select_all();
                    return KeyEditOutcome::Moved;
                }
                "c" => return KeyEditOutcome::Copy(self.selected().to_owned()),
                "x" => {
                    let cut = self.selected().to_owned();
                    if cut.is_empty() {
                        return KeyEditOutcome::Moved;
                    }
                    self.replace(Some(self.selection.clone()), "");
                    return KeyEditOutcome::Cut(cut);
                }
                "v" => return KeyEditOutcome::Paste,
                _ => {}
            }
        }
        self.marked = None;
        let caret = self.caret();
        match key {
            "left" if line_jump => self.move_to(0, shift),
            "right" if line_jump => self.move_to(self.text.len(), shift),
            "left" if !shift && !word && !self.selection.is_empty() => {
                self.move_to(self.selection.start, false)
            }
            "right" if !shift && !word && !self.selection.is_empty() => {
                self.move_to(self.selection.end, false)
            }
            "left" => self.move_to(if word { self.word_before(caret) } else { self.prev(caret) }, shift),
            "right" => self.move_to(if word { self.word_after(caret) } else { self.next(caret) }, shift),
            "home" => self.move_to(0, shift),
            "end" => self.move_to(self.text.len(), shift),
            "backspace" | "delete" => {
                let range = if !self.selection.is_empty() {
                    self.selection.clone()
                } else if key == "backspace" {
                    let start = if line_jump {
                        0
                    } else if word {
                        self.word_before(caret)
                    } else {
                        self.prev(caret)
                    };
                    start..caret
                } else {
                    let end = if line_jump {
                        self.text.len()
                    } else if word {
                        self.word_after(caret)
                    } else {
                        self.next(caret)
                    };
                    caret..end
                };
                if range.is_empty() {
                    return KeyEditOutcome::Moved;
                }
                self.replace(Some(range), "");
                return KeyEditOutcome::Changed;
            }
            _ => return KeyEditOutcome::Ignored,
        }
        KeyEditOutcome::Moved
    }

    /// The UTF-16 offset of byte offset `at`.
    pub fn utf16_of(&self, at: usize) -> usize {
        self.text[..at.min(self.text.len())].encode_utf16().count()
    }

    /// The byte offset of UTF-16 offset `at`, on a character boundary.
    pub fn byte_of_utf16(&self, at: usize) -> usize {
        let mut units = 0;
        for (byte, ch) in self.text.char_indices() {
            if units >= at {
                return byte;
            }
            units += ch.len_utf16();
        }
        self.text.len()
    }

    pub fn utf16_of_range(&self, r: &Range<usize>) -> Range<usize> {
        self.utf16_of(r.start)..self.utf16_of(r.end)
    }

    pub fn bytes_of_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.byte_of_utf16(r.start)..self.byte_of_utf16(r.end)
    }

    fn target(&self, range: Option<Range<usize>>) -> Range<usize> {
        let r = range.or_else(|| self.marked.clone()).unwrap_or_else(|| self.selection.clone());
        let end = r.end.min(self.text.len());
        let start = r.start.min(end);
        start..end
    }

    fn prev(&self, at: usize) -> usize {
        self.text[..at].grapheme_indices(true).next_back().map_or(0, |(i, _)| i)
    }

    fn next(&self, at: usize) -> usize {
        self.text[at..].graphemes(true).next().map_or(at, |g| at + g.len())
    }

    fn boundary_at_or_before(&self, at: usize) -> usize {
        let mut last = 0;
        for (i, _) in self.text.grapheme_indices(true) {
            if i > at {
                return last;
            }
            last = i;
        }
        if at >= self.text.len() { self.text.len() } else { last }
    }

    /// The start of the word before `at`, past any spaces.
    fn word_before(&self, at: usize) -> usize {
        self.text[..at]
            .split_word_bound_indices()
            .rev()
            .find(|(_, w)| !w.trim().is_empty())
            .map_or(0, |(i, _)| i)
    }

    /// The end of the word after `at`, past any spaces.
    fn word_after(&self, at: usize) -> usize {
        self.text[at..]
            .split_word_bound_indices()
            .find(|(_, w)| !w.trim().is_empty())
            .map_or(self.text.len(), |(i, w)| at + i + w.len())
    }
}

/// `text` without line breaks, tabs or other control characters: a field is one line.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: EditMods = EditMods { ctrl: false, shift: false, alt: false };
    const SHIFT: EditMods = EditMods { ctrl: false, shift: true, alt: false };
    const CTRL: EditMods = EditMods { ctrl: true, shift: false, alt: false };

    #[test]
    fn typing_goes_in_at_the_caret_and_replaces_a_selection() {
        let mut e = LineEdit::new("win");
        e.insert("1");
        assert_eq!(e.text, "win1");
        assert_eq!(e.key("left", NONE), KeyEditOutcome::Moved);
        assert_eq!(e.key("left", NONE), KeyEditOutcome::Moved);
        e.insert("-");
        assert_eq!(e.text, "wi-n1");
        assert_eq!(e.key("a", CTRL), KeyEditOutcome::Moved);
        e.insert("u");
        assert_eq!((e.text.as_str(), e.caret()), ("u", 1));
    }

    #[test]
    fn paste_drops_line_breaks() {
        let mut e = LineEdit::new("abc");
        assert_eq!(e.key("v", CTRL), KeyEditOutcome::Paste);
        e.insert("def\r\n");
        assert_eq!(e.text, "abcdef");
    }

    #[test]
    fn backspace_and_delete_take_one_character_or_the_selection() {
        let mut e = LineEdit::new("aé👍🏽b");
        assert_eq!(e.key("backspace", NONE), KeyEditOutcome::Changed);
        assert_eq!(e.text, "aé👍🏽");
        // The thumb with its skin tone is one character on screen, and goes as one.
        assert_eq!(e.key("backspace", NONE), KeyEditOutcome::Changed);
        assert_eq!(e.text, "aé");
        e.key("home", NONE);
        assert_eq!(e.key("delete", NONE), KeyEditOutcome::Changed);
        assert_eq!(e.text, "é");
        e.key("end", SHIFT);
        assert_eq!(e.selected(), "é");
        assert_eq!(e.key("backspace", NONE), KeyEditOutcome::Changed);
        assert_eq!(e.text, "");
        assert_eq!(e.key("backspace", NONE), KeyEditOutcome::Moved);
    }

    #[test]
    fn ctrl_moves_and_deletes_by_word() {
        let word_mod =
            if cfg!(target_os = "macos") { EditMods { ctrl: false, shift: false, alt: true } } else { CTRL };
        let mut e = LineEdit::new("before the update");
        assert_eq!(e.key("backspace", word_mod), KeyEditOutcome::Changed);
        assert_eq!(e.text, "before the ");
        e.key("left", word_mod);
        assert_eq!(e.caret(), "before ".len());
        e.key("right", word_mod);
        assert_eq!(e.caret(), "before the".len());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cmd_moves_and_deletes_to_line_ends_on_macos() {
        let mut e = LineEdit::new("before the update");
        e.key("left", CTRL);
        assert_eq!(e.caret(), 0);
        e.key("right", CTRL);
        assert_eq!(e.caret(), "before the update".len());
        assert_eq!(e.key("backspace", CTRL), KeyEditOutcome::Changed);
        assert_eq!(e.text, "");
    }

    #[test]
    fn shift_selects_either_way_and_cut_copies() {
        let mut e = LineEdit::new("snapshot");
        e.key("left", SHIFT);
        e.key("left", SHIFT);
        assert_eq!((e.selected(), e.reversed), ("ot", true));
        assert_eq!(e.key("c", CTRL), KeyEditOutcome::Copy("ot".into()));
        assert_eq!(e.key("x", CTRL), KeyEditOutcome::Cut("ot".into()));
        assert_eq!(e.text, "snapsh");
        e.key("home", NONE);
        e.key("right", SHIFT);
        assert_eq!((e.selected(), e.reversed), ("s", false));
        // Left with a selection lands at its start without moving further.
        e.key("left", NONE);
        assert_eq!((e.caret(), e.selection.is_empty()), (0, true));
    }

    #[test]
    fn an_input_method_composes_then_commits() {
        // Ctrl+Shift+U, then e, 9: the preedit is "u", "ue", "ue9", then space commits "é".
        let mut e = LineEdit::new("caf");
        e.replace_and_mark(None, "u", None);
        assert_eq!((e.text.as_str(), e.marked.clone()), ("cafu", Some(3..4)));
        e.replace_and_mark(None, "ue9", Some(3..3));
        assert_eq!((e.text.as_str(), e.marked.clone(), e.caret()), ("cafue9", Some(3..6), 6));
        e.replace(None, "é");
        assert_eq!((e.text.as_str(), e.marked.clone(), e.caret()), ("café", None, 5));
        // A dead key: the accent shows marked, then the letter replaces it.
        e.replace_and_mark(None, "´", None);
        e.replace(None, "é");
        assert_eq!(e.text, "caféé");
        // Composing ended by the input method itself keeps what it showed.
        e.replace_and_mark(None, "x", None);
        e.unmark();
        assert_eq!((e.text.as_str(), e.marked.clone()), ("cafééx", None));
    }

    #[test]
    fn utf16_offsets_count_surrogate_pairs_twice() {
        let e = LineEdit::new("a👍b");
        assert_eq!(e.utf16_of(1), 1);
        assert_eq!(e.utf16_of(5), 3);
        assert_eq!(e.byte_of_utf16(3), 5);
        assert_eq!(e.byte_of_utf16(4), 6);
        assert_eq!(e.byte_of_utf16(99), 6);
        assert_eq!(e.bytes_of_utf16(&(1..3)), 1..5);
    }

    #[test]
    fn the_hosts_value_keeps_the_caret_where_it_fits() {
        let mut e = LineEdit::new("before-update");
        e.move_to(6, false);
        e.set_text("before".into());
        assert_eq!(e.caret(), 6);
        e.set_text(String::new());
        assert_eq!(e.caret(), 0);
    }

    #[test]
    fn printable_keys_are_left_to_the_input_handler() {
        let mut e = LineEdit::new("");
        assert_eq!(e.key("a", NONE), KeyEditOutcome::Ignored);
        assert_eq!(e.key("k", CTRL), KeyEditOutcome::Ignored);
        assert_eq!(e.key("enter", NONE), KeyEditOutcome::Submit);
        e.insert("\t");
        assert_eq!(e.text, "");
    }
}
