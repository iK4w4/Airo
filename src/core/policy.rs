//! The engine policy, built from the saved rules plus Focus
//! shares. Pure: the sampler calls it every tick and compares the
//! result with the running policy, so it must be canonical.

use std::collections::HashMap;

use crate::core::settings::Mode;
use crate::model::Policy;

/// Build the engine policy from the *effective* modes (manual
/// rules with any firing schedule laid over them).
pub fn build_modes(
    modes: &HashMap<String, Mode>,
    state: &crate::core::settings::State,
    extra_caps: &[(String, u64)],
    blocked: &[String],
) -> Policy {
    let shared = state.settings.limit_kb as u64 * 1000;
    let mut caps: Vec<(String, u64)> = modes
        .iter()
        .filter(|(_, m)| **m == Mode::Limit)
        .map(|(p, _)| {
            let cap = state.limits.get(p).map(|kb| *kb as u64 * 1000).unwrap_or(shared);
            (p.clone(), cap)
        })
        .collect();
    for (p, c) in extra_caps {
        // A zero share would mean "no cap" to the engine, so it is
        // never handed over as one; a manual Limit wins over a
        // Focus share for the same app.
        if *c > 0 && !caps.iter().any(|(x, _)| x == p) {
            caps.push((p.clone(), *c));
        }
    }
    let mut boosted: Vec<String> = modes.iter().filter(|(_, m)| **m == Mode::Boost).map(|(p, _)| p.clone()).collect();
    let mut blocked = blocked.to_vec();
    // Canonical order: the rules come out of hash maps, whose
    // iteration order differs between calls.
    caps.sort();
    boosted.sort();
    boosted.dedup();
    blocked.sort();
    blocked.dedup();
    // Only rate work needs the packet driver. Blocks alone are
    // enforced by the firewall, so they no longer pull every
    // packet on the machine through user space.
    let any = !caps.is_empty() || !boosted.is_empty();
    Policy { caps, boosted, blocked, any }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::settings::State;

    fn build(st: &State, extra_caps: &[(String, u64)], blocked: &[String]) -> Policy {
        build_modes(&st.modes, st, extra_caps, blocked)
    }

    #[test]
    fn canonical_whatever_the_map_order() {
        let mut st = State::default();
        for i in 0..20 {
            st.modes.insert(format!("c:\\app{i}.exe"), if i % 2 == 0 { Mode::Boost } else { Mode::Limit });
        }
        let a = build(&st, &[], &[]);
        let st2 = st.clone();
        let b = build(&st2, &[], &[]);
        assert_eq!(a.caps, b.caps);
        assert_eq!(a.boosted, b.boosted);
        let mut sorted = a.boosted.clone();
        sorted.sort();
        assert_eq!(a.boosted, sorted);
    }

    #[test]
    fn manual_limit_beats_focus_share() {
        let mut st = State::default();
        st.settings.limit_kb = 300;
        st.modes.insert("a".into(), Mode::Limit);
        let p = build(&st, &[("a".into(), 5), ("b".into(), 7)], &[]);
        assert_eq!(p.caps, vec![("a".into(), 300_000), ("b".into(), 7)]);
    }

    #[test]
    fn blocks_alone_do_not_start_the_engine() {
        let st = State::default();
        let p = build(&st, &[], &["x".into()]);
        assert!(!p.any);
        assert_eq!(p.blocked, vec!["x".to_string()]);
        let mut st = State::default();
        st.modes.insert("y".into(), Mode::Boost);
        assert!(build(&st, &[], &[]).any);
    }

    #[test]
    fn effective_modes_drive_the_policy() {
        // A schedule that turned an app into Limit produces a cap
        // even though the saved rule says Boost.
        let mut modes = HashMap::new();
        modes.insert("c:\\steam.exe".to_string(), Mode::Boost);
        modes.insert("c:\\steam.exe".to_string(), Mode::Limit);
        let st = State::default();
        let p = build_modes(&modes, &st, &[], &[]);
        assert!(p.caps.iter().any(|(p, _)| p == "c:\\steam.exe"));
        assert!(!p.boosted.contains(&"c:\\steam.exe".to_string()));
    }

    #[test]
    fn zero_cap_is_not_a_cap() {
        let mut st = State::default();
        st.modes.insert("a".into(), Mode::Limit);
        let p = build(&st, &[("b".into(), 0)], &[]);
        // A zero share would mean "no cap" to the engine, so it
        // must never reach the policy as a cap entry.
        assert!(p.caps.iter().all(|(_, c)| *c > 0));
    }
}
