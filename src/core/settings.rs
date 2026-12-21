//! Settings, rules, profiles and schedules: the whole persisted
//! state, in one small line-based file beside the exe. Paths are
//! hex-encoded so no character can ever break a line.
//!
//! Compatibility contract: a file written by any earlier version
//! loads, and any line this build does not understand is kept
//! verbatim and written back out, so a newer Airo's keys are not
//! silently destroyed by an older one.

use std::collections::HashMap;

use crate::core::codec::{dehex, hex};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Mode {
    Free,
    Boost,
    Limit,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::Free => "free",
            Mode::Boost => "boost",
            Mode::Limit => "limit",
        }
    }
    pub fn from_word(w: &str) -> Option<Mode> {
        match w {
            "boost" => Some(Mode::Boost),
            "limit" => Some(Mode::Limit),
            "free" => Some(Mode::Free),
            _ => None,
        }
    }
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

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub tray: bool,
    pub limit_kb: u32,
    pub focus: bool,
    pub guard: bool,
    /// UI zoom, percent (80..=200).
    pub zoom: u32,
    /// Opt-in: boost a foreground app that looks like a game.
    /// Default off — it changes rules on its own, so it is a
    /// deliberate choice, never a surprise.
    pub autoboost: bool,
    /// Monthly download budget in MB; 0 = no budget.
    pub budget_mb: u32,
    /// Name of the last profile applied, "" when none.
    pub profile: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tray: true,
            limit_kb: 100,
            focus: false,
            guard: true,
            zoom: 100,
            autoboost: false,
            budget_mb: 0,
            profile: String::new(),
        }
    }
}

/// A named set of rules applied in one click.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub name: String,
    /// path -> Boost or Limit (Free entries are not stored)
    pub modes: Vec<(String, Mode)>,
    pub blocked: Vec<String>,
    /// Per-app limit rates captured with the profile.
    pub limits: Vec<(String, u32)>,
}

/// A rule that only applies during a window of the week.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    pub path: String,
    /// Limit or Boost (Free is meaningless here).
    pub mode: Mode,
    /// Minutes from local midnight, 0..1440.
    pub start_min: u16,
    pub end_min: u16,
    /// Bit 0 = Monday … bit 6 = Sunday.
    pub days: u8,
    pub enabled: bool,
}

impl Schedule {
    /// Is this schedule in force at the given local weekday
    /// (0 = Monday) and minute of the day?
    ///
    /// A window that wraps midnight belongs to the day it
    /// started on: 22:00–06:00 on Friday is on until 06:00
    /// Saturday and off on Friday morning.
    pub fn active(&self, weekday: u8, minute: u16) -> bool {
        if !self.enabled || self.start_min == self.end_min || self.start_min >= 1440 || self.end_min > 1440 {
            return false;
        }
        let wd = weekday % 7;
        if self.start_min < self.end_min {
            self.days & (1 << wd) != 0 && minute >= self.start_min && minute < self.end_min
        } else if minute >= self.start_min {
            self.days & (1 << wd) != 0
        } else if minute < self.end_min {
            self.days & (1 << ((wd + 6) % 7)) != 0
        } else {
            false
        }
    }

    /// "18:00–23:00" for the UI.
    pub fn window_label(&self) -> String {
        format!("{:02}:{:02}\u{2013}{:02}:{:02}", self.start_min / 60, self.start_min % 60, self.end_min / 60, self.end_min % 60)
    }

