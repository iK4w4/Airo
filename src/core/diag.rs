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
    /// Unix seconds when the report was built; 0 = clock unreadable.
    pub generated_unix: u64,
    pub version: String,
    pub os: String,
    pub elevated: bool,
    pub engine: String,
    pub traffic: String,
    /// Cumulative (events, real-time buffers) the measurement
    /// session dropped; None when the session cannot answer,
    /// so an unreadable counter never reads as a clean zero.
    pub traffic_dropped: Option<(u32, u32)>,
    /// Loss was still climbing recently: speeds may read low.
    pub traffic_dropped_recently: bool,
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
    /// Counted wire bytes today and this month, exact. The
    /// budget alone cannot say whether an alert fired early
    /// or the counting itself is wrong; these are the two
    /// numbers the budget bar and alert are figured from.
    pub today_bytes: u64,
    pub month_bytes: u64,
    pub profiles: usize,
    /// Name of the profile last applied; "" when none. The
    /// count alone cannot explain why the rules look as they
    /// do, and the name is the user's own label, not a path.
    pub active_profile: String,
    pub schedules: usize,
    /// Schedules driving a rule right now, as (app name,
    /// mode) — the same list the status bar names. A count
    /// cannot tell support which app a schedule is holding.
    pub schedules_firing: Vec<(String, Mode)>,
    /// Path of the app Focus is protecting right now; only
    /// its file name is printed, never the path.
    pub focus_protected: Option<String>,
    pub apps_listed: usize,
    pub conns_listed: usize,
    pub latency_alive: bool,
    pub latency_ms: f32,
    /// The rest of the Latency view's numbers. The current
    /// round-trip alone cannot say whether the line is loaded
    /// (idle vs added), unstable (jitter, loss) or slow at
    /// the router itself, which is the whole diagnosis.
    pub latency_idle_ms: f32,
    pub latency_extra_ms: f32,
    pub latency_jitter_ms: f32,
    pub latency_loss_pct: f32,
    pub latency_router_ms: Option<f32>,
    /// Fraction of the Limit rate the Latency Guard is
    /// currently allowing (1.0 = not squeezing).
    pub guard_mult: f32,
    pub tweaks_on: Vec<String>,
    pub tweaks_failed: Vec<String>,
    pub drift: Vec<String>,
    pub thread_restarts: u64,
    pub notes: Vec<String>,
}

