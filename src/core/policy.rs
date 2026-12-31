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
    limits: &HashMap<String, u32>,
    shared_kb: u32,
    extra_caps: &[(String, u64)],
    blocked: &[String],
) -> Policy {
    let shared = shared_kb as u64 * 1000;
    let mut caps: Vec<(String, u64)> = modes
        .iter()
        .filter(|(_, m)| **m == Mode::Limit)
        .map(|(p, _)| {
            let cap = limits.get(p).map(|kb| *kb as u64 * 1000).unwrap_or(shared);
            (p.clone(), cap)
        })
        .collect();
    // Sorted before the Focus shares merge, so each share
    // binary-searches the manual caps instead of scanning
    // them: this runs every sampler tick, and the scan was
    // quadratic in (manual limits x Focus shares) string
    // compares. Shares added here are tracked separately so
    // a repeated share still loses to the first, exactly as
    // the scan's find-the-pushed-entry behaved.
    caps.sort();
    let mut added: Vec<&str> = Vec::new();
    for (p, c) in extra_caps {
        // A zero share would mean "no cap" to the engine, so it is
        // never handed over as one; a manual Limit wins over a
        // Focus share for the same app.
        if *c > 0
            && caps
                .binary_search_by(|(x, _)| x.as_str().cmp(p.as_str()))
                .is_err()
            && !added.contains(&p.as_str())
        {
            added.push(p.as_str());
            caps.push((p.clone(), *c));
        }
    }
    let mut boosted: Vec<String> = modes
        .iter()
        .filter(|(_, m)| **m == Mode::Boost)
        .map(|(p, _)| p.clone())
        .collect();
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
    Policy {
        caps,
        boosted,
        blocked,
        any,
    }
}

/// Whether the engine's cached rollback snapshot (rules +
/// attribution tables for handing taken packets back) must
/// refresh. A policy change or 2 s always refreshes. The
/// session-end drain (any_version) also refreshes on any
/// ports/flows change, so a claim landing mid-drain names
/// the blocked owner. The overflow hand-back cannot clone
/// tables per packet under churn, but with a Block cached
/// it refreshes a ports/flows change at a 100 ms cadence:
/// refreshing only on the 2 s clock handed a blocked app's
/// overflow packets back for up to two seconds after its
/// flow claim landed.
pub fn rollback_snapshot_stale(
    policy_changed: bool,
    tables_changed: bool,
    any_version: bool,
    cached_has_block: bool,
    elapsed_ms: u64,
) -> bool {
    policy_changed
        || elapsed_ms >= 2_000
        || (tables_changed && (any_version || (cached_has_block && elapsed_ms >= 100)))
}

/// What a Block filter read back from Windows actually is.
/// `Exact` is the only state that proves the app is blocked:
/// our sublayer, the layer asked for, persistent, not disabled,
/// a Block action, and the one app-id condition for this app.
/// A filter in our own sublayer that misses any of that is
/// `StaleOurs` (an older Airo filter, a disabled one, one whose
/// app-id no longer matches the path) and may be replaced; a
/// filter anywhere else is `Foreign` and must never be touched,
/// however block-shaped it looks.
#[derive(Debug, PartialEq, Eq)]
pub enum FilterReadback {
    Exact,
    StaleOurs,
    Foreign,
}

pub struct FilterFacts {
    pub in_our_sublayer: bool,
    pub layer_ok: bool,
    pub persistent: bool,
    pub disabled: bool,
    pub action_block: bool,
    pub condition_exact: bool,
}

pub fn classify_filter(f: FilterFacts) -> FilterReadback {
    if !f.in_our_sublayer {
        return FilterReadback::Foreign;
    }
    if f.layer_ok && f.persistent && !f.disabled && f.action_block && f.condition_exact {
        FilterReadback::Exact
    } else {
        FilterReadback::StaleOurs
    }
}

/// FWP_E_FILTER_NOT_FOUND: the only read-back answer that
/// proves a filter key is absent.
pub const FWP_E_FILTER_NOT_FOUND: u32 = 0x8032_0003;

