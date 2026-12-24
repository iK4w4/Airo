//! App wiring: the shared state, the command channel, and the
//! single control thread that performs every Windows change,
//! verifies it, and persists the result.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::core::settings::{Mode, SortKey, State};
use crate::model::{LatencySnap, Snapshot, TweakId};
use crate::sys::engine::EngineShared;
use crate::sys::{dns, etw, persist, proc, tables, tweaks, wfp};

pub enum Cmd {
    Mode(String, Mode),
    Block(String, bool),
    Kill(String),
    Focus(bool),
    Guard(bool),
    Tray(bool),
    LimitRate(u32),
    /// One app's own Limit rate in KB/s; 0 clears it back to
    /// the shared toolbar rate.
    AppLimit(String, u32),
    Zoom(u32),
    /// Apps list order picked by clicking a heading.
    Sort(SortKey, bool),
    Tweak(TweakId, bool),
    RemoveAll,
    EngineDown,
    /// Save the current rules under a name (replacing one of the
    /// same name).
    SaveProfile(String),
    /// Replace the live rules with a saved profile's.
    ApplyProfile(String),
    DeleteProfile(String),
    /// Add or replace a schedule for a path.
    SetSchedule(crate::core::settings::Schedule),
    /// Remove every schedule for a path.
    ClearSchedule(String),
    /// Opt-in auto-boost of a foreground game.
    AutoBoost(bool),
    /// Monthly download budget in MB; 0 turns it off.
    BudgetMb(u32),
    /// Write the usage history out as CSV beside the exe.
    ExportUsage,
    /// Shutdown: the control thread finishes the command it is
    /// on, then exits, so main can join it before restoring
    /// tweaks — an in-flight tweak must never land AFTER the
    /// restore-everything pass.
    Quit,
}

#[derive(Clone)]
pub struct GuardInput {
    pub focus_on: bool,
    pub budget_bps: u64,
    pub load_bps: f64,
}

impl Default for GuardInput {
    fn default() -> Self {
        Self {
            focus_on: false,
            budget_bps: 0,
            load_bps: 0.0,
        }
    }
}

pub struct App {
    pub store: Arc<persist::Store>,
    pub state: Arc<Mutex<State>>,
    /// The latest published picture, swapped whole each tick.
    pub snap: Mutex<Arc<Snapshot>>,
    pub engine: Arc<EngineShared>,
    pub traffic: Arc<etw::Shared>,
    pub names: Arc<dns::Names>,
    pub latency: Arc<Mutex<LatencySnap>>,
    pub guard_input: Arc<Mutex<GuardInput>>,
    pub icons: Arc<Mutex<HashMap<String, usize>>>,
    pub visible: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
    pub tweaks: Arc<Mutex<tweaks::Tweaks>>,
    /// Tweak rows readable without the Tweaks lock.
    pub tweak_rows: Arc<Mutex<Vec<crate::model::TweakRow>>>,
    /// Total wire rate (down + up), bytes/sec, as f64 bits: the
    /// latency probe marks samples taken under load with it.
    pub load_bps: std::sync::atomic::AtomicU64,
    /// Sampler/latency thread restarts after a fault. Shown in
    /// diagnostics: a silent restart is still a fault worth
    /// seeing, even though the app recovered by itself.
    pub thread_restarts: std::sync::atomic::AtomicU64,
    pub save_failing: std::sync::atomic::AtomicBool,
    /// The physical adapter's GUID, resolved once and cached:
    /// it cannot change mid-session, and re-resolving after an
    /// adapter restart races the adapter coming back.
    pub adapter_guid: Mutex<Option<String>>,
    /// Why the firewall filter engine is not available, when it
    /// is not: saved blocks are on disk but not enforced.
    pub filter_error: Mutex<Option<String>>,
    /// Saved Block rules Windows has not accepted yet. The rule
    /// is kept (a transient failure must not erase it) and the
    /// control thread retries until it lands.
    pub unenforced_blocks: Mutex<std::collections::HashSet<String>>,
    /// Filters whose removal has not been proven yet; retried
    /// the same way, so "allowed" never lies either.
    pub pending_unblocks: Mutex<std::collections::HashSet<String>>,
    /// Daily usage history, owned by the sampler and saved on a
    /// slow cadence.
    pub usage: Mutex<crate::core::usage::Usage>,
    /// Local UTC offset in minutes. The sampler re-resolves it
    /// on a slow cadence: DST and travel change it under a
    /// running Airo, and schedules/usage must follow.
    pub tz_offset_min: Mutex<i32>,
    /// A note shown once in the banner (config recovery, export
    /// done), cleared when the user dismisses it.
    pub notice: Mutex<Option<String>>,
    pub tx: Mutex<std::sync::mpsc::Sender<Cmd>>,
    pub rx: Mutex<Option<std::sync::mpsc::Receiver<Cmd>>>,
}