    /// "Every day", "Weekdays", "Weekends" or the day list.
    pub fn days_label(&self) -> String {
        const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        if self.days & 0x7f == 0x7f {
            return "Every day".into();
        }
        if self.days & 0x7f == 0x1f {
            return "Weekdays".into();
        }
        if self.days & 0x7f == 0x60 {
            return "Weekends".into();
        }
        let mut out = Vec::new();
        for (i, n) in NAMES.iter().enumerate() {
            if self.days & (1 << i) != 0 {
                out.push(*n);
            }
        }
        if out.is_empty() {
            "Never".into()
        } else {
            out.join(" ")
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub settings: Settings,
    /// path -> mode (Free entries are not stored)
    pub modes: HashMap<String, Mode>,
    /// path -> its own Limit rate in KB/s. Absent means the
    /// shared toolbar rate.
    pub limits: HashMap<String, u32>,
    pub blocked: HashMap<String, ()>,
    pub profiles: Vec<Profile>,
    pub schedules: Vec<Schedule>,
}

impl State {
    /// The rules as they stand right now, for "save as profile".
    pub fn capture(&self, name: &str) -> Profile {
        let mut modes: Vec<(String, Mode)> = self
            .modes
            .iter()
            .filter(|(_, m)| **m != Mode::Free)
            .map(|(p, m)| (p.clone(), *m))
            .collect();
        modes.sort();
        let mut blocked: Vec<String> = self.blocked.keys().cloned().collect();
        blocked.sort();
        let mut limits: Vec<(String, u32)> = self.limits.iter().map(|(p, kb)| (p.clone(), *kb)).collect();
        limits.sort();
        Profile { name: name.to_string(), modes, blocked, limits }
    }

    /// Replace the live rules with a profile's, leaving Focus,
    /// the limit rate and every other setting alone.
    pub fn apply_profile(&mut self, p: &Profile) {
        self.modes = p.modes.iter().filter(|(_, m)| *m != Mode::Free).map(|(path, m)| (path.clone(), *m)).collect();
        self.blocked = p.blocked.iter().map(|b| (b.clone(), ())).collect();
        self.limits = p.limits.iter().cloned().collect();
        self.settings.profile = p.name.clone();
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn serialize(s: &State) -> String {
    serialize_with(s, &[])
}

/// Serialize, then re-emit every line this build did not
/// understand, in its original order. Unknown lines go last so a
/// reader that stops at the first junk line still sees our rules.
pub fn serialize_with(s: &State, unknown: &[String]) -> String {
    let mut out = String::from("airo 2\n");
    let st = &s.settings;
    out.push_str(&format!("set tray {}\n", st.tray as u8));
    out.push_str(&format!("set limit_kb {}\n", st.limit_kb));
    out.push_str(&format!("set focus {}\n", st.focus as u8));
    out.push_str(&format!("set guard {}\n", st.guard as u8));
    out.push_str(&format!("set zoom {}\n", st.zoom));
    out.push_str(&format!("set autoboost {}\n", st.autoboost as u8));
    out.push_str(&format!("set budget_mb {}\n", st.budget_mb));
    if !st.profile.is_empty() {
        out.push_str(&format!("set profile {}\n", hex(&st.profile)));
    }
    let mut modes: Vec<_> = s.modes.iter().collect();
    modes.sort();
    for (path, mode) in modes {
        if *mode == Mode::Free {
            continue;
        }
        out.push_str(&format!("mode {} {}\n", hex(path), mode.word()));
    }
    let mut limits: Vec<_> = s.limits.iter().collect();
    limits.sort();
    for (path, kb) in limits {
        out.push_str(&format!("limit {} {kb}\n", hex(path)));
    }
    let mut blocked: Vec<_> = s.blocked.keys().collect();
    blocked.sort();
    for path in blocked {
        out.push_str(&format!("block {}\n", hex(path)));
    }
    let mut profiles = s.profiles.clone();
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    for p in &profiles {
        if p.modes.iter().all(|(_, m)| *m == Mode::Free) && p.blocked.is_empty() && p.limits.is_empty() {
            // An empty profile is still a profile ("no rules");
            // without a marker line it would vanish on reload
            // while settings.profile still names it.
            out.push_str(&format!("profile {} empty\n", hex(&p.name)));
        }
        for (path, mode) in &p.modes {
            if *mode == Mode::Free {
                continue;
            }
            out.push_str(&format!("profile {} mode {} {}\n", hex(&p.name), hex(path), mode.word()));
        }
        for path in &p.blocked {
            out.push_str(&format!("profile {} block {}\n", hex(&p.name), hex(path)));
        }
        for (path, kb) in &p.limits {
            out.push_str(&format!("profile {} limit {} {}\n", hex(&p.name), hex(path), kb));
        }
    }
    let mut scheds = s.schedules.clone();
    scheds.sort_by(|a, b| a.path.cmp(&b.path).then(a.start_min.cmp(&b.start_min)));
    for sc in &scheds {
        out.push_str(&format!(
            "sched {} {} {} {} {} {}\n",
            hex(&sc.path),
            sc.mode.word(),
            sc.start_min,
            sc.end_min,
            sc.days,
            sc.enabled as u8
        ));
    }
    for line in unknown {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn parse(text: &str) -> State {
    parse_full(text).0
}

/// Parse, and hand back every line this build did not understand
/// so it can be written back unchanged.
pub fn parse_full(text: &str) -> (State, Vec<String>) {
    let mut s = State::default();
    let mut unknown: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut it = line.split(' ');
        let mut keep = true;
        match it.next() {
            Some("airo") => {
                // Version banner: any version loads.
                keep = false;
            }
            Some("set") => {
                let key = it.next().unwrap_or("");
                let val = it.next().unwrap_or("");
                let b = val == "1";
                match key {
                    "tray" => s.settings.tray = b,
                    "focus" => s.settings.focus = b,
                    "guard" => s.settings.guard = b,
                    "autoboost" => s.settings.autoboost = b,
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
                    "budget_mb" => {
                        if let Ok(v) = val.parse::<u32>() {
                            s.settings.budget_mb = v.min(10_000_000);
                        }
                    }
                    "profile" => {
                        if let Some(p) = dehex(val) {
                            s.settings.profile = p;
                        }
                    }
                    // A key from a newer build (or a hand edit):
                    // keep the line, change nothing.
                    _ => {}
                }
                if matches!(
                    key,
                    "tray" | "focus" | "guard" | "autoboost" | "zoom" | "limit_kb" | "budget_mb" | "profile"
                ) {
                    keep = false;
                }
            }
            Some("mode") => {
                if let (Some(p), Some(m)) = (it.next().and_then(dehex), it.next()) {
                    if let Some(mode) = Mode::from_word(m) {
                        if mode != Mode::Free {
                            s.modes.insert(p.to_lowercase(), mode);
                        }
                        keep = false;
                    }
                }
            }
            Some("limit") => {
                if let (Some(p), Some(kb)) = (
                    it.next().and_then(dehex),
                    it.next().and_then(|v| v.parse::<u32>().ok()),
                ) {
                    if kb > 0 {
                        s.limits.insert(p.to_lowercase(), kb.clamp(10, 100_000));
                    }
                    keep = false;
                }
            }
            Some("block") => {
                if let Some(p) = it.next().and_then(dehex) {
                    s.blocked.insert(p.to_lowercase(), ());
                    keep = false;
                }
            }
            Some("profile") => {
                if let Some(name) = it.next().and_then(dehex) {
                    match it.next() {
                        Some("mode") => {
                            if let (Some(p), Some(m)) = (it.next().and_then(dehex), it.next()) {
                                if let Some(mode) = Mode::from_word(m) {
                                    if mode != Mode::Free {
                                        let prof = profile_mut(&mut s.profiles, &name);
                                        let p = p.to_lowercase();
                                        prof.modes.retain(|(q, _)| q != &p);
                                        prof.modes.push((p, mode));
                                        keep = false;
                                    }
                                }
                            }
                        }
                        Some("block") => {
                            if let Some(p) = it.next().and_then(dehex) {
                                let prof = profile_mut(&mut s.profiles, &name);
                                let p = p.to_lowercase();
                                if !prof.blocked.contains(&p) {
                                    prof.blocked.push(p);
                                }
                                keep = false;
                            }
                        }
                        Some("limit") => {
                            if let (Some(p), Some(kb)) = (
                                it.next().and_then(dehex),
                                it.next().and_then(|v| v.parse::<u32>().ok()),
                            ) {
                                if kb > 0 {
                                    let prof = profile_mut(&mut s.profiles, &name);
                                    let p = p.to_lowercase();
                                    prof.limits.retain(|(q, _)| q != &p);
                                    prof.limits.push((p, kb.clamp(10, 100_000)));
                                }
                                keep = false;
                            }
                        }
                        Some("empty") => {
                            profile_mut(&mut s.profiles, &name);
                            keep = false;
                        }
                        _ => {}
                    }
                }
            }
            Some("sched") => {
                let path = it.next().and_then(dehex);
                let mode = it.next().and_then(Mode::from_word);
                let start = it.next().and_then(|v| v.parse::<u16>().ok());
                let end = it.next().and_then(|v| v.parse::<u16>().ok());
                let days = it.next().and_then(|v| v.parse::<u8>().ok());
                let enabled = it.next().map(|v| v == "1").unwrap_or(true);
                if let (Some(path), Some(mode), Some(start), Some(end), Some(days)) = (path, mode, start, end, days) {
                    if mode != Mode::Free && start < 1440 && end <= 1440 && start != end {
                        s.schedules.push(Schedule { path: path.to_lowercase(), mode, start_min: start, end_min: end, days: days & 0x7f, enabled });
                        keep = false;
                    }
                }
            }
            _ => {}
        }
        if keep {
            unknown.push(line.to_string());
        }
    }
    // Exact duplicate schedule lines (a hand edit, a double
    // save) collapse to one; distinct windows for one app stay.
    s.schedules.sort_by(|a, b| {
        a.path.cmp(&b.path).then(a.start_min.cmp(&b.start_min)).then(a.end_min.cmp(&b.end_min))
    });
    s.schedules.dedup_by(|a, b| {
        a.path == b.path && a.mode == b.mode && a.start_min == b.start_min && a.end_min == b.end_min && a.days == b.days && a.enabled == b.enabled
    });
    (s, unknown)
}

fn profile_mut<'a>(profiles: &'a mut Vec<Profile>, name: &str) -> &'a mut Profile {
    if let Some(i) = profiles.iter().position(|p| p.name == name) {
        return &mut profiles[i];
    }
    profiles.push(Profile { name: name.to_string(), modes: Vec::new(), blocked: Vec::new(), limits: Vec::new() });
    profiles.last_mut().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut s = State::default();
        s.settings.limit_kb = 250;
        s.settings.focus = true;
        s.settings.autoboost = true;
        s.settings.budget_mb = 5000;
        s.modes.insert("C:\\a b\\x.exe".into(), Mode::Boost);
        s.modes.insert("C:\\y.exe".into(), Mode::Limit);
        s.blocked.insert("C:\\z.exe".into(), ());
        let text = serialize(&s);
        let back = parse(&text);
        assert_eq!(back.settings.limit_kb, 250);
        assert!(back.settings.focus);
        assert!(back.settings.autoboost);
        assert_eq!(back.settings.budget_mb, 5000);
        // Paths normalize to lowercase on parse: runtime paths
        // are lowercase, and a capital in the file used to make
        // a rule that never matched its row.
        assert_eq!(back.modes["c:\\a b\\x.exe"], Mode::Boost);
        assert_eq!(back.modes["c:\\y.exe"], Mode::Limit);
        assert!(back.blocked.contains_key("c:\\z.exe"));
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

    #[test]
    fn old_v1_config_loads() {
        // Exactly what 0.2.0 wrote: no autoboost, no budget, no
        // profiles, no schedules, banner "airo 1".
        let old = "airo 1\nset tray 1\nset limit_kb 300\nset focus 1\nset guard 0\nset zoom 125\nmode 633a5c612e657865 boost\nblock 633a5c622e657865\n";
        let s = parse(old);
        assert_eq!(s.settings.limit_kb, 300);
        assert!(s.settings.focus);
        assert!(!s.settings.guard);
        assert_eq!(s.settings.zoom, 125);
        assert_eq!(s.modes["c:\\a.exe"], Mode::Boost);
        assert!(s.blocked.contains_key("c:\\b.exe"));
        // New settings take their defaults, nothing is lost.
        assert!(!s.settings.autoboost);
        assert_eq!(s.settings.budget_mb, 0);
        assert!(s.profiles.is_empty());
    }

    #[test]
    fn unknown_keys_survive_a_round_trip() {
        let text = "airo 2\nset limit_kb 250\nset future_flag 1\nset theme midnight\nweird line here\nmode 633a5c612e657865 boost\n";
        let (s, unknown) = parse_full(text);
        assert_eq!(s.settings.limit_kb, 250);
        assert_eq!(unknown, vec!["set future_flag 1", "set theme midnight", "weird line here"]);
        let out = serialize_with(&s, &unknown);
        assert!(out.contains("set future_flag 1\n"));
        assert!(out.contains("set theme midnight\n"));
        assert!(out.contains("weird line here\n"));
        // And the rules are still there, in a file that parses.
        let (again, unk2) = parse_full(&out);
        assert_eq!(again.modes["c:\\a.exe"], Mode::Boost);
        assert_eq!(unk2.len(), 3);
    }

    #[test]
    fn profiles_round_trip() {
        let mut s = State::default();
        s.modes.insert("c:\\game.exe".into(), Mode::Boost);
        s.blocked.insert("c:\\ads.exe".into(), ());
        s.profiles.push(s.capture("Gaming"));
        s.modes.clear();
        s.blocked.clear();
        s.modes.insert("c:\\work.exe".into(), Mode::Limit);
        s.profiles.push(s.capture("Work"));
        let back = parse(&serialize(&s));
        assert_eq!(back.profiles.len(), 2);
        let gaming = back.profiles.iter().find(|p| p.name == "Gaming").unwrap();
        assert_eq!(gaming.modes, vec![("c:\\game.exe".to_string(), Mode::Boost)]);
        assert_eq!(gaming.blocked, vec!["c:\\ads.exe".to_string()]);
        let work = back.profiles.iter().find(|p| p.name == "Work").unwrap();
        assert_eq!(work.modes, vec![("c:\\work.exe".to_string(), Mode::Limit)]);
    }

    #[test]
    fn applying_a_profile_replaces_rules_only() {
        let mut s = State::default();
        s.settings.limit_kb = 777;
        s.settings.focus = true;
        s.modes.insert("c:\\old.exe".into(), Mode::Limit);
        let p = Profile {
            name: "Gaming".into(),
            modes: vec![("c:\\game.exe".into(), Mode::Boost)],
            blocked: vec!["c:\\ads.exe".into()],
            limits: vec![("c:\\game.exe".into(), 250)],
        };
        s.apply_profile(&p);
        assert_eq!(s.settings.limit_kb, 777);
        assert!(s.settings.focus);
        assert_eq!(s.settings.profile, "Gaming");
        assert_eq!(s.modes.len(), 1);
        assert_eq!(s.modes["c:\\game.exe"], Mode::Boost);
        assert!(s.blocked.contains_key("c:\\ads.exe"));
    }

    #[test]
    fn a_profile_with_no_entries_is_dropped() {
        let s = parse("profile 47616d696e67 mode 633a5c612e657865 free\n");
        assert!(s.profiles.is_empty());
    }

    #[test]
    fn schedules_round_trip() {
        let mut s = State::default();
        s.schedules.push(Schedule {
            path: "c:\\steam.exe".into(),
            mode: Mode::Limit,
            start_min: 18 * 60,
            end_min: 23 * 60,
            days: 0x1f,
            enabled: true,
        });
        let back = parse(&serialize(&s));
        assert_eq!(back.schedules, s.schedules);
    }

    #[test]
    fn schedule_window_edges() {
        let day = Schedule { path: "x".into(), mode: Mode::Limit, start_min: 1080, end_min: 1380, days: 0x7f, enabled: true };
        assert!(!day.active(0, 1079));
        assert!(day.active(0, 1080));
        assert!(day.active(0, 1379));
        assert!(!day.active(0, 1380));
        // A disabled schedule never fires.
        let mut off = day.clone();
        off.enabled = false;
        assert!(!off.active(0, 1200));
        // Zero-length window is not "always".
        let empty = Schedule { start_min: 600, end_min: 600, ..day.clone() };
        assert!(!empty.active(0, 600));
    }

    #[test]
    fn schedule_wrapping_midnight_belongs_to_its_start_day() {
        // Friday 22:00 -> Saturday 06:00, Friday only.
        let night = Schedule { path: "x".into(), mode: Mode::Limit, start_min: 1320, end_min: 360, days: 1 << 4, enabled: true };
        assert!(night.active(4, 1320)); // Friday 22:00
        assert!(night.active(4, 1439)); // Friday 23:59
        assert!(night.active(5, 0)); // Saturday 00:00, still Friday's window
        assert!(night.active(5, 359)); // Saturday 05:59
        assert!(!night.active(5, 360)); // Saturday 06:00, over
        assert!(!night.active(4, 100)); // Friday morning is not the window
        assert!(!night.active(3, 1439)); // Thursday night is not Friday's
    }

    #[test]
    fn schedule_day_labels() {
        let mk = |days: u8| Schedule { path: "x".into(), mode: Mode::Limit, start_min: 0, end_min: 60, days, enabled: true };
        assert_eq!(mk(0x7f).days_label(), "Every day");
        assert_eq!(mk(0x1f).days_label(), "Weekdays");
        assert_eq!(mk(0x60).days_label(), "Weekends");
        assert_eq!(mk(0x05).days_label(), "Mon Wed");
        assert_eq!(mk(0).days_label(), "Never");
        assert_eq!(mk(0x7f).window_label(), "00:00\u{2013}01:00");
    }

    #[test]
    fn bad_schedule_lines_are_kept_not_guessed() {
        let (s, unknown) = parse_full("sched 633a5c612e657865 limit 900 900 127 1\nsched 633a5c612e657865 limit 900 1000 127 1\n");
        assert_eq!(s.schedules.len(), 1);
        assert_eq!(unknown.len(), 1);
    }
    #[test]
    fn empty_profile_round_trips() {
        let mut s = State::default();
        s.profiles.push(Profile { name: "clean".into(), modes: Vec::new(), blocked: Vec::new(), limits: Vec::new() });
        s.settings.profile = "clean".into();
        let back = parse(&serialize_with(&s, &[]));
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].name, "clean");
        assert!(back.profiles[0].modes.is_empty() && back.profiles[0].blocked.is_empty());
        assert_eq!(back.settings.profile, "clean");
    }
}