/// Flags for enumerating our sublayer before a sweep.
/// FWP_FILTER_ENUM_FLAG_INCLUDE_DISABLED: without it the
/// enumeration hides disabled filters, so a disabled stale
/// block of ours survived every sweep and "remove all" while
/// the sweep read as proven — free to matter again the moment
/// anything re-enabled it. No other bit belongs here:
/// BEST_TERMINATING_MATCH would return one filter per layer
/// and BOOTTIME_ONLY would hide the persistent filters Airo
/// actually adds.
pub const SWEEP_ENUM_FLAGS: u32 = 16;

/// How long a Block change waits for the filter engine's
/// transaction lock before giving up for this attempt. The
/// session default is 15 seconds, and every system mutation
/// runs on one control thread: another firewall tool holding
/// the lock froze Block, mode and kill commands for that
/// long per queued app, while the retry cadence is 30
/// seconds. Two seconds fails the attempt fast instead; the
/// rule stays queued and the retry owns it, so nothing is
/// half-applied and nothing is lost.
pub const WFP_TXN_WAIT_MS: u32 = 2_000;

/// What unblocking one filter key may do, from its read-back.
/// Deleting by key removes whoever owns that GUID, so a key
/// alone never proves the filter is Airo's: only a filter in
/// our sublayer may be deleted. A foreign filter under our key
/// means our block is already absent on that layer — leave it
/// untouched and count the layer done. Any other answer proves
/// nothing and the removal stays queued.
#[derive(Debug, PartialEq, Eq)]
pub enum UnblockStep {
    Gone,
    DeleteOurs,
    LeaveForeign,
    Unknown,
}

pub fn unblock_step(rc: u32, in_our_sublayer: Option<bool>) -> UnblockStep {
    match (rc, in_our_sublayer) {
        (FWP_E_FILTER_NOT_FOUND, _) => UnblockStep::Gone,
        (0, Some(true)) => UnblockStep::DeleteOurs,
        (0, Some(false)) => UnblockStep::LeaveForeign,
        _ => UnblockStep::Unknown,
    }
}

/// How long to wait before reopening the packet capture after
/// a failure, and the wait after that: (wait now, next backoff).
/// `session_secs` is how long the capture actually ran, or
/// None when it never started (driver load / open refused).
/// A session that ran a full minute proved the capture works,
/// so its failure starts the streak over; a session that dies
/// at once is the same failure as one that never opened, and
/// the wait keeps doubling to the cap. Resetting on open alone
/// made every instant-death session reopen after the same
/// two seconds forever, flapping the whole machine's traffic
/// through a broken capture instead of backing off it.
pub fn restart_wait(backoff: u64, session_secs: Option<u64>) -> (u64, u64) {
    if matches!(session_secs, Some(secs) if secs >= 60) {
        return (2, 4);
    }
    let wait = backoff.clamp(2, 25);
    (wait, (wait * 2).min(25))
}

/// Restart wait for a supervised worker thread, carrying the
/// streak between restarts so a caller cannot forget to store
/// the next wait or reset it on the wrong event. Same rule as
/// the capture: a run that lasted a full minute proved the
/// worker, so its failure waits the short 2 s again; instant
/// faults double to the 25 s cap. Without this the supervisors
/// restarted a deterministically faulting thread every second
/// forever, each fault appending a full backtrace to
/// airo-crash.log.
pub struct RestartBackoff {
    next: u64,
}

impl RestartBackoff {
    pub fn new() -> Self {
        Self { next: 2 }
    }

    /// Seconds to wait before restarting a worker that ran
    /// for `ran_secs` before it ended.
    pub fn wait_after(&mut self, ran_secs: u64) -> u64 {
        let (wait, next) = restart_wait(self.next, Some(ran_secs));
        self.next = next;
        wait
    }
}