impl App {
    pub fn new() -> Arc<Self> {
        let store = Arc::new(persist::Store::new());
        let (state, note) = persist::load_config(&store);
        let usage = persist::load_usage(&store);
        let (tx, rx) = std::sync::mpsc::channel();
        let tw = tweaks::Tweaks::new(store.clone());
        let tweak_rows = tw.shared_rows.clone();
        let tweaks = Arc::new(Mutex::new(tw));
        Arc::new(Self {
            store,
            state: Arc::new(Mutex::new(state)),
            snap: Mutex::new(Arc::new(Snapshot::default())),
            engine: EngineShared::new(),
            traffic: etw::Shared::new(),
            names: dns::Names::new(),
            latency: Arc::new(Mutex::new(LatencySnap::default())),
            guard_input: Arc::new(Mutex::new(GuardInput::default())),
            icons: Arc::new(Mutex::new(HashMap::new())),
            visible: Arc::new(AtomicBool::new(true)),
            stop: Arc::new(AtomicBool::new(false)),
            tweaks,
            tweak_rows,
            load_bps: std::sync::atomic::AtomicU64::new(0),
            thread_restarts: std::sync::atomic::AtomicU64::new(0),
            save_failing: std::sync::atomic::AtomicBool::new(false),
            adapter_guid: Mutex::new(None),
            filter_error: Mutex::new(None),
            unenforced_blocks: Mutex::new(Default::default()),
            pending_unblocks: Mutex::new(Default::default()),
            usage: Mutex::new(usage),
            tz_offset_min: Mutex::new(local_offset_minutes()),
            notice: Mutex::new(note),
            tx: Mutex::new(tx),
            rx: Mutex::new(Some(rx)),
        })
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = crate::sys::lock(&self.tx).send(cmd);
    }

    /// The cached adapter GUID, if it was ever resolved.
    pub fn cached_adapter_guid(&self) -> Option<String> {
        crate::sys::lock(&self.adapter_guid).clone()
    }

