//! Type-to-confirm: destructive actions ask for the word
//! CONFIRM, typed, not a Yes button. Pure state so the rule
//! is testable: the word must match exactly, case-
//! insensitively, with nothing else in the field.
//!
//! The field has the standard caret and selection, but
//! there is deliberately no way to put text in except one
//! typed letter at a time: no paste, no bulk insert. Copy
//! and cut only take typed letters out, and paste into
//! this field is refused by the window, so a cut word can
//! never be pasted back in — arming always means every
//! letter was typed into this dialog.

use super::textedit::TextEdit;

pub const WORD: &str = "CONFIRM";

/// Letters past the word the field will hold, so a wrong
/// extra letter shows and breaks the match instead of
/// being silently refused at exactly the word's length.
const CAP: usize = WORD.len() + 4;

#[derive(Clone, Debug, Default)]
pub struct Confirm {
    /// What the user has typed so far, with its caret.
    pub edit: TextEdit,
    /// What the dialog is asking about, for the title.
    pub subject: String,
    /// The action to run on accept.
    pub action: ConfirmAction,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConfirmAction {
    #[default]
    None,
    RemoveAll,
    Kill(String),
    DeleteProfile(String),
}

impl Confirm {
    pub fn new(subject: impl Into<String>, action: ConfirmAction) -> Self {
        Self {
            edit: TextEdit::empty(),
            subject: subject.into(),
            action,
        }
    }

    pub fn typed(&self) -> &str {
        self.edit.text()
    }

    /// Feed one typed character. Only letters are kept,
    /// uppercased, inserted at the caret over any
    /// selection, so the field can never hold something
    /// that looks right but is not. A refused character
    /// leaves the selection standing.
    pub fn type_char(&mut self, ch: char) {
        if ch.is_ascii_alphabetic() {
            self.edit.insert_char(ch.to_ascii_uppercase(), CAP);
        }
    }

    /// True only when the field reads exactly CONFIRM.
    pub fn armed(&self) -> bool {
        self.typed().eq_ignore_ascii_case(WORD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(c: &mut Confirm, s: &str) {
        for ch in s.chars() {
            c.type_char(ch);
        }
    }

    #[test]
    fn typing_the_word_arms_it() {
        let mut c = Confirm::new("Remove all rules", ConfirmAction::RemoveAll);
        assert!(!c.armed());
        typed(&mut c, "confirm");
        assert_eq!(c.typed(), "CONFIRM");
        assert!(c.armed());
    }

    #[test]
    fn partial_or_wrong_words_do_not_arm() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        typed(&mut c, "CONFIR");
        assert!(!c.armed());
        c.type_char('X');
        assert!(!c.armed());
        c.edit.backspace();
        c.type_char('M');
        assert!(c.armed());
    }

    #[test]
    fn non_letters_and_spaces_are_ignored() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        typed(&mut c, "CON FIRM!");
        assert_eq!(c.typed(), "CONFIRM");
        assert!(c.armed());
    }

    #[test]
    fn extra_letters_break_the_match() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        typed(&mut c, "CONFIRMS");
        assert!(!c.armed());
    }

    #[test]
    fn caret_edits_still_need_every_letter_typed() {
        // Inserting mid-word, replacing a selection and
        // deleting forward all work — and every letter in
        // the field still arrived one keystroke at a time.
        let mut c = Confirm::new("x", ConfirmAction::Kill("a.exe".into()));
        typed(&mut c, "CONFRM");
        c.edit.move_left(false);
        c.edit.move_left(false);
        c.type_char('I');
        assert_eq!(c.typed(), "CONFIRM");
        assert!(c.armed());
        // Select the wrong letter and type over it.
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        typed(&mut c, "CONFIRX");
        c.edit.move_left(true);
        c.type_char('M');
        assert!(c.armed());
        // Delete forward, then retype.
        c.edit.home(false);
        assert!(c.edit.delete());
        assert_eq!(c.typed(), "ONFIRM");
        assert!(!c.armed());
        c.type_char('C');
        assert!(c.armed());
        // A refused character keeps the selection, so a
        // stray digit cannot clear the word by accident.
        c.edit.select_all();
        c.type_char('7');
        assert_eq!(c.edit.selected_text(), "CONFIRM");
        assert!(c.armed());
        // Cut takes the word out and disarms; there is no
        // insert path to put it back except typing.
        assert_eq!(c.edit.cut().as_deref(), Some("CONFIRM"));
        assert!(!c.armed());
        assert_eq!(c.typed(), "");
    }

    #[test]
    fn the_cap_holds_with_a_selection() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        typed(&mut c, "ABCDEFGHIJK");
        assert_eq!(c.typed().len(), CAP);
        c.type_char('L');
        assert_eq!(c.typed().len(), CAP, "full field refuses");
        c.edit.select_all();
        c.type_char('C');
        assert_eq!(c.typed(), "C");
    }
}