/// What Windows ending the session asks of Airo. The query
/// (WM_QUERYENDSESSION) is always allowed: Airo never blocks
/// shutdown and never prompts, because everything it holds is
/// saved automatically. The end message (WM_ENDSESSION) with
/// wParam TRUE is the final warning — once the handler
/// returns, Windows may terminate the process at any moment,
/// so the restore-and-save cleanup must run inside the
/// handler, never posted for later. wParam FALSE means
/// another app cancelled the shutdown: carry on untouched,
/// or a cancelled shutdown would still strip the tweaks.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Allow,
    CleanupNow,
    CarryOn,
}

pub fn session_end_step(query: bool, wparam: usize) -> SessionEnd {
    if query {
        SessionEnd::Allow
    } else if wparam != 0 {
        SessionEnd::CleanupNow
    } else {
        SessionEnd::CarryOn
    }
}

/// What the packet reader does with the packet in its hand.
/// While the session runs it forwards to the scheduler; the
/// moment the session is stopping, or the scheduler has gone
/// silent past the watchdog, the packet is handed straight
/// back and the driver's queue is drained the same way.
/// Closing the capture only frees packets the driver still
/// holds: one already received into user space (in the
/// reader's hand, in the channel, or queued behind it) is
/// lost unless it is reinjected, so session end must never
/// simply drop what it already took.
#[derive(Debug, PartialEq, Eq)]
pub enum ReaderStep {
    Forward,
    HandBackAndDrain,
}

pub fn reader_step(stopping: bool, scheduler_silent: bool) -> ReaderStep {
    if stopping || scheduler_silent {
        ReaderStep::HandBackAndDrain
    } else {
        ReaderStep::Forward
    }
}

/// What happens to packets the shaper is already holding for
/// an app when its rule is read again. Holding is Airo's own
/// choice (the pacer delayed them), so a Block that lands
/// while packets sit in the queue must drop them, not deliver
/// them at their due time or in the session-end flush: the
/// firewall filters only refuse new connections, and a held
/// packet reinjected into an already-authorized flow goes
/// straight through. Every other rule (cap raised, Boost,
/// rule removed) keeps the fail-open flush.
#[derive(Debug, PartialEq, Eq)]
pub enum HeldStep {
    Send,
    DropBlocked,
}

pub fn held_step(blocked: bool) -> HeldStep {
    if blocked {
        HeldStep::DropBlocked
    } else {
        HeldStep::Send
    }
}

/// The same rule for a packet whose owner is looked up at
/// hand-back time (the reader's hand, the driver queue, the
/// reader channel): only a packet proven to belong to a
/// blocked app dies. An owner that cannot be named — an
/// unparseable packet, a shared port, a table with no claim —
/// keeps the fail-open hand-back, because dropping traffic
/// Airo cannot attribute would punish a bystander for the
/// session ending. The held queues never needed the unknown
/// case: they are keyed by the app that was already named.
pub fn flush_step(owner_blocked: Option<bool>) -> HeldStep {
    match owner_blocked {
        Some(true) => HeldStep::DropBlocked,
        Some(false) | None => HeldStep::Send,
    }
}

/// What the scheduler does with the front held packet.
/// Stale wins over due: a packet held past the stale bound
/// is dropped, never sent late. The flush used to send
/// every due packet first and only then look for over-age
/// ones, but a due time is at most the pacer's 1.5 s debt
/// cap after queueing, so anything over-age was always
/// already due and the stale drop could only fire after a
/// scheduler stall — exactly when it sent the whole stale
/// queue instead. A front packet neither due nor stale
/// waits; the queue behind it is younger still.
#[derive(Debug, PartialEq, Eq)]
pub enum DueStep {
    Send,
    DropStale,
    Wait,
}

/// Held past this, a packet is stale: a TCP segment two
/// seconds late costs its connection more than a clean
/// retransmit.
pub const HELD_STALE_NS: u64 = 2_000_000_000;

pub fn due_step(due_ns: u64, queued_ns: u64, now_ns: u64) -> DueStep {
    if now_ns.saturating_sub(queued_ns) > HELD_STALE_NS {
        DueStep::DropStale
    } else if due_ns <= now_ns {
        DueStep::Send
    } else {
        DueStep::Wait
    }
}

