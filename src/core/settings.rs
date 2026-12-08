//! Settings and rules: the whole persisted state, in one small
//! line-based file beside the exe. Paths are hex-encoded so no
//! character can ever break a line.

use std::collections::HashMap;

use crate::core::codec::{dehex, hex};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Mode {
    Free,
    Boost,
    Limit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Down,
    Up,
    /// Bytes moved this session.
    Session,
    /// Current speed, down + up.
    Total,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub tray: bool,
    pub limit_kb: u32,
    pub focus: bool,
    pub guard: bool,
    /// UI zoom, percent (80..=200).
    pub zoom: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tray: true,
            limit_kb: 100,
            focus: false,
            guard: true,
            zoom: 100,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub settings: Settings,
    /// path -> mode (Free entries are not stored)
    pub modes: HashMap<String, Mode>,
    pub blocked: HashMap<String, ()>,
}

pub fn serialize(s: &State) -> String {
    let mut out = String::from("airo 1\n");
    let st = &s.settings;
    out.push_str(&format!("set tray {}\n", st.tray as u8));
    out.push_str(&format!("set limit_kb {}\n", st.limit_kb));
    out.push_str(&format!("set focus {}\n", st.focus as u8));
    out.push_str(&format!("set guard {}\n", st.guard as u8));
    out.push_str(&format!("set zoom {}\n", st.zoom));
    let mut modes: Vec<_> = s.modes.iter().collect();
    modes.sort();
    for (path, mode) in modes {
        let m = match mode {
            Mode::Boost => "boost",
            Mode::Limit => "limit",
            Mode::Free => continue,
        };
        out.push_str(&format!("mode {} {m}\n", hex(path)));
    }
    let mut blocked: Vec<_> = s.blocked.keys().collect();
    blocked.sort();
    for path in blocked {
        out.push_str(&format!("block {}\n", hex(path)));
    }
    out
}

pub fn parse(text: &str) -> State {
    let mut s = State::default();
    for line in text.lines() {
        let mut it = line.split(' ');
        match it.next() {
            Some("set") => {
                let key = it.next().unwrap_or("");
                let val = it.next().unwrap_or("");
                let b = val == "1";
                match key {
                    "tray" => s.settings.tray = b,
                    "focus" => s.settings.focus = b,
                    "guard" => s.settings.guard = b,
                    "zoom" => {
                        if let Ok(v) = val.parse::<u32>() {
                            s.settings.zoom = v.clamp(80, 200);
                        }
                    }
                    "limit_kb" => {
                        if let Ok(v) = val.parse::<u32>() {
                            s.settings.limit_kb = v.clamp(10, 100_000);
                        }
                    }
                    _ => {}
                }
            }
            Some("mode") => {
                if let (Some(p), Some(m)) = (it.next().and_then(dehex), it.next()) {
                    let mode = match m {
                        "boost" => Mode::Boost,
                        "limit" => Mode::Limit,
                        _ => continue,
                    };
                    s.modes.insert(p, mode);
                }
            }
            Some("block") => {
                if let Some(p) = it.next().and_then(dehex) {
                    s.blocked.insert(p, ());
                }
            }
            _ => {}
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut s = State::default();
        s.settings.limit_kb = 250;
        s.settings.focus = true;
        s.modes.insert("C:\\a b\\x.exe".into(), Mode::Boost);
        s.modes.insert("C:\\y.exe".into(), Mode::Limit);
        s.blocked.insert("C:\\z.exe".into(), ());
        let text = serialize(&s);
        let back = parse(&text);
        assert_eq!(back.settings.limit_kb, 250);
        assert!(back.settings.focus);
        assert_eq!(back.modes["C:\\a b\\x.exe"], Mode::Boost);
        assert_eq!(back.modes["C:\\y.exe"], Mode::Limit);
        assert!(back.blocked.contains_key("C:\\z.exe"));
    }

    #[test]
    fn junk_is_ignored() {
        let s = parse("airo 1\ngarbage\nmode zz boost\nset limit_kb abc\n");
        assert_eq!(s.settings.limit_kb, 100);
        assert!(s.modes.is_empty());
    }

    #[test]
    fn rate_clamped() {
        let s = parse("set limit_kb 99999999\n");
        assert_eq!(s.settings.limit_kb, 100_000);
    }
}