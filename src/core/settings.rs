//! Settings, rules, profiles and schedules: the whole persisted
//! state, in one small line-based file beside the exe. Paths are
//! hex-encoded so no character can ever break a line.
//!
//! Compatibility contract: a file written by any earlier version
//! loads, and any line this build does not understand is kept
//! verbatim and written back out, so a newer Airo's keys are not
//! silently destroyed by an older one.

use std::collections::HashMap;

use crate::core::attrib::is_rule_path;
#[cfg(test)]
use crate::core::codec::hex;
use crate::core::codec::{dehex, push_hex};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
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

impl SortKey {
    pub fn word(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Down => "down",
            SortKey::Up => "up",
            SortKey::Session => "session",
            SortKey::Total => "total",
        }
    }
    pub fn from_word(w: &str) -> Option<SortKey> {
        match w {
            "name" => Some(SortKey::Name),
            "down" => Some(SortKey::Down),
            "up" => Some(SortKey::Up),
            "session" => Some(SortKey::Session),
            "total" => Some(SortKey::Total),
            _ => None,
        }
    }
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
    /// Apps list order the user picked by clicking a heading.
    /// Key and direction are one choice, saved as one line so
    /// they can never be restored out of sync.
    pub sort: SortKey,
    pub sort_desc: bool,
    /// Check for a newer Airo on its own (at most once per
    /// 6 hours). On by default; it only ever asks, and the
    /// download starts on the Install click alone.
    pub update_check: bool,
    /// Version the user dismissed; it is never offered again.
    /// "" when none. Stored canonically.
    pub update_dismissed: String,
    /// Version the user put off with Later; the next launch
    /// re-offers it, bypassing the check throttle once.
    /// "" when none. Stored canonically.
    pub update_later: String,
    /// Unix seconds of the last update check (automatic or
    /// manual); 0 = never. The 6-hour throttle reads this.
    pub update_last_check: u64,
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
            sort: SortKey::Total,
            sort_desc: true,
            update_check: true,
            update_dismissed: String::new(),
            update_later: String::new(),
            update_last_check: 0,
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
    /// The shared toolbar Limit rate at capture time. It is the
    /// effective cap for every Limit app without its own rate,
    /// so a profile that left it behind would not restore the
    /// rules it saved. None only for profiles written before
    /// this was captured; applying one keeps the current rate.
    pub limit_kb: Option<u32>,
    /// Focus at capture time. Focus decides whether every
    /// background app shares the capped budget, so it is part
    /// of the rules a profile restores, not ambient state.
    /// None only for profiles written before this was
    /// captured; applying one keeps the switch as it stands.
    pub focus: Option<bool>,
    /// Latency Guard at capture time. Guard scales the Focus
    /// budget down when background traffic raises ping, so a
    /// profile that restores Focus without it restores a
    /// different effective cap than the one it saved. None
    /// only for profiles written before this was captured;
    /// applying one keeps the switch as it stands.
    pub guard: Option<bool>,
    /// Auto-boost at capture time. It boosts a foreground
    /// game as an overlay on the effective modes, so a
    /// profile that left it behind could apply its rules
    /// and still boost a game it never boosted (or stop
    /// boosting one it did). None only for profiles written
    /// before this was captured; applying one keeps the
    /// switch as it stands.
    pub autoboost: Option<bool>,
    /// Schedules at capture time. A schedule overlays its
    /// mode on the manual rules while its window is open, so
    /// a profile that left schedules behind could apply its
    /// rules and still be overridden by a schedule it never
    /// saved (or lose one it did). None only for profiles
    /// written before this was captured; applying one keeps
    /// the schedules as they stand. Some(empty) is a real
    /// capture: no schedules.
    pub schedules: Option<Vec<Schedule>>,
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
        if !self.enabled
            || self.start_min == self.end_min
            || self.start_min >= 1440
            || self.end_min > 1440
        {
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
        format!(
            "{:02}:{:02}\u{2013}{:02}:{:02}",
            self.start_min / 60,
            self.start_min % 60,
            self.end_min / 60,
            self.end_min % 60
        )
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

/// What one sampler tick reads from the saved rules. The
/// profiles themselves are not in it — only their names, for
/// the profile chip — so a tick never deep-copies every
/// profile's captured rules just to throw them away.
pub struct TickRules {
    pub settings: Settings,
    pub modes: HashMap<String, Mode>,
    pub limits: HashMap<String, u32>,
    pub blocked: HashMap<String, ()>,
    pub schedules: Vec<Schedule>,
    pub profile_names: Vec<String>,
}

impl State {
    pub fn tick_rules(&self) -> TickRules {
        TickRules {
            settings: self.settings.clone(),
            modes: self.modes.clone(),
            limits: self.limits.clone(),
            blocked: self.blocked.clone(),
            schedules: self.schedules.clone(),
            profile_names: self.profiles.iter().map(|p| p.name.clone()).collect(),
        }
    }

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
        let mut limits: Vec<(String, u32)> =
            self.limits.iter().map(|(p, kb)| (p.clone(), *kb)).collect();
        limits.sort();
        let mut schedules = self.schedules.clone();
        schedules.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then(a.start_min.cmp(&b.start_min))
                .then(a.end_min.cmp(&b.end_min))
        });
        Profile {
            name: name.to_string(),
            modes,
            blocked,
            limits,
            limit_kb: Some(self.settings.limit_kb.clamp(10, 100_000)),
            focus: Some(self.settings.focus),
            guard: Some(self.settings.guard),
            autoboost: Some(self.settings.autoboost),
            schedules: Some(schedules),
        }
    }

    /// Set one app's own Limit rate; 0 removes it, so the app
    /// falls back to the shared toolbar rate. Per-app rates are
    /// part of what a profile captures, so a real change ends
    /// the active-profile label the same way a mode or block
    /// change does — the toolbar and the menu checkmark must
    /// not keep naming a profile the live rules no longer
    /// match. Re-entering the rate already in force (or
    /// clearing one that is not set) changes nothing and keeps
    /// the label.
    pub fn set_app_limit(&mut self, path: &str, kb: u32) {
        let new = if kb == 0 {
            None
        } else {
            Some(kb.clamp(10, 100_000))
        };
        if self.limits.get(path).copied() == new {
            return;
        }
        match new {
            Some(v) => {
                self.limits.insert(path.to_string(), v);
            }
            None => {
                self.limits.remove(path);
            }
        }
        self.settings.profile.clear();
    }

    /// Set the shared toolbar Limit rate. It is the effective
    /// cap for Limit apps without their own rate and part of
    /// what a profile captures, so a real change ends the
    /// active-profile label the same way a per-app rate change
    /// does; re-entering the rate in force keeps it.
    pub fn set_limit_rate(&mut self, kb: u32) {
        let new = kb.clamp(10, 100_000);
        if self.settings.limit_kb == new {
            return;
        }
        self.settings.limit_kb = new;
        self.settings.profile.clear();
    }

    /// Flip Focus. It is part of what a profile captures, so
    /// a real change ends the active-profile label the same
    /// way a rate change does; setting the state already in
    /// force keeps it.
    pub fn set_focus(&mut self, on: bool) {
        if self.settings.focus == on {
            return;
        }
        self.settings.focus = on;
        self.settings.profile.clear();
    }

    /// Flip Latency Guard. It is part of what a profile
    /// captures, so a real change ends the active-profile
    /// label the same way a Focus flip does; setting the
    /// state already in force keeps it.
    pub fn set_guard(&mut self, on: bool) {
        if self.settings.guard == on {
            return;
        }
        self.settings.guard = on;
        self.settings.profile.clear();
    }

    /// Flip auto-boost. It is part of what a profile
    /// captures, so a real change ends the active-profile
    /// label the same way a Guard flip does; setting the
    /// state already in force keeps it.
    pub fn set_autoboost(&mut self, on: bool) {
        if self.settings.autoboost == on {
            return;
        }
        self.settings.autoboost = on;
        self.settings.profile.clear();
    }

    /// Set one app's schedule, replacing any it had. Schedules
    /// are part of what a profile captures, so a real change
    /// ends the active-profile label; re-saving the schedule
    /// already in force keeps it.
    pub fn set_schedule(&mut self, sc: Schedule) {
        if self.schedules.iter().any(|s| s == &sc)
            && self.schedules.iter().filter(|s| s.path == sc.path).count() == 1
        {
            return;
        }
        self.schedules.retain(|s| s.path != sc.path);
        self.schedules.push(sc);
        self.settings.profile.clear();
    }

    /// Remove one app's schedule. Clearing one that is not
    /// there changes nothing and keeps the profile label.
    pub fn clear_schedule(&mut self, path: &str) {
        let before = self.schedules.len();
        self.schedules.retain(|s| s.path != path);
        if self.schedules.len() != before {
            self.settings.profile.clear();
        }
    }

    /// Remove every live rule: modes, blocks, per-app rates,
    /// schedules, Focus and auto-boost. Auto-boost must go
    /// too — it overlays a Boost on a foreground game, so
    /// leaving it on re-boosted the game the moment every
    /// other rule was removed. Saved profiles, the shared
    /// rate and plain preferences (tray, zoom, budget, sort,
    /// Latency Guard) are not live rules and stay.
    pub fn remove_all_rules(&mut self) {
        self.modes.clear();
        self.blocked.clear();
        self.limits.clear();
        self.schedules.clear();
        self.settings.focus = false;
        self.settings.autoboost = false;
        self.settings.profile.clear();
    }

    /// Save the live rules under a name, replacing any profile
    /// whose name differs only by letter case: "Gaming" and
    /// "gaming" are one preset to the person typing them, and
    /// keeping both left two near-identical menu entries where
    /// the save prompt promised a same-name save replaces.
    /// The typed casing is what shows. Empty names save
    /// nothing. Returns whether a profile was saved.
    pub fn save_profile(&mut self, name: &str) -> bool {
        let name = name.trim();
        // Over the parse cap the profile would be written
        // but never read back as a profile: refuse here,
        // where the caller can say so, instead of saving a
        // name that silently dies on the next launch.
        if name.is_empty() || name.len() > MAX_PROFILE_NAME_LEN {
            return false;
        }
        let p = self.capture(name);
        self.profiles.retain(|x| !same_profile_name(&x.name, name));
        self.profiles.push(p);
        self.settings.profile = name.to_string();
        true
    }

    /// Delete every profile with this name, letter case aside,
    /// so a case-variant twin from an older file cannot survive
    /// the delete the user just confirmed. The active label
    /// clears when it names the deleted profile.
    pub fn delete_profile(&mut self, name: &str) {
        self.profiles.retain(|x| !same_profile_name(&x.name, name));
        if same_profile_name(&self.settings.profile, name) {
            self.settings.profile.clear();
        }
    }

    /// Replace the live rules with a profile's, including the
    /// shared Limit rate, Focus, Latency Guard, auto-boost
    /// and schedules it captured,
    /// leaving every other setting alone. A profile saved
    /// before any of those was captured keeps the state in
    /// force.
    pub fn apply_profile(&mut self, p: &Profile) {
        self.modes = p
            .modes
            .iter()
            .filter(|(_, m)| *m != Mode::Free)
            .map(|(path, m)| (path.clone(), *m))
            .collect();
        self.blocked = p.blocked.iter().map(|b| (b.clone(), ())).collect();
        self.limits = p.limits.iter().cloned().collect();
        if let Some(kb) = p.limit_kb {
            self.settings.limit_kb = kb.clamp(10, 100_000);
        }
        if let Some(on) = p.focus {
            self.settings.focus = on;
        }
        if let Some(on) = p.guard {
            self.settings.guard = on;
        }
        if let Some(on) = p.autoboost {
            self.settings.autoboost = on;
        }
        if let Some(schedules) = &p.schedules {
            self.schedules = schedules.clone();
        }
        self.settings.profile = p.name.clone();
    }
}

