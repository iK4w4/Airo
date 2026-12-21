//! Diagnostics and self-check: a plain-text report of exactly
//! what Airo thinks is true, and a drift check between the rules
//! the user set and the policy the engine is actually running.
//!
//! No secrets go in here: paths, counts, states. Nothing is sent
//! anywhere — the report is copied to the clipboard or saved
//! beside the exe by the user.

use std::collections::HashMap;

use crate::core::settings::Mode;
use crate::model::Policy;

/// One line of "what is true right now".
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub version: String,
    pub os: String,
    pub elevated: bool,
    pub engine: String,
    pub traffic: String,
    pub names: String,
    pub folder_writable: bool,
    pub rules_boost: usize,
    pub rules_limit: usize,
    pub rules_block: usize,
    pub focus: bool,
    pub guard: bool,
    pub limit_kb: u32,
    pub autoboost: bool,
    pub budget_mb: u32,
    pub profiles: usize,
    pub schedules: usize,
    pub schedule_active: usize,
    pub apps_listed: usize,
    pub conns_listed: usize,
    pub latency_alive: bool,
    pub latency_ms: f32,
    pub tweaks_on: Vec<String>,
    pub tweaks_failed: Vec<String>,
    pub drift: Vec<String>,
    pub thread_restarts: u64,
    pub notes: Vec<String>,
}

impl Report {
    /// The AI-ready text. Stable key: value lines so a person or
    /// a tool can read it without parsing prose.
    pub fn to_text(&self) -> String {
        let mut o = String::new();
        o.push_str("Airo diagnostics\n");
        o.push_str(&format!("version: {}\n", self.version));
        o.push_str(&format!("os: {}\n", self.os));
        o.push_str(&format!("elevated: {}\n", self.elevated));
        o.push_str(&format!("engine: {}\n", self.engine));
        o.push_str(&format!("traffic_measurement: {}\n", self.traffic));
        o.push_str(&format!("host_names: {}\n", self.names));
        o.push_str(&format!("folder_writable: {}\n", self.folder_writable));
        o.push_str(&format!("rules: boost={} limit={} block={}\n", self.rules_boost, self.rules_limit, self.rules_block));
        o.push_str(&format!("focus: {}\n", self.focus));
        o.push_str(&format!("latency_guard: {}\n", self.guard));
        o.push_str(&format!("limit_kb: {}\n", self.limit_kb));
        o.push_str(&format!("auto_boost_foreground: {}\n", self.autoboost));
        o.push_str(&format!("budget_mb: {}\n", self.budget_mb));
        o.push_str(&format!("profiles: {}\n", self.profiles));
        o.push_str(&format!("schedules: {} (active now: {})\n", self.schedules, self.schedule_active));
        o.push_str(&format!("apps_listed: {}\n", self.apps_listed));
        o.push_str(&format!("connections_listed: {}\n", self.conns_listed));
        o.push_str(&format!(
            "latency: {} ({} ms)\n",
            if self.latency_alive { "answering" } else { "no replies" },
            self.latency_ms.round() as i32
        ));
        o.push_str(&format!("thread_restarts: {}\n", self.thread_restarts));
        o.push_str(&format!("tweaks_on: {}\n", if self.tweaks_on.is_empty() { "none".into() } else { self.tweaks_on.join(", ") }));
        o.push_str(&format!(
            "tweaks_failed: {}\n",
            if self.tweaks_failed.is_empty() { "none".into() } else { self.tweaks_failed.join(", ") }
        ));
        if self.drift.is_empty() {
            o.push_str("drift: none\n");
        } else {
            for d in &self.drift {
                o.push_str(&format!("drift: {d}\n"));
            }
        }
        for n in &self.notes {
            o.push_str(&format!("note: {n}\n"));
        }
        o
    }
}

/// Compare the effective rules with the policy the engine has
/// been handed. Returns one human sentence per mismatch. An
/// empty vector means the engine is doing exactly what the UI
/// says.
///
/// `modes` must be the EFFECTIVE modes (manual rules with any
/// firing schedule and the auto-boost overlay laid over them),
/// and `focus_caps` the Focus shares: comparing against the
/// manual rules alone reports phantom drift whenever a schedule
/// fires or Focus caps anyone, which is precisely when
/// everything works as configured.
pub fn drift(
    modes: &HashMap<String, Mode>,
    blocked: &[String],
    focus_caps: &[(String, u64)],
    live: &Policy,
    engine_running: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    if !engine_running {
        // Nothing to compare: the engine is off and the rows say so.
        return out;
    }
    let mut want_boost: Vec<String> = modes.iter().filter(|(_, m)| **m == Mode::Boost).map(|(p, _)| p.clone()).collect();
    want_boost.sort();
    let mut want_cap: Vec<String> = modes.iter().filter(|(_, m)| **m == Mode::Limit).map(|(p, _)| p.clone()).collect();
    // A zero Focus share is never handed over as a cap.
    want_cap.extend(focus_caps.iter().filter(|(_, c)| *c > 0).map(|(p, _)| p.clone()));
    want_cap.sort();
    want_cap.dedup();
    let mut want_block: Vec<String> = blocked.to_vec();
    want_block.sort();
    want_block.dedup();

    let mut live_boost = live.boosted.clone();
    live_boost.sort();
    live_boost.dedup();
    for p in want_boost.iter().filter(|p| !live_boost.contains(p)) {
        out.push(format!("Boost is set for {} but the engine is not boosting it", short(p)));
    }
    for p in live_boost.iter().filter(|p| !want_boost.contains(p)) {
        out.push(format!("the engine is boosting {} which has no Boost rule", short(p)));
    }

    let mut live_caps: Vec<String> = live.caps.iter().map(|(p, _)| p.clone()).collect();
    live_caps.sort();
    live_caps.dedup();
    for p in want_cap.iter().filter(|p| !live_caps.contains(p)) {
        out.push(format!("Limit is set for {} but the engine is not capping it", short(p)));
    }
    for p in live_caps.iter().filter(|p| !want_cap.contains(p)) {
        // A cap on a boosted app is not drift: boost wins.
        if !live_boost.contains(p) {
            out.push(format!("the engine is capping {} which has no Limit rule", short(p)));
        }
    }

    let mut live_block = live.blocked.clone();
    live_block.sort();
    live_block.dedup();
    for p in want_block.iter().filter(|p| !live_block.contains(p)) {
        out.push(format!("Block is set for {} but the engine is not dropping it", short(p)));
    }
    out
}

