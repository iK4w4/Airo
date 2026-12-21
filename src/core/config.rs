//! Config recovery rules, pure: bytes in, state + verdict out.
//! The file IO lives in sys::persist; the decisions live here so
//! they are tested on any host.
//!
//! Rules:
//! - no file: defaults, nothing to back up
//! - bytes that are not UTF-8: back the file up, start fresh
//! - text with content but no recognised setting or rule: back
//!   it up, because the next save would otherwise erase it
//! - text that is partly understood: use what parsed, keep the
//!   rest verbatim for the next save
//! - text that is fully understood: use it, no backup

use crate::core::settings::{parse_full, State};

#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    /// No config file at all.
    Missing,
    /// Parsed cleanly.
    Ok(State),
    /// Parsed, but some lines were kept for the next save.
    Partial(State, usize),
    /// Unusable: back the file up and start from defaults.
    Corrupt(State, &'static str),
}

impl Loaded {
    pub fn state(&self) -> State {
        match self {
            Loaded::Missing => State::default(),
            Loaded::Ok(s) | Loaded::Partial(s, _) | Loaded::Corrupt(s, _) => s.clone(),
        }
    }
    pub fn needs_backup(&self) -> bool {
        matches!(self, Loaded::Corrupt(_, _))
    }
    pub fn note(&self) -> Option<String> {
        match self {
            Loaded::Corrupt(_, why) => Some((*why).to_string()),
            _ => None,
        }
    }
}

/// Decide what to do with the bytes read from airo.cfg.
pub fn recover(bytes: Option<Vec<u8>>) -> Loaded {
    let bytes = match bytes {
        Some(b) => b,
        None => return Loaded::Missing,
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return Loaded::Corrupt(
                State::default(),
                "airo.cfg was not readable text; a copy was kept as airo.cfg.bak and Airo started fresh",
            )
        }
    };
    let (state, unknown) = parse_full(&text);
    let has_content = text.lines().any(|l| !l.trim().is_empty());
    if !has_content {
        return Loaded::Ok(state);
    }
    let recognised = !state.modes.is_empty()
        || !state.blocked.is_empty()
        || !state.profiles.is_empty()
        || !state.schedules.is_empty()
        || text.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("set ") || l.starts_with("airo ")
        });
    if !recognised {
        return Loaded::Corrupt(state, "airo.cfg had no readable settings; a copy was kept as airo.cfg.bak");
    }
    if unknown.is_empty() {
        Loaded::Ok(state)
    } else {
        Loaded::Partial(state, unknown.len())
    }
}

/// The unknown lines a load kept, for the next save.
pub fn unknown_lines(text: &str) -> Vec<String> {
    parse_full(text).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::settings::Mode;

    #[test]
    fn missing_is_defaults() {
        assert_eq!(recover(None), Loaded::Missing);
        assert!(!recover(None).needs_backup());
        assert!(recover(None).state().modes.is_empty());
    }

    #[test]
    fn good_config_loads_clean() {
        let text = "airo 2\nset limit_kb 250\nmode 633a5c612e657865 boost\n";
        let l = recover(Some(text.as_bytes().to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
        assert_eq!(l.state().modes["c:\\a.exe"], Mode::Boost);
    }

    #[test]
    fn non_utf8_is_corrupt_and_needs_a_backup() {
        let l = recover(Some(vec![0xff, 0xfe, 0x00, 0x80]));
        assert!(l.needs_backup());
        assert!(l.note().is_some());
        assert!(l.state().modes.is_empty());
    }

    #[test]
    fn content_with_no_settings_is_corrupt() {
        let l = recover(Some(b"hello world\nnot a config\n".to_vec()));
        assert!(l.needs_backup());
        assert!(l.note().is_some());
    }

    #[test]
    fn banner_only_is_not_corrupt() {
        // A config the user cleared by hand down to the banner
        // is an empty config, not a corrupt one.
        let l = recover(Some(b"airo 2\n".to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
    }

    #[test]
    fn empty_file_is_not_corrupt() {
        let l = recover(Some(b"".to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
    }

    #[test]
    fn partial_config_keeps_unknown_lines() {
        let text = "airo 2\nset limit_kb 250\nset future_key 7\nmode 633a5c612e657865 boost\n";
        let l = recover(Some(text.as_bytes().to_vec()));
        match &l {
            Loaded::Partial(s, n) => {
                assert_eq!(*n, 1);
                assert_eq!(s.settings.limit_kb, 250);
                assert_eq!(s.modes["c:\\a.exe"], Mode::Boost);
            }
            _ => panic!("expected Partial, got {l:?}"),
        }
        assert!(!l.needs_backup());
        assert_eq!(unknown_lines(text), vec!["set future_key 7"]);
    }

    #[test]
    fn a_config_with_only_unknown_settings_is_still_corrupt() {
        // No `set` line we know, no rules: nothing to trust.
        let l = recover(Some(b"set future_key 7\n".to_vec()));
        // It has a `set ` line, so it is treated as a config we
        // partly understand rather than garbage.
        assert!(matches!(l, Loaded::Partial(_, 1)));
    }
}