#[cfg(test)]
pub fn serialize(s: &State) -> String {
    serialize_with(s, &[])
}

/// Serialize, then re-emit every line this build did not
/// understand, in its original order. Unknown lines go last so a
/// reader that stops at the first junk line still sees our rules.
///
/// The parse caps are enforced here too: a profile name over
/// MAX_PROFILE_NAME_LEN or a path over MAX_PATH_LEN is not
/// written at all. Writing it produced a line parse kept
/// verbatim but never enforced — a rule that looked saved
/// and did nothing after a restart. Paths have no UI
/// refusal path (they come from running apps), so the cap
/// is applied at write time and noted here; profile names
/// are refused earlier, in save_profile and the prompt.
pub fn serialize_with(s: &State, unknown: &[String]) -> String {
    use std::fmt::Write as _;
    let path_ok = |path: &str| path.len() <= MAX_PATH_LEN;
    let name_ok = |name: &str| name.len() <= MAX_PROFILE_NAME_LEN;
    // Written in place with write!/push_hex and sorted by
    // reference: a format! allocation per line, a hex String
    // per path and a deep clone of every profile made a
    // 100-rule save 380 us, then 62 us after the hex table
    // (bench, Wave2 Lane F). The bytes are unchanged.
    let mut out =
        String::with_capacity(512 + (s.modes.len() + s.limits.len() + s.blocked.len()) * 96);
    out.push_str("airo 2\n");
    let st = &s.settings;
    let _ = writeln!(out, "set tray {}", st.tray as u8);
    let _ = writeln!(out, "set limit_kb {}", st.limit_kb);
    let _ = writeln!(out, "set focus {}", st.focus as u8);
    let _ = writeln!(out, "set guard {}", st.guard as u8);
    let _ = writeln!(out, "set zoom {}", st.zoom);
    let _ = writeln!(out, "set autoboost {}", st.autoboost as u8);
    let _ = writeln!(out, "set budget_mb {}", st.budget_mb);
    if !st.profile.is_empty() && name_ok(&st.profile) {
        out.push_str("set profile ");
        push_hex(&mut out, &st.profile);
        out.push('\n');
    }
    let _ = writeln!(out, "set sort {} {}", st.sort.word(), st.sort_desc as u8);
    let _ = writeln!(out, "set update_check {}", st.update_check as u8);
    // Canonical on disk: 0.4.1.0 and 0.4.1 are one version,
    // and the file says so. A value that does not parse is
    // written verbatim rather than silently dropped.
    let canonical =
        |v: &str| crate::core::update::canonical_version(v).unwrap_or_else(|| v.to_string());
    for (key, value) in [
        ("update_dismissed", &st.update_dismissed),
        ("update_later", &st.update_later),
    ] {
        if !value.is_empty() {
            let value = canonical(value);
            if value.len() <= 256 {
                let _ = write!(out, "set {key} ");
                push_hex(&mut out, &value);
                out.push('\n');
            }
        }
    }
    let _ = writeln!(out, "set update_last_check {}", st.update_last_check);
    let mut modes: Vec<_> = s.modes.iter().collect();
    modes.sort();
    for (path, mode) in modes {
        if *mode == Mode::Free || !path_ok(path) {
            continue;
        }
        out.push_str("mode ");
        push_hex(&mut out, path);
        let _ = writeln!(out, " {}", mode.word());
    }
    let mut limits: Vec<_> = s.limits.iter().collect();
    limits.sort();
    for (path, kb) in limits {
        if path_ok(path) {
            out.push_str("limit ");
            push_hex(&mut out, path);
            let _ = writeln!(out, " {kb}");
        }
    }
    let mut blocked: Vec<_> = s.blocked.keys().collect();
    blocked.sort();
    for path in blocked {
        if path_ok(path) {
            out.push_str("block ");
            push_hex(&mut out, path);
            out.push('\n');
        }
    }
    let mut profiles: Vec<&Profile> = s.profiles.iter().collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    for p in profiles {
        if !name_ok(&p.name) {
            continue;
        }
        // Writable emptiness: a profile whose only entries
        // are over-cap paths writes no entry lines, so it
        // still needs the empty marker to survive reload.
        if p.modes
            .iter()
            .all(|(path, m)| *m == Mode::Free || !path_ok(path))
            && p.blocked.iter().all(|path| !path_ok(path))
            && p.limits.iter().all(|(path, _)| !path_ok(path))
            && p.limit_kb.is_none()
            && p.focus.is_none()
            && p.guard.is_none()
            && p.autoboost.is_none()
            && p.schedules.is_none()
        {
            // An empty profile is still a profile ("no rules");
            // without a marker line it would vanish on reload
            // while settings.profile still names it.
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            out.push_str(" empty\n");
        }
        for (path, mode) in &p.modes {
            if *mode == Mode::Free || !path_ok(path) {
                continue;
            }
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            out.push_str(" mode ");
            push_hex(&mut out, path);
            let _ = writeln!(out, " {}", mode.word());
        }
        for path in &p.blocked {
            if path_ok(path) {
                out.push_str("profile ");
                push_hex(&mut out, &p.name);
                out.push_str(" block ");
                push_hex(&mut out, path);
                out.push('\n');
            }
        }
        for (path, kb) in &p.limits {
            if path_ok(path) {
                out.push_str("profile ");
                push_hex(&mut out, &p.name);
                out.push_str(" limit ");
                push_hex(&mut out, path);
                let _ = writeln!(out, " {kb}");
            }
        }
        if let Some(kb) = p.limit_kb {
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            let _ = writeln!(out, " rate {kb}");
        }
        if let Some(on) = p.focus {
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            let _ = writeln!(out, " focus {}", on as u8);
        }
        if let Some(on) = p.guard {
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            let _ = writeln!(out, " guard {}", on as u8);
        }
        if let Some(on) = p.autoboost {
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            let _ = writeln!(out, " autoboost {}", on as u8);
        }
        if let Some(schedules) = &p.schedules {
            // The marker separates "captured, none" from a
            // profile written before schedules were captured.
            out.push_str("profile ");
            push_hex(&mut out, &p.name);
            out.push_str(" schedules\n");
            for sc in schedules {
                if !path_ok(&sc.path) {
                    continue;
                }
                out.push_str("profile ");
                push_hex(&mut out, &p.name);
                out.push_str(" sched ");
                push_hex(&mut out, &sc.path);
                let _ = writeln!(
                    out,
                    " {} {} {} {} {}",
                    sc.mode.word(),
                    sc.start_min,
                    sc.end_min,
                    sc.days,
                    sc.enabled as u8
                );
            }
        }
    }
    let mut scheds: Vec<&Schedule> = s.schedules.iter().collect();
    scheds.sort_by(|a, b| a.path.cmp(&b.path).then(a.start_min.cmp(&b.start_min)));
    for sc in scheds {
        if !path_ok(&sc.path) {
            continue;
        }
        out.push_str("sched ");
        push_hex(&mut out, &sc.path);
        let _ = writeln!(
            out,
            " {} {} {} {} {}",
            sc.mode.word(),
            sc.start_min,
            sc.end_min,
            sc.days,
            sc.enabled as u8
        );
    }
    for line in unknown {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
pub fn parse(text: &str) -> State {
    parse_full(text).0
}

/// Cardinality caps at parse. The config sits beside the exe
/// where unelevated software can write it, and Airo parses it
/// elevated at launch: a planted file must not turn profile
/// lookup or entry replacement quadratic, or grow state
/// without bound. Real configs hold a handful of profiles
/// and at most hundreds of rules. A line past a cap is kept
/// verbatim like an unknown line — not enforced, not erased
/// — so nothing a newer build wrote is lost by this one.
pub const MAX_PROFILES: usize = 256;
pub const MAX_PROFILE_ENTRIES: usize = 4_096;
pub const MAX_RULES: usize = 16_384;
pub const MAX_SCHEDULES: usize = 4_096;
pub const MAX_PATH_LEN: usize = 1_024;
pub const MAX_PROFILE_NAME_LEN: usize = 256;
pub const MAX_UNKNOWN_LINES: usize = 32_768;

/// A rule path this build will enforce: a plain local drive
/// path within the length cap. A UNC rule
/// would make elevated Airo reach out to a network share —
/// enforcement and icon extraction alike — for a path planted
/// in a file unelevated software can write, so a UNC line is
/// kept verbatim and not enforced, exactly like a relative
/// one. The \\?\ drive form is local and stays enforced.
/// Public for the save choke point: a live rule this
/// predicate refuses (a UNC or relative path a running app
/// reported) applies now and goes inert after a restart,
/// and that must be said, not silent.
pub fn rule_path(path: &str) -> bool {
    path.len() <= MAX_PATH_LEN
        && is_rule_path(path)
        && !(path.starts_with("\\\\") && !path.starts_with("\\\\?\\"))
        && !path
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("\\\\?\\UNC\\"))
}

/// Side indexes for one profile while parsing, so replacing
/// an entry is a map lookup instead of a scan of every entry
/// the profile already holds.
#[derive(Default)]
struct ProfileIndex {
    modes: HashMap<String, usize>,
    limits: HashMap<String, usize>,
    blocked: std::collections::HashSet<String>,
    scheds: std::collections::HashSet<(String, Mode, u16, u16, u8, bool)>,
}

/// Parse, and hand back every line this build did not understand
/// so it can be written back unchanged.
///
/// A known line is consumed only in the exact shape serialize
/// writes: exact token count, value in the range serialize
/// can produce. A known line with extra tokens, an
/// out-of-range value a clamp would rewrite, a zero limit, or
/// a Free mode is kept verbatim and changes nothing, like an
/// unknown line — consuming it and writing back a different
/// line is how a downgrade silently loses what a newer build
/// (or a hand edit) meant. Files 0.3.2 wrote are already in
/// the exact shape and parse identically.
pub fn parse_full(text: &str) -> (State, Vec<String>) {
    let (s, unknown, _dropped) = parse_full_counted(text);
    (s, unknown)
}

/// parse_full, plus how many kept lines fell past
/// MAX_UNKNOWN_LINES and were dropped. Those lines are
/// erased by the next save, so the count must surface:
/// the recovery contract (core::config::recover) should
/// treat dropped > 0 like Corrupt — back the file up and
/// say so — instead of Partial, which promises every
/// unknown line survives. Until that call site reads this
/// count, the drop is at least visible to any caller that
/// asks, and counted here rather than silent.
pub fn parse_full_counted(text: &str) -> (State, Vec<String>, usize) {
    let mut s = State::default();
    let mut unknown: Vec<String> = Vec::new();
    let mut dropped_unknown: usize = 0;
    // Folded profile name -> position, and one side index per
    // profile: profile_mut used to case-fold every existing
    // name for every profile line.
    let mut profile_at: HashMap<String, usize> = HashMap::new();
    let mut profile_idx: Vec<ProfileIndex> = Vec::new();
    // The profile a validated line belongs to, minting it
    // unless the profile cap is already reached.
    macro_rules! profile_for {
        ($name:expr) => {{
            let folded = fold_profile_name($name);
            match profile_at.get(&folded) {
                Some(&i) => Some(i),
                None if s.profiles.len() < MAX_PROFILES => {
                    let i = s.profiles.len();
                    s.profiles.push(Profile {
                        name: $name.to_string(),
                        ..Profile::default()
                    });
                    profile_idx.push(ProfileIndex::default());
                    profile_at.insert(folded, i);
                    Some(i)
                }
                None => None,
            }
        }};
    }
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let tok: Vec<&str> = line.split(' ').collect();
        let mut keep = true;
        match tok[0] {
            "airo" => {
                // Version banner: any version loads, in the
                // exact two-token shape.
                if tok.len() == 2 && !tok[1].is_empty() {
                    keep = false;
                }
            }
            "set" => {
                // A value this build cannot read is kept
                // verbatim and changes nothing, like an unknown
                // key: "set tray maybe" used to read as off and
                // the line was then erased, flipping a switch
                // the file never asked to flip. Only the exact
                // forms serialize writes are consumed.
                let key = tok.get(1).copied().unwrap_or("");
                let val = tok.get(2).copied().unwrap_or("");
                let b = match val {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => None,
                };
                let exact = tok.len() == 3;
                match key {
                    "tray" if exact => {
                        if let Some(b) = b {
                            s.settings.tray = b;
                            keep = false;
                        }
                    }
                    "focus" if exact => {
                        if let Some(b) = b {
                            s.settings.focus = b;
                            keep = false;
                        }
                    }
                    "guard" if exact => {
                        if let Some(b) = b {
                            s.settings.guard = b;
                            keep = false;
                        }
                    }
                    "autoboost" if exact => {
                        if let Some(b) = b {
                            s.settings.autoboost = b;
                            keep = false;
                        }
                    }
                    "zoom" if exact => {
                        // Out of range is kept, not clamped into
                        // a different line on the next save.
                        if let Ok(v) = val.parse::<u32>() {
                            if (80..=200).contains(&v) {
                                s.settings.zoom = v;
                                keep = false;
                            }
                        }
                    }
                    "limit_kb" if exact => {
                        if let Ok(v) = val.parse::<u32>() {
                            if (10..=100_000).contains(&v) {
                                s.settings.limit_kb = v;
                                keep = false;
                            }
                        }
                    }
                    "budget_mb" if exact => {
                        if let Ok(v) = val.parse::<u32>() {
                            if v <= 10_000_000 {
                                s.settings.budget_mb = v;
                                keep = false;
                            }
                        }
                    }
                    "profile" if exact => {
                        if let Some(p) = dehex(val) {
                            if p.len() <= MAX_PROFILE_NAME_LEN {
                                s.settings.profile = p;
                                keep = false;
                            }
                        }
                    }
                    "sort" if tok.len() == 4 => {
                        // Key and direction land together or
                        // not at all: a junk half is kept
                        // verbatim and the order in force
                        // stays, never a guessed direction.
                        let desc = match tok[3] {
                            "0" => Some(false),
                            "1" => Some(true),
                            _ => None,
                        };
                        if let (Some(k), Some(d)) = (SortKey::from_word(val), desc) {
                            s.settings.sort = k;
                            s.settings.sort_desc = d;
                            keep = false;
                        }
                    }
                    "update_check" if exact => {
                        if let Some(b) = b {
                            s.settings.update_check = b;
                            keep = false;
                        }
                    }
                    "update_dismissed" | "update_later" if exact => {
                        // Only a real version is consumed; a
                        // junk value is kept verbatim and
                        // dismisses nothing. The cap is generous
                        // so a long prerelease dismissal written
                        // by hand still survives; the value is
                        // stored canonically either way.
                        if let Some(v) = dehex(val) {
                            if v.len() <= 256 {
                                if let Some(c) = crate::core::update::canonical_version(&v) {
                                    if tok[1] == "update_dismissed" {
                                        s.settings.update_dismissed = c;
                                    } else {
                                        s.settings.update_later = c;
                                    }
                                    keep = false;
                                }
                            }
                        }
                    }
                    "update_last_check" if exact => {
                        if let Ok(v) = val.parse::<u64>() {
                            s.settings.update_last_check = v;
                            keep = false;
                        }
                    }
                    // A key from a newer build (or a hand edit):
                    // keep the line, change nothing.
                    _ => {}
                }
            }
            "mode" if tok.len() == 3 => {
                if let (Some(p), Some(mode)) = (
                    dehex(tok[1]).filter(|p| rule_path(p)),
                    Mode::from_word(tok[2]),
                ) {
                    // Free is kept verbatim, here and in a
                    // profile alike: serialize never writes it,
                    // and consuming it in one place while
                    // keeping it in the other was the
                    // inconsistency that lost lines on downgrade.
                    if mode != Mode::Free {
                        let p = p.to_lowercase();
                        if s.modes.contains_key(&p) || s.modes.len() < MAX_RULES {
                            s.modes.insert(p, mode);
                            keep = false;
                        }
                    }
                }
            }
            "limit" if tok.len() == 3 => {
                if let (Some(p), Ok(kb)) = (
                    dehex(tok[1]).filter(|p| rule_path(p)),
                    tok[2].parse::<u32>(),
                ) {
                    // Zero and out-of-range rates are kept,
                    // not dropped or clamped away.
                    if (10..=100_000).contains(&kb) {
                        let p = p.to_lowercase();
                        if s.limits.contains_key(&p) || s.limits.len() < MAX_RULES {
                            s.limits.insert(p, kb);
                            keep = false;
                        }
                    }
                }
            }
            "block" if tok.len() == 2 => {
                if let Some(p) = dehex(tok[1]).filter(|p| rule_path(p)) {
                    let p = p.to_lowercase();
                    if s.blocked.contains_key(&p) || s.blocked.len() < MAX_RULES {
                        s.blocked.insert(p, ());
                        keep = false;
                    }
                }
            }
            "profile" if tok.len() >= 3 => {
                if let Some(name) = dehex(tok[1]).filter(|n| n.len() <= MAX_PROFILE_NAME_LEN) {
                    match tok[2] {
                        "mode" if tok.len() == 5 => {
                            if let (Some(p), Some(mode)) = (
                                dehex(tok[3]).filter(|p| rule_path(p)),
                                Mode::from_word(tok[4]),
                            ) {
                                if mode != Mode::Free {
                                    let p = p.to_lowercase();
                                    let full = profile_at
                                        .get(&fold_profile_name(&name))
                                        .is_some_and(|&i| {
                                            !profile_idx[i].modes.contains_key(&p)
                                                && s.profiles[i].modes.len() >= MAX_PROFILE_ENTRIES
                                        });
                                    if !full {
                                        if let Some(i) = profile_for!(&name) {
                                            match profile_idx[i].modes.get(&p) {
                                                Some(&at) => {
                                                    s.profiles[i].modes[at].1 = mode;
                                                }
                                                None => {
                                                    profile_idx[i].modes.insert(
                                                        p.clone(),
                                                        s.profiles[i].modes.len(),
                                                    );
                                                    s.profiles[i].modes.push((p, mode));
                                                }
                                            }
                                            keep = false;
                                        }
                                    }
                                }
                            }
                        }
                        "block" if tok.len() == 4 => {
                            if let Some(p) = dehex(tok[3]).filter(|p| rule_path(p)) {
                                let p = p.to_lowercase();
                                let full =
                                    profile_at.get(&fold_profile_name(&name)).is_some_and(|&i| {
                                        !profile_idx[i].blocked.contains(&p)
                                            && s.profiles[i].blocked.len() >= MAX_PROFILE_ENTRIES
                                    });
                                if !full {
                                    if let Some(i) = profile_for!(&name) {
                                        if profile_idx[i].blocked.insert(p.clone()) {
                                            s.profiles[i].blocked.push(p);
                                        }
                                        keep = false;
                                    }
                                }
                            }
                        }
                        "limit" if tok.len() == 5 => {
                            if let (Some(p), Ok(kb)) = (
                                dehex(tok[3]).filter(|p| rule_path(p)),
                                tok[4].parse::<u32>(),
                            ) {
                                if (10..=100_000).contains(&kb) {
                                    let p = p.to_lowercase();
                                    let full = profile_at
                                        .get(&fold_profile_name(&name))
                                        .is_some_and(|&i| {
                                            !profile_idx[i].limits.contains_key(&p)
                                                && s.profiles[i].limits.len() >= MAX_PROFILE_ENTRIES
                                        });
                                    if !full {
                                        if let Some(i) = profile_for!(&name) {
                                            match profile_idx[i].limits.get(&p) {
                                                Some(&at) => {
                                                    s.profiles[i].limits[at].1 = kb;
                                                }
                                                None => {
                                                    profile_idx[i].limits.insert(
                                                        p.clone(),
                                                        s.profiles[i].limits.len(),
                                                    );
                                                    s.profiles[i].limits.push((p, kb));
                                                }
                                            }
                                            keep = false;
                                        }
                                    }
                                }
                            }
                        }
                        "rate" if tok.len() == 4 => {
                            if let Ok(kb) = tok[3].parse::<u32>() {
                                if (10..=100_000).contains(&kb) {
                                    if let Some(i) = profile_for!(&name) {
                                        s.profiles[i].limit_kb = Some(kb);
                                        keep = false;
                                    }
                                }
                            }
                        }
                        "focus" if tok.len() == 4 => {
                            if let Some(v @ ("0" | "1")) = tok.get(3).copied() {
                                if let Some(i) = profile_for!(&name) {
                                    s.profiles[i].focus = Some(v == "1");
                                    keep = false;
                                }
                            }
                        }
                        "guard" if tok.len() == 4 => {
                            if let Some(v @ ("0" | "1")) = tok.get(3).copied() {
                                if let Some(i) = profile_for!(&name) {
                                    s.profiles[i].guard = Some(v == "1");
                                    keep = false;
                                }
                            }
                        }
                        "autoboost" if tok.len() == 4 => {
                            if let Some(v @ ("0" | "1")) = tok.get(3).copied() {
                                if let Some(i) = profile_for!(&name) {
                                    s.profiles[i].autoboost = Some(v == "1");
                                    keep = false;
                                }
                            }
                        }
                        "schedules" if tok.len() == 3 => {
                            if let Some(i) = profile_for!(&name) {
                                if s.profiles[i].schedules.is_none() {
                                    s.profiles[i].schedules = Some(Vec::new());
                                }
                                keep = false;
                            }
                        }
                        "sched" if tok.len() == 9 => {
                            let parsed = (
                                dehex(tok[3]).filter(|p| rule_path(p)),
                                Mode::from_word(tok[4]),
                                tok[5].parse::<u16>().ok(),
                                tok[6].parse::<u16>().ok(),
                                tok[7].parse::<u8>().ok(),
                                match tok[8] {
                                    "0" => Some(false),
                                    "1" => Some(true),
                                    _ => None,
                                },
                            );
                            if let (
                                Some(path),
                                Some(mode),
                                Some(start),
                                Some(end),
                                Some(days),
                                Some(enabled),
                            ) = parsed
                            {
                                if mode != Mode::Free
                                    && start < 1440
                                    && end <= 1440
                                    && start != end
                                    && days <= 0x7f
                                {
                                    let sc = Schedule {
                                        path: path.to_lowercase(),
                                        mode,
                                        start_min: start,
                                        end_min: end,
                                        days,
                                        enabled,
                                    };
                                    let key = (
                                        sc.path.clone(),
                                        sc.mode,
                                        sc.start_min,
                                        sc.end_min,
                                        sc.days,
                                        sc.enabled,
                                    );
                                    let full = profile_at
                                        .get(&fold_profile_name(&name))
                                        .is_some_and(|&i| {
                                            !profile_idx[i].scheds.contains(&key)
                                                && s.profiles[i]
                                                    .schedules
                                                    .as_ref()
                                                    .is_some_and(|l| l.len() >= MAX_PROFILE_ENTRIES)
                                        });
                                    if !full {
                                        if let Some(i) = profile_for!(&name) {
                                            if profile_idx[i].scheds.insert(key) {
                                                s.profiles[i]
                                                    .schedules
                                                    .get_or_insert_with(Vec::new)
                                                    .push(sc);
                                            }
                                            keep = false;
                                        }
                                    }
                                }
                            }
                        }
                        "empty" if tok.len() == 3 && profile_for!(&name).is_some() => {
                            keep = false;
                        }
                        _ => {}
                    }
                }
            }
            "sched" if tok.len() == 6 || tok.len() == 7 => {
                let parsed = (
                    dehex(tok[1]).filter(|p| rule_path(p)),
                    Mode::from_word(tok[2]),
                    tok[3].parse::<u16>().ok(),
                    tok[4].parse::<u16>().ok(),
                    tok[5].parse::<u8>().ok(),
                    // Absent means enabled (older files); a
                    // present value must be exactly 0 or 1, or
                    // the line is kept verbatim instead of
                    // silently disabling the schedule.
                    match tok.get(6).copied() {
                        None => Some(true),
                        Some("0") => Some(false),
                        Some("1") => Some(true),
                        Some(_) => None,
                    },
                );
                if let (Some(path), Some(mode), Some(start), Some(end), Some(days), Some(enabled)) =
                    parsed
                {
                    if mode != Mode::Free
                        && start < 1440
                        && end <= 1440
                        && start != end
                        && days <= 0x7f
                        && s.schedules.len() < MAX_SCHEDULES
                    {
                        s.schedules.push(Schedule {
                            path: path.to_lowercase(),
                            mode,
                            start_min: start,
                            end_min: end,
                            days,
                            enabled,
                        });
                        keep = false;
                    }
                }
            }
            _ => {}
        }
        if keep {
            if unknown.len() < MAX_UNKNOWN_LINES {
                unknown.push(line.to_string());
            } else {
                dropped_unknown += 1;
            }
        }
    }
    // Exact duplicate schedule lines (a hand edit, a double
    // save) collapse to one; distinct windows for one app
    // stay. Dedupe by full identity, not adjacency: the
    // sort key (path, start, end) let a same-window rule
    // with a different mode/days sit between two identical
    // lines, and dedup_by only collapses neighbours.
    s.schedules.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.start_min.cmp(&b.start_min))
            .then(a.end_min.cmp(&b.end_min))
    });
    let mut seen: std::collections::HashSet<(String, Mode, u16, u16, u8, bool)> =
        std::collections::HashSet::new();
    s.schedules.retain(|sc| {
        seen.insert((
            sc.path.clone(),
            sc.mode,
            sc.start_min,
            sc.end_min,
            sc.days,
            sc.enabled,
        ))
    });
    (s, unknown, dropped_unknown)
}