    /// Resolve the adapter GUID once, then serve it from the
    /// cache. A just-restarted adapter can vanish from the
    /// address table for a moment, so a cold resolve retries
    /// for a couple of seconds before giving up.
    pub fn adapter_guid(&self) -> Option<String> {
        if let Some(g) = self.cached_adapter_guid() {
            return Some(g);
        }
        for i in 0..6 {
            if let Some(g) = default_adapter_guid() {
                *crate::sys::lock(&self.adapter_guid) = Some(g.clone());
                return Some(g);
            }
            if i < 5 {
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
        None
    }
}

/// Whether a WFP error means the engine handle itself is
/// dead (the RPC service under it went away), as opposed to
/// one operation being refused. Errors arrive as sentences
/// ending in the Windows code; the RPC-class codes are
/// 1722 (server unavailable), 1726 (call failed), 1753
/// (no more endpoints) and 1825 (security package error).
/// A dead handle never revives: keeping it meant every
/// later block, unblock and sweep failed the same way for
/// the rest of the session, with no reopen ever attempted.
fn wfp_handle_dead(err: &str) -> bool {
    let code = err
        .rsplit('(')
        .next()
        .and_then(|tail| tail.strip_suffix(')'))
        .and_then(|n| n.trim().parse::<u32>().ok());
    matches!(code, Some(1722 | 1726 | 1753 | 1825))
}

/// Record a WFP failure; when the handle is dead, drop it
/// so the retry cadence (or the next Block command) opens
/// a fresh engine instead of failing on the corpse.
/// Returns whether the handle was dropped.
fn note_wfp_error(app: &Arc<App>, wfp: &mut Option<wfp::Wfp>, err: &str) -> bool {
    if wfp_handle_dead(err) && wfp.is_some() {
        *wfp = None;
        *crate::sys::lock(&app.filter_error) = Some(
            "The firewall filter engine connection was lost, so saved Block rules may not be enforced right now. Airo keeps retrying."
                .to_string(),
        );
        app.store
            .log_line(&format!("filter engine handle dropped after: {err}"));
        true
    } else {
        false
    }
}

/// Whether a successful block() on the retry cadence ends the
/// app's open connections: when the rule was queued unenforced
/// (this retry is the first enforcement) or when block() had
/// to create/repair a filter (drift had left the app
/// unblocked, so its open connections are exactly the ones
/// the restored filters cannot touch). A healthy re-block —
/// every filter already exact — never resets, or the cadence
/// would cut the app's connections every 30 seconds.
fn reset_after_retry(was_unenforced: bool, created_or_repaired: bool) -> bool {
    was_unenforced || created_or_repaired
}

/// End a newly blocked app's open TCP connections: the
/// filters only refuse new flows, so without this the app
/// keeps talking over connections it already had. Called
/// after every block() that newly enforces or repairs —
/// manual, startup re-assert, profile apply, retry — not on
/// the periodic re-block of an already-enforced rule, which
/// would reset its connections every cadence for nothing.
fn reset_blocked(app: &Arc<App>, path: &str) {
    let n = tables::reset_tcp_of(path);
    if n > 0 {
        app.store
            .log_line(&format!("reset {n} open connection(s) of {path}"));
    }
}

/// Slow-cadence retry for Block rules Windows refused earlier,
/// and for the filter engine itself when it would not open.
/// Also the drift check: every saved block is re-blocked on
/// this cadence (idempotent, read-back verified inside
/// block()), so a filter deleted or disabled outside Airo
/// is restored within one cadence instead of reading as
/// enforced forever.
fn retry_blocks(app: &Arc<App>, wfp: &mut Option<wfp::Wfp>) {
    if wfp.is_none() {
        *wfp = wfp::Wfp::open().ok();
        if wfp.is_some() {
            *crate::sys::lock(&app.filter_error) = None;
            app.store.log_line("filter engine opened on retry");
            let blocked: Vec<String> = crate::sys::lock(&app.state)
                .blocked
                .keys()
                .cloned()
                .collect();
            crate::sys::lock(&app.unenforced_blocks).extend(blocked);
        } else {
            return;
        }
    }
    // Reconcile against the saved rules first: a profile apply
    // or an unblock may have made a queued entry stale, and
    // acting on it would re-block an allowed app (or unblock a
    // blocked one) half a minute later.
    {
        let blocked = crate::sys::lock(&app.state).blocked.clone();
        crate::sys::lock(&app.unenforced_blocks).retain(|p| blocked.contains_key(p));
        crate::sys::lock(&app.pending_unblocks).retain(|p| !blocked.contains_key(p));
    }
    // Sweep orphaned filters every retry, not only when the
    // engine first opens: a sweep that failed at startup (or a
    // remove-all while the engine was down) then heals itself
    // instead of leaving an app blocked with no saved rule.
    {
        let blocked: Vec<String> = crate::sys::lock(&app.state)
            .blocked
            .keys()
            .cloned()
            .collect();
        let swept = wfp.as_ref().map(|w| w.sweep_except(&blocked));
        if let Some(Err(e)) = swept {
            app.store
                .log_line(&format!("orphan filter sweep failed on retry: {e}"));
            if note_wfp_error(app, wfp, &e) {
                return;
            }
        }
    }
    // Re-block every saved rule, not only the unenforced
    // queue: this is the drift check. block() is idempotent
    // and verifies by read-back, so a healthy filter costs
    // one verified no-op and a drifted one is restored.
    let want: Vec<String> = crate::sys::lock(&app.state)
        .blocked
        .keys()
        .cloned()
        .collect();
    for path in want {
        let was_unenforced = crate::sys::lock(&app.unenforced_blocks).contains(&path);
        let result = wfp.as_ref().map(|w| w.block(&path));
        match result {
            Some(Ok(created_or_repaired)) => {
                crate::sys::lock(&app.unenforced_blocks).remove(&path);
                if reset_after_retry(was_unenforced, created_or_repaired) {
                    app.store.log_line(&format!(
                        "block {} on retry: {path}",
                        if was_unenforced {
                            "enforced"
                        } else {
                            "repaired"
                        }
                    ));
                    reset_blocked(app, &path);
                }
            }
            Some(Err(e)) => {
                crate::sys::lock(&app.unenforced_blocks).insert(path.clone());
                if note_wfp_error(app, wfp, &e) {
                    return;
                }
            }
            None => return,
        }
    }
    let pending: Vec<String> = crate::sys::lock(&app.pending_unblocks)
        .iter()
        .cloned()
        .collect();
    for path in pending {
        let result = wfp.as_ref().map(|w| w.unblock(&path));
        match result {
            Some(Ok(())) => {
                crate::sys::lock(&app.pending_unblocks).remove(&path);
                app.store
                    .log_line(&format!("filter removed on retry: {path}"));
            }
            Some(Err(e)) => {
                if note_wfp_error(app, wfp, &e) {
                    return;
                }
            }
            None => return,
        }
    }
}

/// The control thread: every system mutation happens here, one
/// at a time, verified, then persisted.
pub fn control_loop(app: Arc<App>) {
    // The receiver stays in App: if this thread faults, the
    // supervisor restarts it and commands keep flowing.
    let mut wfp = wfp::Wfp::open().ok();
    if wfp.is_none() {
        // Saved Block rules stay saved and read as unenforced;
        // the engine open is retried on the slow cadence below,
        // because a transient failure must not disable Block
        // for the whole session.
        let why = "Windows would not open the firewall filter engine, so saved Block rules are not being enforced right now.";
        *crate::sys::lock(&app.filter_error) = Some(why.to_string());
        app.store
            .log_line("filter engine unavailable at startup; saved blocks not re-asserted");
        let blocked: Vec<String> = crate::sys::lock(&app.state)
            .blocked
            .keys()
            .cloned()
            .collect();
        crate::sys::lock(&app.unenforced_blocks).extend(blocked);
    }
    // Re-assert persisted blocks; sweep anything orphaned first.
    // A rule Windows refuses is kept and retried, never deleted:
    // honesty about enforcement must not cost the user's rule.
    if wfp.is_some() {
        let blocked: Vec<String> = crate::sys::lock(&app.state)
            .blocked
            .keys()
            .cloned()
            .collect();
        let swept = wfp.as_ref().map(|w| w.sweep_except(&blocked));
        if let Some(Err(e)) = swept {
            app.store
                .log_line(&format!("orphan filter sweep failed at startup: {e}"));
            *crate::sys::lock(&app.notice) =
                Some("Old Block filters could not be checked yet. Airo keeps retrying.".into());
            note_wfp_error(&app, &mut wfp, &e);
        }
        let mut failed = 0usize;
        for (i, path) in blocked.iter().enumerate() {
            let result = wfp.as_ref().map(|w| w.block(path));
            match result {
                Some(Ok(_created_or_repaired)) => {
                    // Re-asserted at startup: end the open
                    // connections the filters cannot touch,
                    // whether the filters were just created or
                    // survived from the last run — a connection
                    // opened before either is still talking.
                    reset_blocked(&app, path);
                }
                Some(Err(e)) => {
                    app.store
                        .log_line(&format!("block restore failed for {path}: {e}"));
                    failed += 1;
                    if note_wfp_error(&app, &mut wfp, &e) {
                        // Handle dead: this and every remaining
                        // rule stay queued for the retry
                        // cadence's fresh engine.
                        crate::sys::lock(&app.unenforced_blocks)
                            .extend(blocked[i..].iter().cloned());
                        failed += blocked.len() - i - 1;
                        break;
                    }
                    crate::sys::lock(&app.unenforced_blocks).insert(path.clone());
                }
                None => {
                    crate::sys::lock(&app.unenforced_blocks).insert(path.clone());
                    failed += 1;
                }
            }
        }
        if failed > 0 {
            *crate::sys::lock(&app.notice) = Some(format!(
                "{failed} saved Block rule(s) could not be enforced yet. They are kept and Airo keeps retrying."
            ));
        }
    }
    loop {
        let cmd = match crate::sys::lock(&app.rx)
            .as_ref()
            .map(|r| r.recv_timeout(std::time::Duration::from_secs(30)))
        {
            None => break,
            Some(r) => match r {
                Ok(c) => c,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if app.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    retry_blocks(&app, &mut wfp);
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        if app.stop.load(Ordering::Relaxed) {
            break;
        }
        match cmd {
            Cmd::Mode(path, mode) => {
                let mut st = crate::sys::lock(&app.state);
                let cur = st.modes.get(&path).copied().unwrap_or(Mode::Free);
                if cur == mode {
                    st.modes.remove(&path);
                } else {
                    st.modes.insert(path, mode);
                }
                // A manual change ends the "this came from a
                // profile" label: the rules are the user's now.
                st.settings.profile.clear();
                drop(st);
                persist_state(&app);
            }
            Cmd::Block(path, on) => {
                if wfp.is_none() {
                    wfp = wfp::Wfp::open().ok();
                    if wfp.is_some() {
                        *crate::sys::lock(&app.filter_error) = None;
                    }
                }
                let ok = match &wfp {
                    Some(w) => {
                        if on {
                            // A manual Block always ends open
                            // connections below, created or not:
                            // the user just asked for this app
                            // off the network.
                            w.block(&path).map(|_created_or_repaired| ())
                        } else {
                            w.unblock(&path)
                        }
                    }
                    None => Err("filter engine unavailable".into()),
                };
                // The user's intent is recorded either way; a
                // refusal marks the rule unenforced (or the
                // removal pending) and the retry cadence keeps
                // pushing until Windows agrees.
                {
                    let mut st = crate::sys::lock(&app.state);
                    if on {
                        st.blocked.insert(path.clone(), ());
                    } else {
                        st.blocked.remove(&path);
                    }
                    st.settings.profile.clear();
                }
                match ok {
                    Ok(()) => {
                        crate::sys::lock(&app.unenforced_blocks).remove(&path);
                        crate::sys::lock(&app.pending_unblocks).remove(&path);
                        if on {
                            reset_blocked(&app, &path);
                        }
                    }
                    Err(e) => {
                        app.store.log_line(&format!("block change failed: {e}"));
                        note_wfp_error(&app, &mut wfp, &e);
                        if on {
                            crate::sys::lock(&app.unenforced_blocks).insert(path.clone());
                            crate::sys::lock(&app.pending_unblocks).remove(&path);
                            *crate::sys::lock(&app.notice) = Some(format!(
                                "Block saved but not enforced yet ({e}). Airo keeps retrying."
                            ));
                        } else {
                            crate::sys::lock(&app.pending_unblocks).insert(path.clone());
                            crate::sys::lock(&app.unenforced_blocks).remove(&path);
                            *crate::sys::lock(&app.notice) = Some(format!(
                                "Allow saved but the filter is not removed yet ({e}). Airo keeps retrying."
                            ));
                        }
                    }
                }
                persist_state(&app);
            }
            Cmd::Kill(path) => {
                let n = proc::kill_tree(&path, proc::self_pid());
                app.store
                    .log_line(&format!("killed {n} process(es) of {path}"));
            }
            Cmd::Focus(on) => {
                // Focus is part of what a profile captures, so
                // set_focus ends the profile label on a real
                // flip, like the rate setters do.
                crate::sys::lock(&app.state).set_focus(on);
                persist_state(&app);
            }
            Cmd::Guard(on) => {
                // Guard is part of what a profile captures, so
                // set_guard ends the profile label on a real
                // flip, like Focus does.
                crate::sys::lock(&app.state).set_guard(on);
                persist_state(&app);
            }
            Cmd::Tray(on) => {
                crate::sys::lock(&app.state).settings.tray = on;
                persist_state(&app);
            }
            Cmd::LimitRate(kb) => {
                // set_limit_rate also ends the active-profile
                // label on a real change: the shared rate is
                // part of what a profile holds.
                crate::sys::lock(&app.state).set_limit_rate(kb);
                persist_state(&app);
            }
            Cmd::AppLimit(path, kb) => {
                // set_app_limit also ends the active-profile
                // label on a real change: per-app rates are
                // part of what a profile holds.
                crate::sys::lock(&app.state).set_app_limit(&path, kb);
                persist_state(&app);
            }
            Cmd::Zoom(pct) => {
                crate::sys::lock(&app.state).settings.zoom = pct.clamp(80, 200);
                persist_state(&app);
            }
            Cmd::Sort(key, desc) => {
                let mut st = crate::sys::lock(&app.state);
                st.settings.sort = key;
                st.settings.sort_desc = desc;
                drop(st);
                persist_state(&app);
            }
            Cmd::Tweak(id, on) => {
                app.store.log_line(&format!("tweak {id:?} -> {on}"));
                let guid = app.adapter_guid();
                crate::sys::lock(&app.tweaks).set(id, on, guid.as_deref());
                let rows = crate::sys::lock(&app.tweaks).rows.clone();
                if let Some(r) = rows.iter().find(|r| r.id == id) {
                    app.store
                        .log_line(&format!("tweak {id:?} = {:?} {}", r.phase, r.detail));
                }
            }
            Cmd::RemoveAll => {
                let before: Vec<String> = crate::sys::lock(&app.state)
                    .blocked
                    .keys()
                    .cloned()
                    .collect();
                let mut sweep_err: Option<String> = None;
                let swept = match &wfp {
                    Some(w) => match w.sweep() {
                        Ok(_) => true,
                        Err(e) => {
                            app.store
                                .log_line(&format!("remove-all filter sweep failed: {e}"));
                            sweep_err = Some(e);
                            false
                        }
                    },
                    None => false,
                };
                if let Some(e) = &sweep_err {
                    note_wfp_error(&app, &mut wfp, e);
                }
                crate::sys::lock(&app.unenforced_blocks).clear();
                if swept {
                    crate::sys::lock(&app.pending_unblocks).clear();
                } else {
                    // Rules are gone but the filters may not
                    // be: keep every removal queued (the
                    // retry cadence reopens the engine and
                    // removes them) instead of stranding
                    // blocked apps with no rule to allow.
                    let queued = crate::core::policy::unblocks_after_sweep(&before, &[], false);
                    if !queued.is_empty() {
                        *crate::sys::lock(&app.notice) = Some(
                            "Rules removed, but some Block filters are not removed yet. Airo keeps retrying."
                                .into(),
                        );
                    }
                    crate::sys::lock(&app.pending_unblocks).extend(queued);
                }
                // remove_all_rules also turns auto-boost off:
                // it overlays a Boost on a foreground game, so
                // leaving it on put a Boost straight back.
                crate::sys::lock(&app.state).remove_all_rules();
                persist_state(&app);
            }
            Cmd::EngineDown => {
                // Rules are kept: the engine retries on its own,
                // and a driver that failed once (antivirus, a
                // pending update) must not erase the user's saved
                // Boost and Limit rules, as it used to.
                let reason = match &*crate::sys::lock(&app.engine.state) {
                    crate::model::EngineState::Unavailable(e) => e.clone(),
                    _ => String::new(),
                };
                app.store
                    .log_line(&format!("rate engine unavailable, rules kept: {reason}"));
            }
            Cmd::SaveProfile(name) => {
                let mut st = crate::sys::lock(&app.state);
                if !st.save_profile(&name) {
                    continue;
                }
                drop(st);
                persist_state(&app);
            }
            Cmd::ApplyProfile(name) => {
                let before: Vec<String> = crate::sys::lock(&app.state)
                    .blocked
                    .keys()
                    .cloned()
                    .collect();
                // Membership is checked per wanted path below;
                // a set keeps that linear in blocked apps.
                let before_set: std::collections::HashSet<&String> = before.iter().collect();
                let mut st = crate::sys::lock(&app.state);
                if let Some(p) = st.profiles.iter().find(|p| p.name == name).cloned() {
                    st.apply_profile(&p);
                    drop(st);
                    // Blocks are firewall state, not just a list:
                    // reconcile the filters with the profile, and
                    // never leave a Block saved that the firewall
                    // refused — the row would read Blocked while
                    // traffic flows.
                    let want: Vec<String> = crate::sys::lock(&app.state)
                        .blocked
                        .keys()
                        .cloned()
                        .collect();
                    let want_set: std::collections::HashSet<&String> = want.iter().collect();
                    let mut failed = 0usize;
                    let mut dead_err: Option<String> = None;
                    match &wfp {
                        Some(w) => {
                            let swept = match w.sweep_except(&want) {
                                Ok(_) => true,
                                Err(e) => {
                                    app.store
                                        .log_line(&format!("profile filter sweep failed: {e}"));
                                    if wfp_handle_dead(&e) {
                                        dead_err = Some(e);
                                    }
                                    false
                                }
                            };
                            if swept {
                                crate::sys::lock(&app.pending_unblocks).clear();
                            } else {
                                let queued = crate::core::policy::unblocks_after_sweep(
                                    &before, &want, false,
                                );
                                crate::sys::lock(&app.pending_unblocks).extend(queued);
                            }
                            crate::sys::lock(&app.unenforced_blocks)
                                .retain(|p| want_set.contains(p));
                            for path in &want {
                                match w.block(path) {
                                    Err(e) => {
                                        app.store.log_line(&format!(
                                            "profile block failed for {path}: {e}"
                                        ));
                                        crate::sys::lock(&app.unenforced_blocks)
                                            .insert(path.clone());
                                        failed += 1;
                                        if wfp_handle_dead(&e) {
                                            dead_err = Some(e);
                                        }
                                    }
                                    Ok(created_or_repaired) => {
                                        crate::sys::lock(&app.unenforced_blocks).remove(path);
                                        // Newly blocked by this profile,
                                        // or drift-repaired by it: end
                                        // its open connections. One
                                        // already blocked before with
                                        // healthy filters keeps whatever
                                        // the earlier block left;
                                        // resetting it here would kill
                                        // connections for no change.
                                        if reset_after_retry(
                                            !before_set.contains(path),
                                            created_or_repaired,
                                        ) {
                                            reset_blocked(&app, path);
                                        }
                                    }
                                }
                            }
                        }
                        None => {
                            crate::sys::lock(&app.unenforced_blocks)
                                .retain(|p| want_set.contains(p));
                            crate::sys::lock(&app.unenforced_blocks).extend(want.iter().cloned());
                            crate::sys::lock(&app.pending_unblocks)
                                .retain(|p| !want_set.contains(p));
                            if !want.is_empty() {
                                *crate::sys::lock(&app.notice) = Some(
                                    "Profile applied, but the filter engine is unavailable: its Block rules are saved, not enforced.".into(),
                                );
                            }
                        }
                    }
                    if let Some(e) = &dead_err {
                        // Every wanted rule stays queued: the
                        // ones after the failure never got
                        // their block() call on a live handle.
                        crate::sys::lock(&app.unenforced_blocks).extend(want.iter().cloned());
                        note_wfp_error(&app, &mut wfp, e);
                    }
                    if failed > 0 {
                        *crate::sys::lock(&app.notice) = Some(format!(
                            "Profile applied, but {failed} Block rule(s) could not be enforced yet. They are kept and Airo keeps retrying."
                        ));
                    }
                    persist_state(&app);
                }
            }
            Cmd::DeleteProfile(name) => {
                let mut st = crate::sys::lock(&app.state);
                st.delete_profile(&name);
                drop(st);
                persist_state(&app);
            }
            Cmd::SetSchedule(sc) => {
                // Schedules are part of what a profile captures,
                // so set_schedule ends the profile label on a
                // real change, like a mode change does.
                let mut st = crate::sys::lock(&app.state);
                st.set_schedule(sc);
                drop(st);
                persist_state(&app);
            }
            Cmd::ClearSchedule(path) => {
                let mut st = crate::sys::lock(&app.state);
                st.clear_schedule(&path);
                drop(st);
                persist_state(&app);
            }
            Cmd::AutoBoost(on) => {
                // Auto-boost is an overlay on the effective modes
                // and part of what a profile captures, so
                // set_autoboost ends the profile label on a real
                // flip, like Focus and Guard do.
                crate::sys::lock(&app.state).set_autoboost(on);
                persist_state(&app);
            }
            Cmd::BudgetMb(mb) => {
                crate::sys::lock(&app.state).settings.budget_mb = mb.min(10_000_000);
                persist_state(&app);
            }
            Cmd::ExportUsage => {
                let text = crate::core::usage::export_csv(&crate::sys::lock(&app.usage));
                match app.store.write("airo-usage.csv", &text) {
                    Ok(()) => {
                        let p = app.store.path("airo-usage.csv");
                        *crate::sys::lock(&app.notice) =
                            Some(format!("Usage exported to {}", p.display()));
                        app.store
                            .log_line(&format!("usage exported to {}", p.display()));
                    }
                    Err(e) => {
                        *crate::sys::lock(&app.notice) = Some(format!("Usage export failed: {e}"));
                        app.store.log_line(&format!("usage export failed: {e}"));
                    }
                }
            }
            Cmd::Quit => break,
        }
    }
}

pub fn default_adapter_guid() -> Option<String> {
    let adapters = tables::adapters_checked()?;
    tables::default_adapter(&adapters).map(|a| a.guid.clone())
}

/// The cleanup that must not be skipped however Airo ends:
/// today's usage saved, every system tweak restored, settings
/// persisted. Normal quit runs it after the workers stop;
/// WM_ENDSESSION runs it inside the handler, because once
/// that handler returns Windows may terminate the process
/// before any later code runs — and the power plan and NIC
/// tweaks would otherwise stay applied across the reboot.
/// Idempotent: running it twice restores and saves the same
/// state again.
pub fn save_and_restore(app: &App) {
    {
        // Keep today's usage even if the minute timer had not
        // fired: the file is tiny and the user asked for it.
        let u = crate::sys::lock(&app.usage);
        let text = crate::core::usage::serialize(&u);
        drop(u);
        let _ = persist::save_usage(&app.store, &text);
    }
    let guid = app.cached_adapter_guid().or_else(default_adapter_guid);
    crate::sys::lock(&app.tweaks).restore_everything(guid.as_deref());
    persist_state(app);
}

pub fn persist_state(app: &App) {
    // Clone under the lock, write after dropping it: the atomic
    // write + fsync must not stall the sampler and UI.
    let st = crate::sys::lock(&app.state).clone();
    match persist::save_config(&app.store, &st) {
        Ok(()) => {
            app.save_failing.store(false, Ordering::Relaxed);
        }
        Err(e) => {
            app.store.log_line(&format!("settings save failed: {e}"));
            // Say it in the window, once per failure streak: a
            // settings change that silently never reaches disk
            // reads as "Airo forgot my rules" next launch.
            if !app.save_failing.swap(true, Ordering::Relaxed) {
                *crate::sys::lock(&app.notice) = Some(format!(
                    "Settings could not be saved ({e}). Changes apply now but will not survive a restart."
                ));
            }
        }
    }
}

/// Local UTC offset in minutes, from the Windows time zone. Used
/// for the day rollover in usage history and the schedule clock.
pub(crate) fn local_offset_minutes() -> i32 {
    use windows_sys::Win32::System::Time::*;
    unsafe {
        let mut tz: TIME_ZONE_INFORMATION = std::mem::zeroed();
        // GetTimeZoneInformation returns 1 (standard) or 2
        // (daylight); the constants are not exported by this
        // windows-sys version.
        const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
        const TIME_ZONE_ID_STANDARD: u32 = 1;
        let kind = GetTimeZoneInformation(&mut tz) as u32;
        let bias = if kind == TIME_ZONE_ID_DAYLIGHT {
            tz.Bias + tz.DaylightBias
        } else if kind == TIME_ZONE_ID_STANDARD {
            tz.Bias + tz.StandardBias
        } else {
            tz.Bias
        };
        // Bias is minutes west of UTC, so the offset is its negative.
        (-bias) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wfp_handle_dead_exact_codes() {
        // RPC-class failures: the handle is a corpse.
        assert!(wfp_handle_dead("filter add failed (1722)"));
        assert!(wfp_handle_dead("txn begin failed (1726)"));
        assert!(wfp_handle_dead("filter list failed (1753)"));
        assert!(wfp_handle_dead("read-back failed (1825)"));
        // Ordinary refusals keep the handle.
        assert!(!wfp_handle_dead("app id failed (2)"));
        assert!(!wfp_handle_dead("filter add failed (5)"));
        assert!(!wfp_handle_dead("filter removal failed (2150760458)"));
        assert!(!wfp_handle_dead("block filter read back stale"));
        assert!(!wfp_handle_dead("filter engine unavailable"));
        assert!(!wfp_handle_dead(""));
    }

    #[test]
    fn retry_resets_only_on_new_enforcement_or_repair() {
        // Queued unenforced, now enforced (filters created):
        // reset. Queued unenforced but filters already exact
        // (they landed before the queue noticed): still the
        // first proven enforcement, reset.
        assert!(reset_after_retry(true, true));
        assert!(reset_after_retry(true, false));
        // Not queued, but drift had broken a filter and this
        // retry repaired it: the app was talking meanwhile,
        // so its open connections end now.
        assert!(reset_after_retry(false, true));
        // Healthy re-block on the cadence: never reset, or
        // every blocked app loses its connections every
        // 30 seconds for nothing.
        assert!(!reset_after_retry(false, false));
    }
}