impl Report {
    /// The machine-readable text. Stable key: value lines so a person or
    /// a tool can read it without parsing prose.
    pub fn to_text(&self) -> String {
        let mut o = String::new();
        o.push_str("Airo diagnostics\n");
        // A report with no time cannot be told from last week's.
        // UTC with the Z designator, so the instant is unambiguous
        // wherever it is read; an unreadable clock says so instead
        // of printing 1970 as if it were true.
        if self.generated_unix == 0 {
            o.push_str("generated: unknown (clock unreadable)\n");
        } else {
            let stamp = crate::core::fmt::utc_stamp(self.generated_unix).replacen(' ', "T", 1);
            o.push_str(&format!("generated: {stamp}Z\n"));
        }
        o.push_str(&format!("version: {}\n", one_line(&self.version)));
        o.push_str(&format!("os: {}\n", one_line(&self.os)));
        o.push_str(&format!("elevated: {}\n", self.elevated));
        o.push_str(&format!("engine: {}\n", one_line(&self.engine)));
        o.push_str(&format!(
            "traffic_measurement: {}\n",
            one_line(&self.traffic)
        ));
        // The banner warns when events drop under load and
        // speeds may read low; the exported report used to
        // omit it, so a copied report claimed clean numbers
        // the window itself was doubting. The two counters
        // count different things and stay separate.
        match self.traffic_dropped {
            Some((events, buffers)) => o.push_str(&format!(
                "traffic_events_dropped: events={events} buffers={buffers} (recently: {})\n",
                self.traffic_dropped_recently
            )),
            None => o.push_str("traffic_events_dropped: unknown (session not answering)\n"),
        }
        o.push_str(&format!("host_names: {}\n", one_line(&self.names)));
        o.push_str(&format!("folder_writable: {}\n", self.folder_writable));
        o.push_str(&format!(
            "rules: boost={} limit={} block={}\n",
            self.rules_boost, self.rules_limit, self.rules_block
        ));
        o.push_str(&format!(
            "focus: {}{}\n",
            self.focus,
            match (&self.focus, &self.focus_protected) {
                (true, Some(p)) => format!(" (protecting: {})", one_line(&short(p))),
                (true, None) => " (protecting: none right now)".into(),
                _ => String::new(),
            }
        ));
        // Guard on alone does not say whether it is squeezing
        // the Limit right now, or by how much.
        o.push_str(&format!(
            "latency_guard: {}{}\n",
            self.guard,
            if self.guard && self.guard_mult.is_finite() && self.guard_mult > 0.0 {
                format!(" (limit at {}%)", (self.guard_mult * 100.0).round() as i32)
            } else {
                String::new()
            }
        ));
        o.push_str(&format!("limit_kb: {}\n", self.limit_kb));
        o.push_str(&format!("auto_boost_foreground: {}\n", self.autoboost));
        o.push_str(&format!("budget_mb: {}\n", self.budget_mb));
        o.push_str(&format!(
            "usage_bytes: today={} this_month={}\n",
            self.today_bytes, self.month_bytes
        ));
        o.push_str(&format!(
            "profiles: {} (active: {})\n",
            self.profiles,
            if self.active_profile.is_empty() {
                "none".into()
            } else {
                one_line(&self.active_profile)
            }
        ));
        o.push_str(&format!(
            "schedules: {} (driving a rule now: {})\n",
            self.schedules,
            if self.schedules_firing.is_empty() {
                "none".into()
            } else {
                self.schedules_firing
                    .iter()
                    .map(|(n, m)| format!("{} {}", one_line(n), m.word()))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        o.push_str(&format!("apps_listed: {}\n", self.apps_listed));
        o.push_str(&format!("connections_listed: {}\n", self.conns_listed));
        // A dead probe has no current round-trip to print:
        // the stale zero read as a perfect line. Loss and
        // the router leg still answer, so they stay.
        let loss = if self.latency_loss_pct.is_finite() {
            self.latency_loss_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let router = match self.latency_router_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => format!("{} ms", ms.round() as i32),
            _ => "unknown".into(),
        };
        if self.latency_alive {
            let idle = if self.latency_idle_ms.is_finite() && self.latency_idle_ms > 0.0 {
                format!("{} ms", self.latency_idle_ms.round() as i32)
            } else {
                "unknown".into()
            };
            o.push_str(&format!(
                "latency: answering ({} ms; idle {}; added by load {} ms; jitter {} ms; loss {loss:.1}%; router {router})\n",
                clean_ms(self.latency_ms),
                idle,
                clean_ms(self.latency_extra_ms),
                clean_ms(self.latency_jitter_ms),
            ));
        } else {
            o.push_str(&format!(
                "latency: no replies (loss {loss:.1}%; router {router})\n"
            ));
        }
        o.push_str(&format!("thread_restarts: {}\n", self.thread_restarts));
        o.push_str(&format!(
            "tweaks_on: {}\n",
            if self.tweaks_on.is_empty() {
                "none".into()
            } else {
                self.tweaks_on
                    .iter()
                    .map(|t| one_line(t))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        o.push_str(&format!(
            "tweaks_failed: {}\n",
            if self.tweaks_failed.is_empty() {
                "none".into()
            } else {
                self.tweaks_failed
                    .iter()
                    .map(|t| one_line(t))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        if self.drift.is_empty() {
            o.push_str("drift: none\n");
        } else {
            for d in &self.drift {
                o.push_str(&format!("drift: {}\n", one_line(d)));
            }
        }
        for n in &self.notes {
            o.push_str(&format!("note: {}\n", one_line(n)));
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
/// and `want_caps` the desired caps exactly as built for the
/// engine (manual Limit rates with Focus shares laid over the
/// rest): comparing against the manual rules alone reports
/// phantom drift whenever a schedule fires or Focus caps
/// anyone, which is precisely when everything works as
/// configured. The amounts are compared too, not just the
/// presence of a cap: a session still capping at yesterday's
/// rate is drift even though the app is capped.
pub fn drift(
    modes: &HashMap<String, Mode>,
    blocked: &[String],
    want_caps: &[(String, u64)],
    live: &Policy,
    engine_running: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    if !engine_running {
        // Nothing to compare: the engine is off and the rows say so.
        return out;
    }
    let mut want_boost: Vec<String> = modes
        .iter()
        .filter(|(_, m)| **m == Mode::Boost)
        .map(|(p, _)| p.clone())
        .collect();
    want_boost.sort();
    let mut want_cap: Vec<String> = modes
        .iter()
        .filter(|(_, m)| **m == Mode::Limit)
        .map(|(p, _)| p.clone())
        .collect();
    // A zero share is never handed over as a cap.
    want_cap.extend(
        want_caps
            .iter()
            .filter(|(_, c)| *c > 0)
            .map(|(p, _)| p.clone()),
    );
    want_cap.sort();
    want_cap.dedup();
    let mut want_block: Vec<String> = blocked.to_vec();
    want_block.sort();
    want_block.dedup();

    let mut live_boost = live.boosted.clone();
    live_boost.sort();
    live_boost.dedup();
    // Membership by set, not scan: with thousands of rules
    // the contains() walks made drift quadratic in rules.
    let want_boost_set: std::collections::HashSet<&str> =
        want_boost.iter().map(|p| p.as_str()).collect();
    let live_boost_set: std::collections::HashSet<&str> =
        live_boost.iter().map(|p| p.as_str()).collect();
    let want_cap_set: std::collections::HashSet<&str> =
        want_cap.iter().map(|p| p.as_str()).collect();
    let want_block_set: std::collections::HashSet<&str> =
        want_block.iter().map(|p| p.as_str()).collect();
    for p in want_boost
        .iter()
        .filter(|p| !live_boost_set.contains(p.as_str()))
    {
        out.push(format!(
            "Boost is set for {} but the engine is not boosting it",
            short(p)
        ));
    }
    for p in live_boost
        .iter()
        .filter(|p| !want_boost_set.contains(p.as_str()))
    {
        out.push(format!(
            "the engine is boosting {} which has no Boost rule",
            short(p)
        ));
    }

    let mut live_caps: Vec<String> = live.caps.iter().map(|(p, _)| p.clone()).collect();
    live_caps.sort();
    live_caps.dedup();
    let live_cap_set: std::collections::HashSet<&str> =
        live_caps.iter().map(|p| p.as_str()).collect();
    for p in want_cap
        .iter()
        .filter(|p| !live_cap_set.contains(p.as_str()))
    {
        out.push(format!(
            "Limit is set for {} but the engine is not capping it",
            short(p)
        ));
    }
    for p in live_caps
        .iter()
        .filter(|p| !want_cap_set.contains(p.as_str()))
    {
        // A cap on a boosted app is not drift: boost wins.
        if !live_boost_set.contains(p.as_str()) {
            out.push(format!(
                "the engine is capping {} which has no Limit rule",
                short(p)
            ));
        }
    }
    // The amount, not just the presence: a stale session
    // capping at the old rate after the Limit (or the Focus
    // share) moved used to read as no drift at all. Exact
    // bytes per second, so a Focus share is never rounded into
    // a rate it is not. A missing cap already reported above
    // does not also report an amount.
    let mut want_amounts: Vec<&(String, u64)> = want_caps.iter().filter(|(_, c)| *c > 0).collect();
    want_amounts.sort();
    want_amounts.dedup();
    let mut live_amounts_by_path: HashMap<&str, Vec<u64>> = HashMap::new();
    for (x, c) in &live.caps {
        live_amounts_by_path.entry(x.as_str()).or_default().push(*c);
    }
    for (p, want) in want_amounts {
        let live_amounts: Vec<u64> = live_amounts_by_path
            .get(p.as_str())
            .cloned()
            .unwrap_or_default();
        if !live_amounts.is_empty() && live_amounts.iter().any(|c| c != want) {
            let mut shown = live_amounts.clone();
            shown.sort_unstable();
            shown.dedup();
            out.push(format!(
                "Limit for {} is {} B/s but the engine is capping it at {} B/s",
                short(p),
                want,
                shown
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
    }

    let mut live_block = live.blocked.clone();
    live_block.sort();
    live_block.dedup();
    let live_block_set: std::collections::HashSet<&str> =
        live_block.iter().map(|p| p.as_str()).collect();
    for p in want_block
        .iter()
        .filter(|p| !live_block_set.contains(p.as_str()))
    {
        out.push(format!(
            "Block is set for {} but the engine is not dropping it",
            short(p)
        ));
    }
    // The reverse direction matters most for Block: a stale
    // session still dropping an app whose rule was removed
    // leaves it cut off while every row says allowed, and a
    // one-sided check reported that as no drift at all.
    for p in live_block
        .iter()
        .filter(|p| !want_block_set.contains(p.as_str()))
    {
        out.push(format!(
            "the engine is dropping {} which has no Block rule",
            short(p)
        ));
    }
    out
}

/// A measured millisecond value for the report: whole ms,
/// never negative, and a non-finite reading reads as 0
/// rather than printing NaN into a support report.
fn clean_ms(ms: f32) -> i32 {
    if ms.is_finite() && ms > 0.0 {
        ms.round() as i32
    } else {
        0
    }
}

/// One report field, one line (the log writer in
/// sys::persist holds its lines to the same rule). Error text
/// from the OS and app names in drift lines are not ours to
/// trust with the format:
/// a raw newline inside a value would forge extra key lines
/// (a fake "drift: none" under a real note) and break every
/// reader that parses key: value. Control characters and the
/// Unicode line separators collapse to single spaces; ordinary
/// text passes through untouched.
pub(crate) fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

/// The host-names line for the report, from the name session's
/// real state. The session can fail to start (no admin rights,
/// session limit reached), fail to enable its provider, fail
/// to open its consumer, or have the consumer end unasked —
/// every one of those used to read "running" in the report
/// while connections kept bare addresses, which is exactly
/// the fake success the report exists to prevent. A recorded
/// failure wins over a later stop: the reason it is off is
/// the useful half. "starting" is honest only before the
/// consumer is actually draining events.
/// `dropped` is the name session's cumulative (events,
/// real-time buffers) loss, queried live; None when the
/// session cannot answer. A running session that dropped
/// lookups must not read as clean: the missing names are
/// exactly those drops, and "running" alone sends support
/// hunting everywhere else. The two counters count
/// different things and stay separate, as traffic's do.
pub fn names_line(
    running: bool,
    stopped: bool,
    failure: Option<(&str, u32)>,
    dropped: Option<(u32, u32)>,
) -> String {
    if let Some((step, code)) = failure {
        format!("off: {step} failed (code {code})")
    } else if stopped {
        "stopped".into()
    } else if running {
        match dropped {
            Some((0, 0)) => "running".into(),
            Some((events, buffers)) => {
                format!("running (dropped events={events} buffers={buffers})")
            }
            None => "running (dropped unknown: session not answering)".into(),
        }
    } else {
        "starting".into()
    }
}

/// The report as clipboard text units: CF_UNICODETEXT lines
/// end CRLF, and the block is NUL-terminated. The report's own
/// lines end LF, which pastes as one run-on line into editors
/// that only break on CRLF; an existing CRLF is kept as one,
/// never doubled.
pub fn clipboard_units(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len() + 1);
    let mut prev_cr = false;
    for c in text.chars() {
        if c == '\n' && !prev_cr {
            out.push('\r' as u16);
        }
        let mut buf = [0u16; 2];
        out.extend_from_slice(c.encode_utf16(&mut buf));
        prev_cr = c == '\r';
    }
    out.push(0);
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
        assert!(drift(
            &modes_with(),
            &blocked_with(),
            &[],
            &matching_policy(),
            true
        )
        .is_empty());
    }

    #[test]
    fn no_drift_when_engine_is_off() {
        // The rows already say "paused"; there is nothing to
        // report as drift while the engine is not running.
        assert!(drift(
            &modes_with(),
            &blocked_with(),
            &[],
            &Policy::default(),
            false
        )
        .is_empty());
    }

    #[test]
    fn missing_boost_is_reported() {
        let mut p = matching_policy();
        p.boosted.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(
            d.iter()
                .any(|x| x.contains("game.exe") && x.contains("not boosting")),
            "{d:?}"
        );
    }

    #[test]
    fn missing_limit_is_reported() {
        let mut p = matching_policy();
        p.caps.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(
            d.iter()
                .any(|x| x.contains("steam.exe") && x.contains("not capping")),
            "{d:?}"
        );
    }

    #[test]
    fn missing_block_is_reported() {
        let mut p = matching_policy();
        p.blocked.clear();
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert!(
            d.iter()
                .any(|x| x.contains("ads.exe") && x.contains("not dropping")),
            "{d:?}"
        );
    }

    #[test]
    fn an_unruled_live_block_is_reported() {
        // A stale session still dropping an app whose Block rule
        // was removed: the worst drift there is, and the one
        // direction the check used to miss.
        let mut p = matching_policy();
        p.blocked.push("c:\\browser.exe".into());
        let d = drift(&modes_with(), &blocked_with(), &[], &p, true);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(
            d[0].contains("browser.exe") && d[0].contains("no Block rule"),
            "{d:?}"
        );
        // Duplicates in the live list still report once.
        p.blocked.push("c:\\browser.exe".into());
        assert_eq!(
            drift(&modes_with(), &blocked_with(), &[], &p, true).len(),
            1
        );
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
        assert!(
            d.iter()
                .any(|x| x.contains("browser.exe") && x.contains("no Limit rule")),
            "{d:?}"
        );
        // A cap on a boosted app is not drift: boost wins.
        let mut p2 = matching_policy();
        p2.caps.push(("c:\\game.exe".into(), 40_000));
        assert!(drift(&modes_with(), &blocked_with(), &[], &p2, true).is_empty());
    }

    #[test]
    fn a_stale_cap_amount_is_drift() {
        // The Limit moved to 100,000 B/s; the stale session
        // still caps at 500,000. Presence alone read as fine.
        let want = vec![("c:\\steam.exe".to_string(), 100_000u64)];
        let mut p = matching_policy();
        p.caps = vec![("c:\\steam.exe".into(), 500_000)];
        let d = drift(&modes_with(), &blocked_with(), &want, &p, true);
        assert_eq!(
            d,
            vec!["Limit for steam.exe is 100000 B/s but the engine is capping it at 500000 B/s"],
            "{d:?}"
        );
        // The exact amount is no drift, duplicates included.
        p.caps = vec![
            ("c:\\steam.exe".into(), 100_000),
            ("c:\\steam.exe".into(), 100_000),
        ];
        assert!(drift(&modes_with(), &blocked_with(), &want, &p, true).is_empty());
        // One right and one wrong amount is still drift, and
        // both live amounts are named.
        p.caps = vec![
            ("c:\\steam.exe".into(), 100_000),
            ("c:\\steam.exe".into(), 250_000),
        ];
        let d = drift(&modes_with(), &blocked_with(), &want, &p, true);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].contains("100000 and 250000 B/s"), "{d:?}");
        // A Focus share amount is checked the same way.
        let want = vec![
            ("c:\\steam.exe".to_string(), 100_000u64),
            ("c:\\browser.exe".to_string(), 40_000u64),
        ];
        p.caps = vec![
            ("c:\\steam.exe".into(), 100_000),
            ("c:\\browser.exe".into(), 41_234),
        ];
        let d = drift(&modes_with(), &blocked_with(), &want, &p, true);
        assert_eq!(
            d,
            vec!["Limit for browser.exe is 40000 B/s but the engine is capping it at 41234 B/s"],
            "{d:?}"
        );
        // A missing cap reports missing once, not an amount too.
        p.caps.clear();
        let d = drift(&modes_with(), &blocked_with(), &want, &p, true);
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d.iter().all(|x| x.contains("not capping")), "{d:?}");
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
    fn report_is_stamped_with_when_it_was_made() {
        let r = Report {
            generated_unix: 1_796_683_045,
            ..Default::default()
        };
        assert!(r.to_text().contains("generated: 2026-12-07T22:37:25Z\n"));
        // No clock, no invented date.
        let r = Report::default();
        assert!(r
            .to_text()
            .contains("generated: unknown (clock unreadable)\n"));
        assert!(!r.to_text().contains("1970"));
    }

    #[test]
    fn report_says_when_measurement_dropped_events() {
        // The banner warns speeds may read low; the report
        // must carry the same doubt, with both counters.
        let r = Report {
            traffic_dropped: Some((1_234, 5)),
            traffic_dropped_recently: true,
            ..Default::default()
        };
        assert!(
            r.to_text()
                .contains("traffic_events_dropped: events=1234 buffers=5 (recently: true)\n"),
            "{}",
            r.to_text()
        );
        // An old, settled loss is not recent.
        let r = Report {
            traffic_dropped: Some((7, 0)),
            ..Default::default()
        };
        assert!(
            r.to_text()
                .contains("traffic_events_dropped: events=7 buffers=0 (recently: false)\n"),
            "{}",
            r.to_text()
        );
        // No answer from the session is unknown, never zero.
        let r = Report::default();
        assert!(
            r.to_text()
                .contains("traffic_events_dropped: unknown (session not answering)\n"),
            "{}",
            r.to_text()
        );
        assert!(!r.to_text().contains("events=0"), "{}", r.to_text());
    }

    #[test]
    fn host_names_report_their_real_state() {
        assert_eq!(names_line(false, false, None, None), "starting");
        assert_eq!(names_line(true, false, None, Some((0, 0))), "running");
        assert_eq!(names_line(true, true, None, None), "stopped");
        // Every failure step names itself and its code, and a
        // failure is never papered over by a later stop.
        assert_eq!(
            names_line(false, false, Some(("session start", 5)), None),
            "off: session start failed (code 5)"
        );
        assert_eq!(
            names_line(false, true, Some(("provider enable", 87)), None),
            "off: provider enable failed (code 87)"
        );
        assert_eq!(
            names_line(true, true, Some(("consumer", 1223)), None),
            "off: consumer failed (code 1223)"
        );
        // A running session that dropped lookups says so,
        // counters separate; an unanswering session reads
        // unknown, never a clean zero.
        assert_eq!(
            names_line(true, false, None, Some((17, 2))),
            "running (dropped events=17 buffers=2)"
        );
        assert_eq!(
            names_line(true, false, None, Some((0, 1))),
            "running (dropped events=0 buffers=1)"
        );
        assert_eq!(
            names_line(true, false, None, None),
            "running (dropped unknown: session not answering)"
        );
    }

    #[test]
    fn report_names_what_is_driving_the_rules() {
        // Counts alone cannot explain the rules: the active
        // profile, the schedules holding an app right now and
        // the app Focus protects are named; paths are not.
        let r = Report {
            profiles: 3,
            active_profile: "Gaming".into(),
            schedules: 2,
            schedules_firing: vec![
                ("steam.exe".into(), Mode::Limit),
                ("browser.exe".into(), Mode::Boost),
            ],
            focus: true,
            focus_protected: Some("c:\\games\\game.exe".into()),
            ..Default::default()
        };
        let t = r.to_text();
        assert!(t.contains("profiles: 3 (active: Gaming)\n"), "{t}");
        assert!(
            t.contains("schedules: 2 (driving a rule now: steam.exe limit, browser.exe boost)\n"),
            "{t}"
        );
        assert!(t.contains("focus: true (protecting: game.exe)\n"), "{t}");
        assert!(!t.contains("c:\\games"), "{t}");
        // Nothing driving anything reads as none, not blank.
        let t = Report {
            focus: true,
            ..Default::default()
        }
        .to_text();
        assert!(t.contains("profiles: 0 (active: none)\n"), "{t}");
        assert!(
            t.contains("schedules: 0 (driving a rule now: none)\n"),
            "{t}"
        );
        assert!(
            t.contains("focus: true (protecting: none right now)\n"),
            "{t}"
        );
        assert!(Report::default().to_text().contains("focus: false\n"));
    }

    #[test]
    fn report_carries_the_whole_latency_picture() {
        // Now alone cannot separate a loaded line from a
        // slow one; idle/added/jitter/loss/router can, and
        // the guard line says how hard it is squeezing.
        let r = Report {
            latency_alive: true,
            latency_ms: 42.4,
            latency_idle_ms: 30.0,
            latency_extra_ms: 12.0,
            latency_jitter_ms: 3.0,
            latency_loss_pct: 2.5,
            latency_router_ms: Some(1.0),
            guard: true,
            guard_mult: 0.75,
            ..Default::default()
        };
        let t = r.to_text();
        assert!(
            t.contains(
                "latency: answering (42 ms; idle 30 ms; added by load 12 ms; jitter 3 ms; loss 2.5%; router 1 ms)\n"
            ),
            "{t}"
        );
        assert!(t.contains("latency_guard: true (limit at 75%)\n"), "{t}");
        // No replies: no stale round-trip printed as truth,
        // loss and the unknown router leg still named.
        let t = Report {
            latency_loss_pct: 100.0,
            ..Default::default()
        }
        .to_text();
        assert!(
            t.contains("latency: no replies (loss 100.0%; router unknown)\n"),
            "{t}"
        );
        assert!(t.contains("latency_guard: false\n"), "{t}");
        // Unknown idle and junk readings never print NaN.
        let t = Report {
            latency_alive: true,
            latency_ms: f32::NAN,
            latency_loss_pct: f32::INFINITY,
            ..Default::default()
        }
        .to_text();
        assert!(
            t.contains("latency: answering (0 ms; idle unknown; added by load 0 ms; jitter 0 ms; loss 0.0%; router unknown)\n"),
            "{t}"
        );
    }

    #[test]
    fn report_carries_the_counted_usage_behind_the_budget() {
        // The budget alone cannot tell an early alert from
        // wrong counting; the exact counted bytes can, and
        // they print whether or not a budget is set.
        let r = Report {
            budget_mb: 10_000,
            today_bytes: 123_456_789,
            month_bytes: 9_876_543_210,
            ..Default::default()
        };
        assert!(
            r.to_text()
                .contains("usage_bytes: today=123456789 this_month=9876543210\n"),
            "{}",
            r.to_text()
        );
        let t = Report::default().to_text();
        assert!(t.contains("budget_mb: 0\n"), "{t}");
        assert!(t.contains("usage_bytes: today=0 this_month=0\n"), "{t}");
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
    #[test]
    fn clipboard_copy_breaks_lines_the_windows_way() {
        // LF becomes CRLF, CRLF stays single, the block ends
        // with one NUL, and non-ASCII survives as UTF-16.
        assert_eq!(
            clipboard_units("a\nb\r\nc"),
            vec![b'a' as u16, 13, 10, b'b' as u16, 13, 10, b'c' as u16, 0]
        );
        assert_eq!(clipboard_units(""), vec![0]);
        assert_eq!(clipboard_units("\n"), vec![13, 10, 0]);
        assert_eq!(
            clipboard_units("café\n"),
            vec![b'c' as u16, b'a' as u16, b'f' as u16, 0xE9, 13, 10, 0]
        );
    }

    #[test]
    fn report_fields_cannot_forge_extra_lines() {
        // OS error text carries CRLF; an app name or note with a
        // newline must not mint a fake key line under itself.
        let r = Report {
            engine: "unavailable: driver said no\r\ndrift: none".into(),
            notes: vec!["first\nsecond\u{2028}third\t!".into()],
            drift: vec!["Boost is set for a\rb.exe".into()],
            tweaks_failed: vec!["Game DVR (denied\n)".into()],
            ..Default::default()
        };
        let t = r.to_text();
        assert!(
            t.contains("engine: unavailable: driver said no drift: none\n"),
            "{t}"
        );
        assert!(t.contains("note: first second third !\n"), "{t}");
        assert!(t.contains("drift: Boost is set for a b.exe\n"), "{t}");
        assert!(t.contains("tweaks_failed: Game DVR (denied )\n"), "{t}");
        // No line in the whole report is a forged bare key.
        assert_eq!(t.matches("\ndrift: none").count(), 0, "{t}");
        // Ordinary text is byte-identical.
        assert_eq!(
            one_line("Windows 11 (build 26100)"),
            "Windows 11 (build 26100)"
        );
        assert_eq!(one_line(""), "");
        assert_eq!(one_line("\r\n"), "");
    }

    #[test]
    fn drift_stays_exact_with_thousands_of_rules() {
        // Membership is by set: 5000 matching rules report
        // nothing, and removing every other live cap reports
        // exactly the missing half.
        let mut modes = HashMap::new();
        let mut caps = Vec::new();
        for i in 0..5_000 {
            let path = format!("c:\\a{i}.exe");
            modes.insert(path.clone(), Mode::Limit);
            caps.push((path, 100_000u64));
        }
        let want: Vec<(String, u64)> = caps.clone();
        let live = Policy {
            caps: caps.clone(),
            boosted: Vec::new(),
            blocked: Vec::new(),
            any: true,
        };
        assert!(drift(&modes, &[], &want, &live, true).is_empty());
        let live = Policy {
            caps: caps.into_iter().step_by(2).collect(),
            boosted: Vec::new(),
            blocked: Vec::new(),
            any: true,
        };
        assert_eq!(drift(&modes, &[], &want, &live, true).len(), 2_500);
    }
}