/// Profile-name folding for comparison only; the stored name
/// keeps its typed casing. Greek final sigma folds to sigma,
/// as case folding (not plain lowercasing) requires.
fn fold_profile_name(s: &str) -> String {
    // Caseless identity: lowercase, then the folds lowercase
    // alone misses — final sigma to sigma, long s to s, and
    // sharp s (either case; capital lowers to it) to ss — so
    // a profile saved as one spelling is found, replaced and
    // deleted under its case-equivalent twin.
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        match c {
            '\u{03c2}' => out.push('\u{03c3}'),
            '\u{017f}' => out.push('s'),
            '\u{00df}' => out.push_str("ss"),
            _ => out.push(c),
        }
    }
    out
}

/// One profile identity, letter case aside.
pub fn same_profile_name(a: &str, b: &str) -> bool {
    !a.is_empty() && fold_profile_name(a) == fold_profile_name(b)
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
    fn duplicate_schedules_collapse_even_when_not_adjacent() {
        // Same path/start/end, a different-mode rule between
        // the two identical lines: adjacency dedupe kept both.
        let path = hex("c:\\a.exe");
        let text = format!(
            "airo 2\nsched {path} limit 1080 1380 127 1\nsched {path} boost 1080 1380 31 1\nsched {path} limit 1080 1380 127 1\n"
        );
        let s = parse(&text);
        assert_eq!(s.schedules.len(), 2, "{:?}", s.schedules);
        assert_eq!(
            s.schedules
                .iter()
                .filter(|sc| sc.mode == Mode::Limit)
                .count(),
            1
        );
    }

    #[test]
    fn serialize_enforces_the_parse_caps() {
        let long_path = format!("c:\\{}.exe", "a".repeat(MAX_PATH_LEN));
        assert!(long_path.len() > MAX_PATH_LEN);
        let long_name = "n".repeat(MAX_PROFILE_NAME_LEN + 1);
        let mut s = State::default();
        s.settings.profile = long_name.clone();
        s.modes.insert(long_path.clone(), Mode::Boost);
        s.modes.insert("c:\\ok.exe".into(), Mode::Limit);
        s.blocked.insert(long_path.clone(), ());
        s.limits.insert(long_path.clone(), 100);
        s.schedules.push(Schedule {
            path: long_path.clone(),
            mode: Mode::Limit,
            start_min: 60,
            end_min: 120,
            days: 0x7f,
            enabled: true,
        });
        s.profiles.push(Profile {
            name: long_name,
            modes: vec![("c:\\ok.exe".into(), Mode::Boost)],
            ..Profile::default()
        });
        s.profiles.push(Profile {
            name: "Fine".into(),
            modes: vec![(long_path, Mode::Boost), ("c:\\ok.exe".into(), Mode::Boost)],
            ..Profile::default()
        });
        let text = serialize(&s);
        // Nothing written that parse would refuse: the round
        // trip keeps no unknown lines and loses no live rule.
        let (back, unknown) = parse_full(&text);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(back.modes.len(), 1);
        assert!(back.blocked.is_empty() && back.limits.is_empty());
        assert!(back.schedules.is_empty());
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].name, "Fine");
        assert_eq!(back.profiles[0].modes.len(), 1);
        assert!(back.settings.profile.is_empty());
        // At the cap exactly still saves; past it refuses.
        let mut s = State::default();
        assert!(s.save_profile(&"n".repeat(MAX_PROFILE_NAME_LEN)));
        assert!(!s.save_profile(&"n".repeat(MAX_PROFILE_NAME_LEN + 1)));
        assert_eq!(s.profiles.len(), 1);
    }

    #[test]
    fn unknown_lines_past_the_cap_are_counted_not_silent() {
        let mut text = String::from("airo 2\nset tray 1\n");
        for i in 0..MAX_UNKNOWN_LINES + 5 {
            text.push_str(&format!("future_key_{i} 1\n"));
        }
        let (_s, unknown, dropped) = parse_full_counted(&text);
        assert_eq!(unknown.len(), MAX_UNKNOWN_LINES);
        assert_eq!(dropped, 5);
        // Under the cap nothing is dropped.
        let (_s, unknown, dropped) = parse_full_counted("airo 2\nfuture 1\n");
        assert_eq!(unknown.len(), 1);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn junk_is_ignored() {
        let s = parse("airo 1\ngarbage\nmode zz boost\nset limit_kb abc\n");
        assert_eq!(s.settings.limit_kb, 100);
        assert!(s.modes.is_empty());
    }

    #[test]
    fn an_out_of_range_rate_is_kept_not_clamped() {
        // Consuming and clamping rewrote the line on the next
        // save; kept verbatim, it changes nothing this run and
        // survives for whoever wrote it. Bounds are exact.
        let (s, unknown) = parse_full("set limit_kb 99999999\n");
        assert_eq!(s.settings.limit_kb, 100);
        assert_eq!(unknown, vec!["set limit_kb 99999999"]);
        assert_eq!(parse("set limit_kb 10\n").settings.limit_kb, 10);
        assert_eq!(parse("set limit_kb 100000\n").settings.limit_kb, 100_000);
        assert_eq!(parse("set limit_kb 9\n").settings.limit_kb, 100);
        assert_eq!(parse("set limit_kb 100001\n").settings.limit_kb, 100);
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
        assert_eq!(
            unknown,
            vec!["set future_flag 1", "set theme midnight", "weird line here"]
        );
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
    fn update_settings_compat_both_ways() {
        // A 0.4.0 config (no update keys) loads with the
        // defaults: checks on, nothing dismissed, never checked.
        let old = "airo 2\nset tray 1\nset limit_kb 250\nset sort total 1\n";
        let s = parse(old);
        assert!(s.settings.update_check);
        assert_eq!(s.settings.update_dismissed, "");
        assert_eq!(s.settings.update_later, "");
        assert_eq!(s.settings.update_last_check, 0);
        // New values round-trip exactly.
        let mut s = State::default();
        s.settings.update_check = false;
        s.settings.update_dismissed = "0.4.1.0".into();
        s.settings.update_later = "v0.4.2+build".into();
        s.settings.update_last_check = 1_767_000_000;
        let text = serialize(&s);
        assert!(text.contains("set update_check 0\n"), "{text}");
        assert!(
            text.contains("set update_last_check 1767000000\n"),
            "{text}"
        );
        let back = parse(&text);
        assert!(!back.settings.update_check);
        // Canonical on disk and on load: 0.4.1.0 is 0.4.1.
        assert_eq!(back.settings.update_dismissed, "0.4.1");
        assert_eq!(back.settings.update_later, "0.4.2");
        // A dismissed version longer than 64 chars survives.
        let long = format!("0.4.1-{}", "beta.".repeat(20).trim_end_matches('.'));
        let line = format!("set update_dismissed {}\n", hex(&long));
        let s = parse(&line);
        assert_eq!(
            s.settings.update_dismissed,
            crate::core::update::canonical_version(&long).unwrap()
        );
        assert_eq!(back.settings.update_last_check, 1_767_000_000);
        // An older build reading this file keeps the update
        // lines verbatim as unknown keys (the same mechanism
        // unknown_keys_survive_a_round_trip pins): simulate it
        // by checking the lines are exact-token lines a parser
        // without these keys would not consume. Here the proof
        // is the junk half: values this build cannot read are
        // kept verbatim and change nothing.
        for junk in [
            "set update_check maybe",
            "set update_check 1 extra",
            "set update_dismissed zz",
            "set update_dismissed 62616e616e61",
            "set update_last_check -5",
            "set update_last_check soon",
        ] {
            let (s, unknown) = parse_full(&format!("{junk}\n"));
            assert_eq!(unknown, vec![junk], "{junk}");
            assert!(s.settings.update_check, "{junk}");
            assert_eq!(s.settings.update_dismissed, "", "{junk}");
            assert_eq!(s.settings.update_last_check, 0, "{junk}");
            // And the line is written back unchanged.
            assert!(serialize_with(&s, &unknown).contains(&format!("{junk}\n")));
        }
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
        assert_eq!(
            gaming.modes,
            vec![("c:\\game.exe".to_string(), Mode::Boost)]
        );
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
            limit_kb: None,
            focus: None,
            guard: None,
            autoboost: None,
            schedules: None,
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
    fn changing_a_per_app_rate_ends_the_profile_label() {
        let mut s = State::default();
        s.limits.insert("c:\\game.exe".into(), 250);
        s.settings.profile = "Gaming".into();
        // Re-entering the rate in force changes nothing.
        s.set_app_limit("c:\\game.exe", 250);
        assert_eq!(s.settings.profile, "Gaming");
        // Clearing a rate that is not set changes nothing.
        s.set_app_limit("c:\\other.exe", 0);
        assert_eq!(s.settings.profile, "Gaming");
        // A real change ends the label: the live rules no
        // longer match the profile they came from.
        s.set_app_limit("c:\\game.exe", 500);
        assert_eq!(s.limits["c:\\game.exe"], 500);
        assert!(s.settings.profile.is_empty());
        // Removing a rate is a change too, and rates clamp to
        // the same bounds the file parser enforces.
        s.settings.profile = "Gaming".into();
        s.set_app_limit("c:\\game.exe", 0);
        assert!(!s.limits.contains_key("c:\\game.exe"));
        assert!(s.settings.profile.is_empty());
        s.set_app_limit("c:\\game.exe", 5);
        assert_eq!(s.limits["c:\\game.exe"], 10);
        s.set_app_limit("c:\\game.exe", 999_999);
        assert_eq!(s.limits["c:\\game.exe"], 100_000);
    }

    #[test]
    fn a_profile_restores_the_shared_limit_rate_it_captured() {
        // The shared rate is the effective cap for a Limit app
        // with no rate of its own, so capture -> change ->
        // apply must bring the saved cap back, through the
        // file as well as in memory.
        let mut s = State::default();
        s.settings.limit_kb = 250;
        s.modes.insert("c:\\work.exe".into(), Mode::Limit);
        let p = s.capture("Work");
        assert_eq!(p.limit_kb, Some(250));
        let back = parse(&serialize(&State {
            profiles: vec![p.clone()],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].limit_kb, Some(250));
        s.set_limit_rate(1000);
        assert_eq!(s.settings.limit_kb, 1000);
        s.apply_profile(&back.profiles[0]);
        assert_eq!(s.settings.limit_kb, 250);
        assert_eq!(s.settings.profile, "Work");
        // Editing the shared rate afterwards ends the label,
        // like a per-app rate edit; re-entering it does not.
        s.set_limit_rate(250);
        assert_eq!(s.settings.profile, "Work");
        s.set_limit_rate(500);
        assert!(s.settings.profile.is_empty());
        // Clamps match the parser bounds.
        s.set_limit_rate(5);
        assert_eq!(s.settings.limit_kb, 10);
        s.set_limit_rate(999_999);
        assert_eq!(s.settings.limit_kb, 100_000);
        // A profile from before the rate was captured keeps
        // the rate in force instead of inventing one.
        let old = parse("profile 576f726b mode 633a5c612e657865 limit\n");
        assert_eq!(old.profiles[0].limit_kb, None);
        s.apply_profile(&old.profiles[0]);
        assert_eq!(s.settings.limit_kb, 100_000);
    }

    #[test]
    fn a_profile_restores_the_focus_it_captured() {
        // Focus decides whether background apps share the
        // capped budget at all, so capture -> flip -> apply
        // must bring the saved switch back, through the file.
        let mut s = State::default();
        s.settings.focus = true;
        let p = s.capture("Gaming");
        assert_eq!(p.focus, Some(true));
        let back = parse(&serialize(&State {
            profiles: vec![p],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].focus, Some(true));
        s.settings.profile = "Gaming".into();
        // Setting the state in force keeps the label; a real
        // flip ends it, like a rate edit does.
        s.set_focus(true);
        assert_eq!(s.settings.profile, "Gaming");
        s.set_focus(false);
        assert!(!s.settings.focus);
        assert!(s.settings.profile.is_empty());
        s.apply_profile(&back.profiles[0]);
        assert!(s.settings.focus);
        assert_eq!(s.settings.profile, "Gaming");
        // A profile from before Focus was captured keeps the
        // switch as it stands instead of inventing a state.
        let old = parse("profile 576f726b mode 633a5c612e657865 limit\n");
        assert_eq!(old.profiles[0].focus, None);
        s.apply_profile(&old.profiles[0]);
        assert!(s.settings.focus);
        // A junk focus value is kept verbatim, never guessed,
        // and does not mint a profile out of nothing.
        let (junk, unknown) = parse_full("profile 576f726b focus maybe\n");
        assert!(junk.profiles.is_empty());
        assert_eq!(unknown.len(), 1);
    }

    #[test]
    fn a_profile_restores_the_latency_guard_it_captured() {
        // Guard scales the Focus budget, so capture -> flip ->
        // apply must bring the saved switch back, through the
        // file; the default is on, so save the off state.
        let mut s = State::default();
        s.settings.guard = false;
        let p = s.capture("Gaming");
        assert_eq!(p.guard, Some(false));
        let back = parse(&serialize(&State {
            profiles: vec![p],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].guard, Some(false));
        s.settings.guard = true;
        s.settings.profile = "Gaming".into();
        // Setting the state in force keeps the label; a real
        // flip ends it, like a Focus flip does.
        s.set_guard(true);
        assert_eq!(s.settings.profile, "Gaming");
        s.set_guard(false);
        assert!(!s.settings.guard);
        assert!(s.settings.profile.is_empty());
        s.settings.guard = true;
        s.apply_profile(&back.profiles[0]);
        assert!(!s.settings.guard);
        assert_eq!(s.settings.profile, "Gaming");
        // A profile from before Guard was captured keeps the
        // switch as it stands instead of inventing a state.
        let old = parse("profile 576f726b mode 633a5c612e657865 limit\n");
        assert_eq!(old.profiles[0].guard, None);
        s.settings.guard = true;
        s.apply_profile(&old.profiles[0]);
        assert!(s.settings.guard);
        // A junk guard value is kept verbatim, never guessed,
        // and does not mint a profile out of nothing.
        let (junk, unknown) = parse_full("profile 576f726b guard maybe\n");
        assert!(junk.profiles.is_empty());
        assert_eq!(unknown.len(), 1);
    }

    #[test]
    fn a_profile_restores_the_auto_boost_it_captured() {
        // Auto-boost overlays a Boost on a foreground game, so
        // capture -> flip -> apply must bring the saved switch
        // back, through the file; the default is off, so save
        // the on state.
        let mut s = State::default();
        s.settings.autoboost = true;
        let p = s.capture("Gaming");
        assert_eq!(p.autoboost, Some(true));
        let back = parse(&serialize(&State {
            profiles: vec![p],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].autoboost, Some(true));
        s.settings.profile = "Gaming".into();
        // Setting the state in force keeps the label; a real
        // flip ends it, like a Guard flip does.
        s.set_autoboost(true);
        assert_eq!(s.settings.profile, "Gaming");
        s.set_autoboost(false);
        assert!(!s.settings.autoboost);
        assert!(s.settings.profile.is_empty());
        s.apply_profile(&back.profiles[0]);
        assert!(s.settings.autoboost);
        assert_eq!(s.settings.profile, "Gaming");
        // A profile from before auto-boost was captured keeps
        // the switch as it stands instead of inventing a state.
        let old = parse("profile 576f726b mode 633a5c612e657865 limit\n");
        assert_eq!(old.profiles[0].autoboost, None);
        s.apply_profile(&old.profiles[0]);
        assert!(s.settings.autoboost);
        // A junk auto-boost value is kept verbatim, never
        // guessed, and does not mint a profile out of nothing.
        let (junk, unknown) = parse_full("profile 576f726b autoboost maybe\n");
        assert!(junk.profiles.is_empty());
        assert_eq!(unknown.len(), 1);
    }

    #[test]
    fn a_profile_restores_the_schedules_it_captured() {
        // A schedule overlays its mode on the manual rules, so
        // capture -> change -> apply must bring the saved set
        // back through the file, and a captured empty set must
        // clear schedules added later, not read as "unknown".
        let sc = Schedule {
            path: "c:\\steam.exe".into(),
            mode: Mode::Limit,
            start_min: 1080,
            end_min: 1380,
            days: 0x1f,
            enabled: true,
        };
        let mut s = State::default();
        s.schedules.push(sc.clone());
        let p = s.capture("Gaming");
        assert_eq!(p.schedules, Some(vec![sc.clone()]));
        let back = parse(&serialize(&State {
            profiles: vec![p],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].schedules, Some(vec![sc.clone()]));
        s.settings.profile = "Gaming".into();
        // Re-saving the schedule in force keeps the label; a
        // real change ends it, and clearing a missing one
        // changes nothing.
        s.set_schedule(sc.clone());
        assert_eq!(s.settings.profile, "Gaming");
        s.clear_schedule("c:\\other.exe");
        assert_eq!(s.settings.profile, "Gaming");
        s.clear_schedule("c:\\steam.exe");
        assert!(s.schedules.is_empty());
        assert!(s.settings.profile.is_empty());
        s.apply_profile(&back.profiles[0]);
        assert_eq!(s.schedules, vec![sc]);
        // Captured-empty clears; pre-capture keeps.
        let empty = State::default().capture("Clean");
        let back = parse(&serialize(&State {
            profiles: vec![empty],
            ..State::default()
        }));
        assert_eq!(back.profiles[0].schedules, Some(Vec::new()));
        s.apply_profile(&back.profiles[0]);
        assert!(s.schedules.is_empty());
        s.schedules.push(Schedule {
            path: "c:\\steam.exe".into(),
            mode: Mode::Boost,
            start_min: 60,
            end_min: 120,
            days: 0x7f,
            enabled: false,
        });
        let old = parse("profile 576f726b mode 633a5c612e657865 limit\n");
        assert_eq!(old.profiles[0].schedules, None);
        s.apply_profile(&old.profiles[0]);
        assert_eq!(s.schedules.len(), 1);
        // A junk schedule line is kept verbatim and mints no
        // profile.
        let (junk, unknown) =
            parse_full("profile 576f726b sched 633a5c612e657865 limit 9 9 127 maybe\n");
        assert!(junk.profiles.is_empty());
        assert_eq!(unknown.len(), 1);
    }

    #[test]
    fn a_tick_takes_the_rules_and_profile_names_only() {
        let mut s = State::default();
        s.settings.limit_kb = 250;
        s.modes.insert("c:\\a.exe".into(), Mode::Limit);
        s.limits.insert("c:\\a.exe".into(), 90);
        s.blocked.insert("c:\\b.exe".into(), ());
        s.schedules.push(Schedule {
            path: "c:\\a.exe".into(),
            mode: Mode::Boost,
            start_min: 1080,
            end_min: 1380,
            days: 0x7f,
            enabled: true,
        });
        let mut p = s.capture("Gaming");
        p.modes.push(("c:\\c.exe".into(), Mode::Boost));
        s.profiles = vec![p, s.capture("Work")];
        let t = s.tick_rules();
        assert_eq!(t.settings.limit_kb, 250);
        assert_eq!(t.modes, s.modes);
        assert_eq!(t.limits, s.limits);
        assert_eq!(t.blocked, s.blocked);
        assert_eq!(t.schedules, s.schedules);
        // Names in saved order; the captured rules stay behind.
        assert_eq!(t.profile_names, ["Gaming", "Work"]);
        // Empty state stays empty, nothing invented.
        let t = State::default().tick_rules();
        assert!(t.modes.is_empty() && t.profile_names.is_empty() && t.schedules.is_empty());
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
        let day = Schedule {
            path: "x".into(),
            mode: Mode::Limit,
            start_min: 1080,
            end_min: 1380,
            days: 0x7f,
            enabled: true,
        };
        assert!(!day.active(0, 1079));
        assert!(day.active(0, 1080));
        assert!(day.active(0, 1379));
        assert!(!day.active(0, 1380));
        // A disabled schedule never fires.
        let mut off = day.clone();
        off.enabled = false;
        assert!(!off.active(0, 1200));
        // Zero-length window is not "always".
        let empty = Schedule {
            start_min: 600,
            end_min: 600,
            ..day.clone()
        };
        assert!(!empty.active(0, 600));
    }

    #[test]
    fn schedule_wrapping_midnight_belongs_to_its_start_day() {
        // Friday 22:00 -> Saturday 06:00, Friday only.
        let night = Schedule {
            path: "x".into(),
            mode: Mode::Limit,
            start_min: 1320,
            end_min: 360,
            days: 1 << 4,
            enabled: true,
        };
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
        let mk = |days: u8| Schedule {
            path: "x".into(),
            mode: Mode::Limit,
            start_min: 0,
            end_min: 60,
            days,
            enabled: true,
        };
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
    fn a_profile_name_is_one_preset_whatever_its_case() {
        let mut s = State::default();
        s.modes.insert("c:\\game.exe".into(), Mode::Boost);
        assert!(s.save_profile("Gaming"));
        s.modes.clear();
        assert!(s.save_profile("gaming"));
        assert_eq!(s.profiles.len(), 1);
        assert_eq!(s.profiles[0].name, "gaming");
        assert!(s.profiles[0].modes.is_empty());
        assert_eq!(s.settings.profile, "gaming");
        assert!(s.save_profile("Work"));
        assert_eq!(s.profiles.len(), 2);
        // Greek: capital sigma folds to final sigma when
        // lowercased, so plain lowercasing would split these.
        assert!(same_profile_name(
            "\u{039f}\u{0394}\u{039f}\u{03a3}",
            "\u{03bf}\u{03b4}\u{03bf}\u{03c3}"
        ));
        // Long s and sharp s fold to their case equivalents.
        assert!(same_profile_name("\u{017f}treet", "STREET"));
        assert!(same_profile_name("Stra\u{00df}e", "STRASSE"));
        assert!(same_profile_name("STRA\u{1e9e}E", "strasse"));
        assert!(!same_profile_name("Gaming", "Work"));
        assert!(!same_profile_name("", ""));
        assert!(!s.save_profile("  "));
        assert_eq!(s.profiles.len(), 2);
        // A file naming both casings loads as one profile, and
        // deleting by either casing removes it and its label.
        let text = format!(
            "profile {} empty\nprofile {} rate 250\n",
            hex("Gaming"),
            hex("gaming")
        );
        let mut back = parse(&text);
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].limit_kb, Some(250));
        back.settings.profile = "GAMING".into();
        back.delete_profile("gaming");
        assert!(back.profiles.is_empty());
        assert!(back.settings.profile.is_empty());
    }

    #[test]
    fn empty_profile_round_trips() {
        let mut s = State::default();
        s.profiles.push(Profile {
            name: "clean".into(),
            modes: Vec::new(),
            blocked: Vec::new(),
            limits: Vec::new(),
            limit_kb: None,
            focus: None,
            guard: None,
            autoboost: None,
            schedules: None,
        });
        s.settings.profile = "clean".into();
        let back = parse(&serialize_with(&s, &[]));
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.profiles[0].name, "clean");
        assert!(back.profiles[0].modes.is_empty() && back.profiles[0].blocked.is_empty());
        assert_eq!(back.settings.profile, "clean");
    }

    #[test]
    fn rules_for_non_file_paths_are_kept_not_enforced() {
        // A hand-edited config naming the "system" pseudo-app or
        // a relative name must not become a live rule: the
        // firewall resolves relative names against the launch
        // folder, and kernel traffic is not a file to limit.
        // The lines survive verbatim; the real rule beside
        // them still loads.
        let text = format!(
            "block {}\nmode {} limit\nblock {}\nsched {} limit 60 120 127 1\nblock {}\n",
            hex("system"),
            hex("chrome.exe"),
            hex("c:\\apps\\chrome.exe"),
            hex("system"),
            hex("\\\\server\\share\\app.exe"),
        );
        let (s, unknown) = parse_full(&text);
        // The UNC rule is kept, not enforced: enforcing it
        // would send elevated Airo to a network share for a
        // path planted in a file unelevated software writes.
        assert_eq!(s.blocked.len(), 1);
        assert!(s.blocked.contains_key("c:\\apps\\chrome.exe"));
        assert!(s.modes.is_empty());
        assert!(s.schedules.is_empty());
        assert_eq!(unknown.len(), 4);
        // Written back unchanged, so the hand edit is the
        // user's to fix, not silently destroyed.
        let out = serialize_with(&s, &unknown);
        for line in &unknown {
            assert!(out.contains(line), "{line}");
        }
    }

    #[test]
    fn a_junk_setting_value_is_kept_not_read_as_off() {
        // Defaults: tray on, guard on, focus/autoboost off.
        // A hand-edited value outside the exact forms written
        // must change nothing and survive verbatim, never
        // flip a switch to off and vanish.
        let text = "set tray maybe\nset guard yes\nset focus 2\nset zoom big\nset limit_kb -5\nset budget_mb lots\nset profile zz\nsched 633a5c612e657865 limit 60 120 127 maybe\nset tray 0\n";
        let (s, unknown) = parse_full(text);
        assert!(!s.settings.tray); // the real 0 still lands
        assert!(s.settings.guard);
        assert!(!s.settings.focus);
        assert_eq!(s.settings.zoom, 100);
        assert_eq!(s.settings.limit_kb, 100);
        assert_eq!(s.settings.budget_mb, 0);
        assert!(s.settings.profile.is_empty());
        assert!(s.schedules.is_empty());
        assert_eq!(unknown.len(), 8);
        let out = serialize_with(&s, &unknown);
        for line in &unknown {
            assert!(out.contains(line), "{line}");
        }
        // And exact values still consume cleanly.
        let (ok, unk) =
            parse_full("set guard 0\nset zoom 125\nsched 633a5c612e657865 limit 60 120 127 0\n");
        assert!(!ok.settings.guard);
        assert_eq!(ok.settings.zoom, 125);
        assert_eq!(ok.schedules.len(), 1);
        assert!(!ok.schedules[0].enabled);
        assert!(unk.is_empty());
    }

    #[test]
    fn the_sort_order_survives_a_restart_as_one_choice() {
        // Every heading, both directions, through the file.
        for (key, desc) in [
            (SortKey::Name, false),
            (SortKey::Name, true),
            (SortKey::Down, true),
            (SortKey::Up, false),
            (SortKey::Session, true),
            (SortKey::Total, false),
        ] {
            let mut s = State::default();
            s.settings.sort = key;
            s.settings.sort_desc = desc;
            let back = parse(&serialize(&s));
            assert_eq!((back.settings.sort, back.settings.sort_desc), (key, desc));
        }
        // No line (an older file) keeps the busiest-first
        // default; a junk half changes nothing and is kept.
        let old = parse("airo 2\nset tray 1\n");
        assert_eq!(
            (old.settings.sort, old.settings.sort_desc),
            (SortKey::Total, true)
        );
        for junk in [
            "set sort name maybe\n",
            "set sort sideways 1\n",
            "set sort name\n",
        ] {
            let (s, unknown) = parse_full(junk);
            assert_eq!(
                (s.settings.sort, s.settings.sort_desc),
                (SortKey::Total, true),
                "{junk}"
            );
            assert_eq!(unknown.len(), 1, "{junk}");
        }
    }

    #[test]
    fn remove_all_rules_also_turns_auto_boost_off() {
        // Auto-boost overlays a Boost on a foreground game, so
        // a remove-all that left it on put a Boost straight
        // back. Everything rule-shaped goes; saved profiles
        // and plain preferences stay.
        let mut s = State::default();
        s.modes.insert("c:\\game.exe".into(), Mode::Boost);
        s.blocked.insert("c:\\bad.exe".into(), ());
        s.limits.insert("c:\\dl.exe".into(), 250);
        s.schedules.push(Schedule {
            path: "c:\\dl.exe".into(),
            mode: Mode::Limit,
            start_min: 60,
            end_min: 120,
            days: 0x7f,
            enabled: true,
        });
        s.settings.focus = true;
        s.settings.autoboost = true;
        s.settings.profile = "Gaming".into();
        s.settings.limit_kb = 500;
        s.settings.budget_mb = 9000;
        s.save_profile("Gaming");
        s.remove_all_rules();
        assert!(s.modes.is_empty() && s.blocked.is_empty());
        assert!(s.limits.is_empty() && s.schedules.is_empty());
        assert!(!s.settings.focus && !s.settings.autoboost);
        assert!(s.settings.profile.is_empty());
        assert_eq!(s.profiles.len(), 1);
        assert_eq!(s.settings.limit_kb, 500);
        assert_eq!(s.settings.budget_mb, 9000);
        assert!(s.settings.guard && s.settings.tray);
        // Through the file too: no rule lines survive.
        let back = parse(&serialize(&s));
        assert!(back.modes.is_empty() && !back.settings.autoboost);
    }

    #[test]
    fn a_known_line_with_extra_tokens_is_kept_verbatim() {
        // Every line shape serialize writes, plus one extra
        // token: none is consumed, none changes state, all
        // survive for the build that meant them.
        let a = hex("c:\\a.exe");
        let prof = hex("Gaming");
        let lines = [
            "airo 2 extra".to_string(),
            "set tray 0 extra".to_string(),
            "set sort name 1 extra".to_string(),
            format!("mode {a} boost extra"),
            format!("limit {a} 250 extra"),
            format!("block {a} extra"),
            format!("profile {prof} mode {a} boost extra"),
            format!("profile {prof} block {a} extra"),
            format!("profile {prof} limit {a} 250 extra"),
            format!("profile {prof} rate 250 extra"),
            format!("profile {prof} focus 1 extra"),
            format!("profile {prof} schedules extra"),
            format!("profile {prof} sched {a} limit 60 120 127 1 extra"),
            format!("profile {prof} empty extra"),
            format!("sched {a} limit 60 120 127 1 extra"),
            // A trailing space is an extra empty token too.
            "set tray 0 ".to_string(),
        ];
        let text = lines.join("\n") + "\n";
        let (s, unknown) = parse_full(&text);
        assert_eq!(unknown.len(), lines.len(), "{unknown:?}");
        assert!(s.settings.tray, "extra-token line flipped tray");
        assert!(s.modes.is_empty() && s.blocked.is_empty());
        assert!(s.limits.is_empty() && s.schedules.is_empty());
        assert!(s.profiles.is_empty());
        // The exact shapes beside them still load.
        let (s, unknown) = parse_full(&format!(
            "airo 2\nset tray 0\nmode {a} boost\nsched {a} limit 60 120 127\n"
        ));
        assert!(unknown.is_empty(), "{unknown:?}");
        assert!(!s.settings.tray);
        assert_eq!(s.modes.len(), 1);
        assert_eq!(s.schedules.len(), 1);
        assert!(s.schedules[0].enabled, "absent enabled means on");
    }

    #[test]
    fn free_and_zero_limit_lines_are_kept_the_same_everywhere() {
        let a = hex("c:\\a.exe");
        let prof = hex("Gaming");
        let text = format!(
            "mode {a} free\nlimit {a} 0\nprofile {prof} mode {a} free\nprofile {prof} limit {a} 0\nprofile {prof} rate 0\nlimit {a} 9\nlimit {a} 100001\n"
        );
        let (s, unknown) = parse_full(&text);
        assert_eq!(unknown.len(), 7, "{unknown:?}");
        assert!(s.modes.is_empty() && s.limits.is_empty());
        assert!(s.profiles.is_empty(), "kept lines mint no profile");
        // Exact bounds load.
        let (s, unknown) = parse_full(&format!("limit {a} 10\nprofile {prof} rate 100000\n"));
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(s.limits["c:\\a.exe"], 10);
        assert_eq!(s.profiles[0].limit_kb, Some(100_000));
    }

    #[test]
    fn unc_rule_paths_are_kept_not_enforced() {
        for path in [
            "\\\\server\\share\\app.exe",
            "\\\\?\\UNC\\server\\share\\app.exe",
            "\\\\?\\unc\\server\\share\\app.exe",
        ] {
            let (s, unknown) = parse_full(&format!("block {}\n", hex(path)));
            assert!(s.blocked.is_empty(), "{path}");
            assert_eq!(unknown.len(), 1, "{path}");
        }
        // The verbatim drive form is local and still enforced.
        let (s, unknown) = parse_full(&format!("block {}\n", hex("\\\\?\\c:\\apps\\a.exe")));
        assert_eq!(s.blocked.len(), 1);
        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn parse_caps_keep_the_excess_verbatim() {
        // Profiles: exactly MAX_PROFILES load, the next line
        // is kept verbatim and mints nothing.
        let mut text = String::new();
        for i in 0..=MAX_PROFILES {
            text.push_str(&format!("profile {} empty\n", hex(&format!("p{i}"))));
        }
        let (s, unknown) = parse_full(&text);
        assert_eq!(s.profiles.len(), MAX_PROFILES);
        assert_eq!(unknown.len(), 1);
        // Rules: exactly MAX_RULES load.
        let mut text = String::new();
        for i in 0..=MAX_RULES {
            text.push_str(&format!("block {}\n", hex(&format!("c:\\a{i}.exe"))));
        }
        let (s, unknown) = parse_full(&text);
        assert_eq!(s.blocked.len(), MAX_RULES);
        assert_eq!(unknown.len(), 1);
        // Replacing an existing rule at the cap still loads.
        let (s, unknown) = parse_full(&format!("{}mode {} boost\n", text, hex("c:\\a0.exe")));
        assert_eq!(s.modes.len(), 1);
        assert_eq!(unknown.len(), 1);
        // Unknown lines themselves are capped.
        let text = "junk\n".repeat(MAX_UNKNOWN_LINES + 5);
        let (_, unknown) = parse_full(&text);
        assert_eq!(unknown.len(), MAX_UNKNOWN_LINES);
        // Path and profile-name lengths are exact bounds.
        let long_path = format!("c:\\{}.exe", "a".repeat(MAX_PATH_LEN));
        let (s, unknown) = parse_full(&format!("block {}\n", hex(&long_path)));
        assert!(s.blocked.is_empty());
        assert_eq!(unknown.len(), 1);
        let long_name = "n".repeat(MAX_PROFILE_NAME_LEN + 1);
        let (s, unknown) = parse_full(&format!("profile {} empty\n", hex(&long_name)));
        assert!(s.profiles.is_empty());
        assert_eq!(unknown.len(), 1);
        let name = "n".repeat(MAX_PROFILE_NAME_LEN);
        let (s, unknown) = parse_full(&format!("profile {} empty\n", hex(&name)));
        assert_eq!(s.profiles.len(), 1);
        assert!(unknown.is_empty());
    }

    // Deterministic mutation fuzz (Wave2 Lane F): the parsers
    // read files/network text an elevated process must never
    // crash on. A fixed-seed xorshift mutates a valid seed —
    // replace, insert, delete, truncate, duplicate a line —
    // and every result must parse without panicking and
    // reach a serialize fixed point. No new dependency, and
    // a failure reproduces from the seed alone.
    fn mutate(seed: &str, rng: &mut u64) -> String {
        fn next(rng: &mut u64) -> u64 {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            *rng
        }
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '9', ' ', '\t', '\n', ':', '-', '_', '.', '/', '\\', '"', '{', '}', '[',
            ']', ',', '=', '+', '\u{20ac}', '\u{0}', '\u{7f}',
        ];
        let mut chars: Vec<char> = seed.chars().collect();
        for _ in 0..1 + next(rng) % 6 {
            if chars.is_empty() {
                break;
            }
            let at = (next(rng) as usize) % chars.len();
            match next(rng) % 5 {
                0 => chars[at] = ALPHABET[(next(rng) as usize) % ALPHABET.len()],
                1 => chars.insert(at, ALPHABET[(next(rng) as usize) % ALPHABET.len()]),
                2 => {
                    chars.remove(at);
                }
                3 => chars.truncate(at),
                _ => {
                    // Duplicate the line holding `at`.
                    let start = chars[..at]
                        .iter()
                        .rposition(|c| *c == '\n')
                        .map_or(0, |i| i + 1);
                    let end = chars[at..]
                        .iter()
                        .position(|c| *c == '\n')
                        .map_or(chars.len(), |i| at + i + 1);
                    let line: Vec<char> = chars[start..end].to_vec();
                    for (k, c) in line.into_iter().enumerate() {
                        chars.insert(end + k, c);
                    }
                }
            }
        }
        chars.into_iter().collect()
    }

    #[test]
    fn mutated_config_never_panics_and_round_trips_to_a_fixed_point() {
        let mut s = State::default();
        s.modes.insert("c:\\a.exe".into(), Mode::Boost);
        s.modes.insert("c:\\b.exe".into(), Mode::Limit);
        s.limits.insert("c:\\b.exe".into(), 250);
        s.blocked.insert("c:\\z.exe".into(), ());
        s.settings.profile = "Gaming".into();
        let seed = format!("{}future key value\n", serialize(&s));
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..4000 {
            let text = mutate(&seed, &mut rng);
            let (state, unknown) = parse_full(&text);
            let once = serialize_with(&state, &unknown);
            let (state2, unknown2) = parse_full(&once);
            let twice = serialize_with(&state2, &unknown2);
            assert_eq!(once, twice, "iteration {i}, input {text:?}");
            // The recovery wrapper over the same bytes too.
            let _ =
                crate::core::config::recover(crate::core::config::Read::Bytes(text.into_bytes()));
        }
    }

    #[test]
    fn soak_generated_states_round_trip_exactly() {
        // Random sane states across every field: serialize
        // then parse must give the same state and no
        // unknown lines (the exact-shape contract).
        fn next(rng: &mut u64) -> u64 {
            let mut x = *rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *rng = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        let sorts = [
            SortKey::Name,
            SortKey::Down,
            SortKey::Up,
            SortKey::Session,
            SortKey::Total,
        ];
        for seed in 1..=6u64 {
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            for iter in 0..300 {
                let mut s = State::default();
                let st = &mut s.settings;
                st.tray = next(&mut rng).is_multiple_of(2);
                st.limit_kb = 10 + (next(&mut rng) % 99_991) as u32;
                st.focus = next(&mut rng).is_multiple_of(2);
                st.guard = next(&mut rng).is_multiple_of(2);
                st.zoom = 80 + (next(&mut rng) % 121) as u32;
                st.autoboost = next(&mut rng).is_multiple_of(2);
                st.budget_mb = (next(&mut rng) % 1_000_000) as u32;
                st.sort = sorts[(next(&mut rng) % 5) as usize];
                st.sort_desc = next(&mut rng).is_multiple_of(2);
                st.update_check = next(&mut rng).is_multiple_of(2);
                st.update_dismissed = if next(&mut rng).is_multiple_of(2) {
                    format!("0.{}.{}", next(&mut rng) % 20, next(&mut rng) % 20)
                } else {
                    String::new()
                };
                st.update_later = if next(&mut rng).is_multiple_of(2) {
                    format!("1.{}.0-beta.{}", next(&mut rng) % 20, next(&mut rng) % 9)
                } else {
                    String::new()
                };
                st.update_last_check = next(&mut rng) % 2_000_000_000;
                let n_apps = (next(&mut rng) % 12) as usize;
                for i in 0..n_apps {
                    let path = format!("c:\\apps\\app{i}.exe");
                    match next(&mut rng) % 4 {
                        0 => {
                            s.modes.insert(path, Mode::Boost);
                        }
                        1 => {
                            s.modes.insert(path.clone(), Mode::Limit);
                            s.limits.insert(path, 10 + (next(&mut rng) % 10_000) as u32);
                        }
                        2 => {
                            s.blocked.insert(path, ());
                        }
                        _ => {}
                    }
                }
                let n_sched = (next(&mut rng) % 4) as usize;
                for i in 0..n_sched {
                    // start == end is deliberately not a
                    // canonical schedule: parse keeps such a
                    // line verbatim instead of enforcing an
                    // empty window.
                    let start_min = (next(&mut rng) % 1440) as u16;
                    let mut end_min = (next(&mut rng) % 1441) as u16;
                    if end_min == start_min {
                        end_min = (end_min + 1) % 1441;
                    }
                    s.schedules.push(Schedule {
                        path: format!("c:\\apps\\sched{i}.exe"),
                        mode: if next(&mut rng).is_multiple_of(2) {
                            Mode::Boost
                        } else {
                            Mode::Limit
                        },
                        start_min,
                        end_min,
                        days: (next(&mut rng) % 128) as u8,
                        enabled: next(&mut rng).is_multiple_of(2),
                    });
                }
                s.schedules
                    .sort_by(|a, b| a.path.cmp(&b.path).then(a.start_min.cmp(&b.start_min)));
                let n_prof = (next(&mut rng) % 4) as usize;
                for i in 0..n_prof {
                    let mut p = Profile {
                        name: format!("Profile {i} ü"),
                        ..Profile::default()
                    };
                    if next(&mut rng).is_multiple_of(2) {
                        p.modes.push((format!("c:\\p{i}\\a.exe"), Mode::Boost));
                        p.blocked.push(format!("c:\\p{i}\\b.exe"));
                        p.limits.push((
                            format!("c:\\p{i}\\c.exe"),
                            10 + (next(&mut rng) % 5000) as u32,
                        ));
                    }
                    p.limit_kb = (next(&mut rng).is_multiple_of(2))
                        .then(|| 10 + (next(&mut rng) % 99_991) as u32);
                    p.focus = (next(&mut rng).is_multiple_of(2))
                        .then(|| next(&mut rng).is_multiple_of(2));
                    p.guard = (next(&mut rng).is_multiple_of(2))
                        .then(|| next(&mut rng).is_multiple_of(2));
                    p.autoboost = (next(&mut rng).is_multiple_of(2))
                        .then(|| next(&mut rng).is_multiple_of(2));
                    p.schedules = match next(&mut rng) % 3 {
                        0 => None,
                        1 => Some(Vec::new()),
                        _ => Some(vec![Schedule {
                            path: format!("c:\\p{i}\\s.exe"),
                            mode: Mode::Limit,
                            start_min: 60,
                            end_min: 120,
                            days: 0x1f,
                            enabled: true,
                        }]),
                    };
                    s.profiles.push(p);
                }
                if n_prof > 0 && next(&mut rng).is_multiple_of(2) {
                    s.settings.profile = s.profiles[0].name.clone();
                }
                let text = serialize(&s);
                let (back, unknown) = parse_full(&text);
                assert!(
                    unknown.is_empty(),
                    "seed {seed} iter {iter}: {unknown:?}\n{text}"
                );
                assert_eq!(back, s, "seed {seed} iter {iter}\n{text}");
                // Schedule activity is a pure function of the
                // minute grid: never panics, wrap windows
                // belong to their start day.
                for sc in &s.schedules {
                    for wd in 0..9u8 {
                        for minute in [0u16, 59, 720, 1439, 1440, u16::MAX] {
                            let _ = sc.active(wd, minute);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn soak_mutated_rich_config_fixed_point_more_seeds() {
        // The existing mutation soak, widened: a seed with
        // profiles, schedules and unknown lines, four more
        // RNG seeds, and the recovery verdict checked
        // against the parse it wraps.
        let mut s = State::default();
        s.modes.insert("c:\\a.exe".into(), Mode::Boost);
        s.limits.insert("c:\\b.exe".into(), 250);
        s.blocked.insert("c:\\z.exe".into(), ());
        s.settings.profile = "Gaming".into();
        s.profiles.push(Profile {
            name: "Gaming".into(),
            modes: vec![("c:\\a.exe".into(), Mode::Boost)],
            limit_kb: Some(500),
            schedules: Some(vec![Schedule {
                path: "c:\\a.exe".into(),
                mode: Mode::Limit,
                start_min: 1320,
                end_min: 360,
                days: 0x60,
                enabled: true,
            }]),
            ..Profile::default()
        });
        s.schedules.push(Schedule {
            path: "c:\\b.exe".into(),
            mode: Mode::Boost,
            start_min: 540,
            end_min: 1020,
            days: 0x1f,
            enabled: false,
        });
        let seed = format!("{}future key value\n", serialize(&s));
        for seed_no in 1..=4u64 {
            let mut rng = seed_no.wrapping_mul(0x1234_5678_9abc_def1) | 1;
            for i in 0..4_000 {
                let text = mutate(&seed, &mut rng);
                let (state, unknown) = parse_full(&text);
                let once = serialize_with(&state, &unknown);
                let (state2, unknown2) = parse_full(&once);
                assert_eq!(
                    serialize_with(&state2, &unknown2),
                    once,
                    "seed {seed_no} iteration {i}, input {text:?}"
                );
                let loaded = crate::core::config::recover(crate::core::config::Read::Bytes(
                    text.clone().into_bytes(),
                ));
                // Recovery never blocks a save on bytes it
                // could read, and a Partial count is the
                // unknown-line count.
                assert!(!loaded.save_blocked());
                if let crate::core::config::Loaded::Partial(_, n) = loaded {
                    assert_eq!(n, unknown.len(), "seed {seed_no} iteration {i}");
                    assert!(!loaded.needs_backup());
                }
            }
        }
    }
}
