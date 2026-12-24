//! Type-to-confirm: destructive actions ask for the word
//! CONFIRM, typed, not a Yes button. Pure state so the rule is
//! testable: the word must match exactly, case-insensitively,
//! with nothing else in the field.

pub const WORD: &str = "CONFIRM";

#[derive(Clone, Debug, Default)]
pub struct Confirm {
    /// What the user has typed so far.
    pub typed: String,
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
            typed: String::new(),
            subject: subject.into(),
            action,
        }
    }

    /// Feed one character. Only letters are kept, uppercased, so
    /// the field can never hold something that looks right but
    /// is not.
    pub fn push(&mut self, ch: char) {
        if ch.is_ascii_alphabetic() && self.typed.len() < WORD.len() + 4 {
            self.typed.push(ch.to_ascii_uppercase());
        }
    }

    pub fn pop(&mut self) {
        self.typed.pop();
    }

    /// True only when the field reads exactly CONFIRM.
    pub fn armed(&self) -> bool {
        self.typed.eq_ignore_ascii_case(WORD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_the_word_arms_it() {
        let mut c = Confirm::new("Remove all rules", ConfirmAction::RemoveAll);
        assert!(!c.armed());
        for ch in "confirm".chars() {
            c.push(ch);
        }
        assert_eq!(c.typed, "CONFIRM");
        assert!(c.armed());
    }

    #[test]
    fn partial_or_wrong_words_do_not_arm() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        for ch in "CONFIR".chars() {
            c.push(ch);
        }
        assert!(!c.armed());
        c.push('X');
        assert!(!c.armed());
        c.pop();
        c.push('M');
        assert!(c.armed());
    }

    #[test]
    fn non_letters_and_spaces_are_ignored() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        for ch in "CON FIRM!".chars() {
            c.push(ch);
        }
        assert_eq!(c.typed, "CONFIRM");
        assert!(c.armed());
    }

    #[test]
    fn extra_letters_break_the_match() {
        let mut c = Confirm::new("x", ConfirmAction::RemoveAll);
        for ch in "CONFIRMS".chars() {
            c.push(ch);
        }
        assert!(!c.armed());
    }

    #[test]
    fn clear_and_pop() {
        let mut c = Confirm::new("x", ConfirmAction::Kill("a.exe".into()));
        for ch in "CONFIRM".chars() {
            c.push(ch);
        }
        c.pop();
        assert!(!c.armed());
        c.typed.clear();
        assert_eq!(c.typed, "");
    }
}