/// Paths whose Block filter removal must stay queued after a
/// sweep of the firewall filters. A sweep that failed (or never
/// ran because the filter engine was down) proves nothing was
/// removed, so every path that stopped being blocked stays
/// queued until a removal is verified; a proven sweep queues
/// nothing.
pub fn unblocks_after_sweep(before: &[String], keep: &[String], swept: bool) -> Vec<String> {
    if swept {
        return Vec::new();
    }
    let mut out: Vec<String> = before
        .iter()
        .filter(|p| !keep.contains(p))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::settings::State;

    fn build(st: &State, extra_caps: &[(String, u64)], blocked: &[String]) -> Policy {
        build_modes(
            &st.modes,
            &st.limits,
            st.settings.limit_kb,
            extra_caps,
            blocked,
        )
    }

    #[test]
    fn canonical_whatever_the_map_order() {
        let mut st = State::default();
        for i in 0..20 {
            st.modes.insert(
                format!("c:\\app{i}.exe"),
                if i % 2 == 0 { Mode::Boost } else { Mode::Limit },
            );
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
        // A repeated Focus share loses to the first one, and
        // a zero share never becomes a cap (the binary-search
        // merge must keep the old scan's exact answers).
        let p = build(
            &st,
            &[("b".into(), 7), ("b".into(), 9), ("c".into(), 0)],
            &[],
        );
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
        let p = build_modes(&modes, &st.limits, st.settings.limit_kb, &[], &[]);
        assert!(p.caps.iter().any(|(p, _)| p == "c:\\steam.exe"));
        assert!(!p.boosted.contains(&"c:\\steam.exe".to_string()));
    }

    #[test]
    fn failed_sweep_keeps_removals_queued() {
        let before = vec!["b".to_string(), "a".to_string(), "a".to_string()];
        let keep = vec!["b".to_string()];
        // Proven sweep: nothing left to remove.
        assert!(unblocks_after_sweep(&before, &keep, true).is_empty());
        // Failed or skipped sweep: the dropped path stays
        // queued, the kept path never does, no duplicates.
        assert_eq!(unblocks_after_sweep(&before, &keep, false), vec!["a"]);
        // Remove-all shape: keep nothing, all stay queued.
        assert_eq!(unblocks_after_sweep(&before, &[], false), vec!["a", "b"]);
    }

    #[test]
    fn only_an_exact_filter_proves_a_block() {
        let exact = || FilterFacts {
            in_our_sublayer: true,
            layer_ok: true,
            persistent: true,
            disabled: false,
            action_block: true,
            condition_exact: true,
        };
        assert_eq!(classify_filter(exact()), FilterReadback::Exact);
        // Each single miss in our sublayer is stale, never proof:
        // a disabled filter, one on the wrong layer, a permit, a
        // condition naming a different app, or a non-persistent
        // filter that vanishes when the engine restarts.
        for f in [
            FilterFacts {
                disabled: true,
                ..exact()
            },
            FilterFacts {
                layer_ok: false,
                ..exact()
            },
            FilterFacts {
                action_block: false,
                ..exact()
            },
            FilterFacts {
                condition_exact: false,
                ..exact()
            },
            FilterFacts {
                persistent: false,
                ..exact()
            },
        ] {
            assert_eq!(classify_filter(f), FilterReadback::StaleOurs);
        }
        // Even a perfect block in someone else's sublayer is not
        // ours to keep or delete.
        assert_eq!(
            classify_filter(FilterFacts {
                in_our_sublayer: false,
                ..exact()
            }),
            FilterReadback::Foreign
        );
    }

    #[test]
    fn a_sweep_enumerates_disabled_filters_too() {
        // INCLUDE_DISABLED (16) is set, so a disabled stale
        // block cannot hide from the sweep; the bits that
        // would hide filters instead — BEST_TERMINATING_MATCH
        // (1), BOOTTIME_ONLY (4) — stay clear, exactly.
        assert_eq!(SWEEP_ENUM_FLAGS, 16);
        assert_eq!(SWEEP_ENUM_FLAGS & 16, 16);
        assert_eq!(SWEEP_ENUM_FLAGS & (1 | 4), 0);
    }

    #[test]
    fn a_block_change_never_waits_out_the_default_lock_timeout() {
        // Exact bound: two seconds, far under the 15-second
        // session default and the 30-second retry cadence, so
        // a contended lock fails one attempt fast and the
        // queued retry — not a frozen control thread — owns
        // the rule.
        assert_eq!(WFP_TXN_WAIT_MS, 2_000);
        const { assert!(WFP_TXN_WAIT_MS < 15_000) };
        const { assert!(WFP_TXN_WAIT_MS * 10 < 30_000) };
    }

    #[test]
    fn unblocking_only_ever_deletes_our_own_filter() {
        // Absent key: done, whatever a stale pointer claimed.
        assert_eq!(
            unblock_step(FWP_E_FILTER_NOT_FOUND, None),
            UnblockStep::Gone
        );
        assert_eq!(
            unblock_step(FWP_E_FILTER_NOT_FOUND, Some(true)),
            UnblockStep::Gone
        );
        // Present in our sublayer: the one deletable case.
        assert_eq!(unblock_step(0, Some(true)), UnblockStep::DeleteOurs);
        // Present in someone else's sublayer under our key:
        // deleting by key would remove their filter, so it
        // stays; our block is absent on that layer either way.
        assert_eq!(unblock_step(0, Some(false)), UnblockStep::LeaveForeign);
        // Success with no object, and any engine/RPC error,
        // prove nothing: the removal must stay queued.
        assert_eq!(unblock_step(0, None), UnblockStep::Unknown);
        assert_eq!(unblock_step(0x8032_0001, Some(true)), UnblockStep::Unknown);
        assert_eq!(unblock_step(5, None), UnblockStep::Unknown);
    }

    #[test]
    fn an_instantly_dying_capture_backs_off_instead_of_flapping() {
        // Never started, or started and died at once: the wait
        // doubles to the cap either way, exactly.
        let mut backoff = 2;
        let mut waits = Vec::new();
        for session in [None, Some(0), Some(3), None, Some(59), Some(0)] {
            let (wait, next) = restart_wait(backoff, session);
            waits.push(wait);
            backoff = next;
        }
        assert_eq!(waits, vec![2, 4, 8, 16, 25, 25]);
        // A session that ran a full minute proved the capture:
        // its failure restarts the streak, and an instant death
        // right after waits longer than the first failure did.
        assert_eq!(restart_wait(25, Some(60)), (2, 4));
        assert_eq!(restart_wait(25, Some(86_400)), (2, 4));
        assert_eq!(restart_wait(4, Some(0)), (4, 8));
        // A nonsense stored backoff is clamped, never trusted.
        assert_eq!(restart_wait(0, None), (2, 4));
        assert_eq!(restart_wait(10_000, Some(1)), (25, 25));
    }

    #[test]
    fn a_faulting_worker_backs_off_and_a_proven_one_resets() {
        let mut b = RestartBackoff::new();
        // Instant faults: the wait doubles to the cap and
        // stays there, exactly.
        let waits: Vec<u64> = (0..6).map(|_| b.wait_after(0)).collect();
        assert_eq!(waits, vec![2, 4, 8, 16, 25, 25]);
        // A run just short of a minute is still the same
        // failure; a full minute proves the worker and the
        // next fault waits the short wait again.
        assert_eq!(b.wait_after(59), 25);
        assert_eq!(b.wait_after(60), 2);
        assert_eq!(b.wait_after(0), 4);
        // A long healthy run resets from any streak depth.
        assert_eq!(b.wait_after(86_400), 2);
    }

    #[test]
    fn a_windows_shutdown_restores_before_the_handler_returns() {
        // The query never blocks and never prompts, whatever
        // flags ride along.
        assert_eq!(session_end_step(true, 0), SessionEnd::Allow);
        assert_eq!(session_end_step(true, 1), SessionEnd::Allow);
        // Session really ending: cleanup runs now, inside the
        // handler — after it returns the process may be
        // terminated without further warning.
        assert_eq!(session_end_step(false, 1), SessionEnd::CleanupNow);
        // Another app cancelled: nothing is stripped.
        assert_eq!(session_end_step(false, 0), SessionEnd::CarryOn);
    }

    #[test]
    fn a_stopping_session_hands_its_packets_back() {
        // Running session, live scheduler: forward as usual.
        assert_eq!(reader_step(false, false), ReaderStep::Forward);
        // Stopping, scheduler wedged, or both: the packet in
        // hand and everything queued behind it go straight
        // back, never into a channel nobody will drain.
        assert_eq!(reader_step(true, false), ReaderStep::HandBackAndDrain);
        assert_eq!(reader_step(false, true), ReaderStep::HandBackAndDrain);
        assert_eq!(reader_step(true, true), ReaderStep::HandBackAndDrain);
    }

    #[test]
    fn held_packets_of_a_blocked_app_are_dropped_not_flushed() {
        // Block landed while the pacer held packets: they die
        // in the queue, at the policy change and again at the
        // session-end flush, never reinjected.
        assert_eq!(held_step(true), HeldStep::DropBlocked);
        // Any other rule keeps the fail-open flush: a raised
        // cap, Boost, or a removed rule must not lose data
        // Airo was only delaying.
        assert_eq!(held_step(false), HeldStep::Send);
    }

    #[test]
    fn only_a_proven_blocked_owner_dies_at_hand_back() {
        // Proven blocked: dropped, like the held queues.
        assert_eq!(flush_step(Some(true)), HeldStep::DropBlocked);
        // Proven not blocked: handed back.
        assert_eq!(flush_step(Some(false)), HeldStep::Send);
        // Owner unknown (unparseable, shared port, no claim):
        // fail open — a bystander must not lose traffic
        // because the session ended.
        assert_eq!(flush_step(None), HeldStep::Send);
    }

    #[test]
    fn a_stale_held_packet_drops_even_when_due() {
        // Queued at 1 s, due at 2.5 s (the debt cap): at
        // 3 s exactly it is due and not yet stale, so it
        // sends; one nanosecond later it is stale and
        // drops, due or not. A scheduler stall past the
        // stale bound must not flush the queue late.
        let q = 1_000_000_000;
        assert_eq!(
            due_step(q + 1_500_000_000, q, q + 1_499_999_999),
            DueStep::Wait
        );
        assert_eq!(
            due_step(q + 1_500_000_000, q, q + 2_000_000_000),
            DueStep::Send
        );
        assert_eq!(
            due_step(q + 1_500_000_000, q, q + 2_000_000_001),
            DueStep::DropStale
        );
        // Not due and stale (a due pushed out by a cap
        // change) drops the same way; fresh and due sends.
        assert_eq!(
            due_step(q + 9_000_000_000, q, q + 2_000_000_001),
            DueStep::DropStale
        );
        assert_eq!(due_step(q, q, q), DueStep::Send);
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

    #[test]
    fn rollback_snapshot_refresh_bounds_the_overflow_window() {
        use super::rollback_snapshot_stale as stale;
        // Policy change and the 2 s clock always refresh.
        assert!(stale(true, false, false, false, 0));
        assert!(stale(false, false, false, false, 2_000));
        // Drain: any table change refreshes at once.
        assert!(stale(false, true, true, false, 0));
        // Overflow without a Block: table churn alone does
        // not clone tables on the overloaded path.
        assert!(!stale(false, true, false, false, 500));
        // Overflow with a Block: 100 ms cadence, not 2 s.
        assert!(!stale(false, true, false, true, 99));
        assert!(stale(false, true, false, true, 100));
        assert!(!stale(false, false, false, true, 100));
    }
}