fn short(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modes_with() -> HashMap<String, Mode> {
        let mut m = HashMap::new();
        m.insert("c:\\game.exe".into(), Mode::Boost);
        m.insert("c:\\steam.exe".into(), Mode::Limit);
        m
    }

    fn blocked_with() -> Vec<String> {
        vec!["c:\\ads.exe".into()]
    }

    fn matching_policy() -> Policy {
        Policy {
            caps: vec![("c:\\steam.exe".into(), 100_000)],
            boosted: vec!["c:\\game.exe".into()],
            blocked: vec!["c:\\ads.exe".into()],
            any: true,
        }
    }

    #[test]
    fn no_drift_when_policy_matches_rules() {
        assert!(drift(&modes_with(), &blocked_with(), &[], &matching_policy(), true).is_empty());
    }

    #[test]
    fn no_drift_when_engine_is_off() {
        // The rows already say "paused"; there is nothing to
        // report as drift while the engine is not running.
        assert!(drift(&modes_with(), &blocked_with(), &[], &Policy::default(), false).is_empty());
    }

    #[test]
    fn missing_boost_is_reported() {
        let mut p = matching_policy();
        p.boosted.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(d.iter().any(|x| x.contains("game.exe") && x.contains("not boosting")), "{d:?}");
    }

    #[test]
    fn missing_limit_is_reported() {
        let mut p = matching_policy();
        p.caps.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(d.iter().any(|x| x.contains("steam.exe") && x.contains("not capping")), "{d:?}");
    }

    #[test]
    fn missing_block_is_reported() {
        let mut p = matching_policy();
        p.blocked.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(d.iter().any(|x| x.contains("ads.exe") && x.contains("not dropping")), "{d:?}");
    }

    #[test]
    fn a_focus_share_is_not_drift() {
        // The share is expected: no drift line for it.
        let mut p = matching_policy();
        p.caps.push(("c:\\browser.exe".into(), 40_000));
        let shares = vec![("c:\\browser.exe".to_string(), 40_000u64)];
        assert!(drift(&modes_with(), &blocked_with(), &shares, &p, true).is_empty());
        // The same cap with no share behind it IS drift.
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(d.iter().any(|x| x.contains("browser.exe") && x.contains("no Limit rule")), "{d:?}");
        // A cap on a boosted app is not drift: boost wins.
        let mut p2 = matching_policy();
        p2.caps.push(("c:\\game.exe".into(), 40_000));
        assert!(drift(&modes_with(), &blocked_with(), &[], &p2, true).is_empty());
    }

    #[test]
    fn a_firing_schedule_is_not_drift() {
        // Effective modes carry the schedule's Limit over no
        // manual rule; the policy caps it. That is the schedule
        // working, not drift.
        let mut modes = modes_with();
        modes.insert("c:\\browser.exe".into(), Mode::Limit);
        let mut p = matching_policy();
        p.caps.push(("c:\\browser.exe".into(), 100_000));
        assert!(drift(&modes, &blocked_with(), &[], &p, true).is_empty());
    }

    #[test]
    fn report_is_key_value_lines() {
        let r = Report {
            version: "0.3.0".into(),
            engine: "running".into(),
            traffic: "running".into(),
            names: "running".into(),
            rules_boost: 1,
            rules_limit: 2,
            rules_block: 3,
            ..Default::default()
        };
        let t = r.to_text();
        assert!(t.starts_with("Airo diagnostics\n"));
        assert!(t.contains("version: 0.3.0\n"));
        assert!(t.contains("rules: boost=1 limit=2 block=3\n"));
        assert!(t.contains("drift: none\n"));
        assert!(t.contains("tweaks_on: none\n"));
    }

    #[test]
    fn report_lists_drift_and_notes() {
        let r = Report {
            drift: vec!["Boost is set for a.exe but the engine is not boosting it".into()],
            notes: vec!["rate engine unavailable".into()],
            ..Default::default()
        };
        let t = r.to_text();
        assert!(t.contains("drift: Boost is set for a.exe"));
        assert!(t.contains("note: rate engine unavailable"));
    }
}
