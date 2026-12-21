//! App wiring: the shared state, the command channel, and the
//! single control thread that performs every Windows change,
//! verifies it, and persists the result.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::core::settings::{Mode, State};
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
        Self { focus_on: false, budget_bps: 0, load_bps: 0.0 }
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
        let usage = match store.read("airo-usage.txt") {
            Some(t) => {
                let u = crate::core::usage::parse(&t);
                if u.days.is_empty() && t.lines().count() > 1 {
                    // A history file that parses to nothing is
                    // corrupt, not empty: keep a copy before the
                    // next save overwrites it, like the config.
                    let _ = store.write("airo-usage.txt.bak", &t);
                }
                u
            }
            None => Default::default(),
        };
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

/// Slow-cadence retry for Block rules Windows refused earlier,
/// and for the filter engine itself when it would not open.
fn retry_blocks(app: &Arc<App>, wfp: &mut Option<wfp::Wfp>) {
    if wfp.is_none() {
        *wfp = wfp::Wfp::open().ok();
        if wfp.is_some() {
            *crate::sys::lock(&app.filter_error) = None;
            app.store.log_line("filter engine opened on retry");
            let blocked: Vec<String> = crate::sys::lock(&app.state).blocked.keys().cloned().collect();
            if let Some(w) = wfp.as_ref() {
                w.sweep_except(&blocked);
            }
            crate::sys::lock(&app.unenforced_blocks).extend(blocked);
        } else {
            return;
        }
    }
    let Some(w) = wfp.as_ref() else { return };
    // Reconcile against the saved rules first: a profile apply
    // or an unblock may have made a queued entry stale, and
    // acting on it would re-block an allowed app (or unblock a
    // blocked one) half a minute later.
    {
        let blocked = crate::sys::lock(&app.state).blocked.clone();
        crate::sys::lock(&app.unenforced_blocks).retain(|p| blocked.contains_key(p));
        crate::sys::lock(&app.pending_unblocks).retain(|p| !blocked.contains_key(p));
    }
    let want: Vec<String> = crate::sys::lock(&app.unenforced_blocks).iter().cloned().collect();
    for path in want {
        if w.block(&path).is_ok() {
            crate::sys::lock(&app.unenforced_blocks).remove(&path);
            app.store.log_line(&format!("block enforced on retry: {path}"));
        }
    }
    let pending: Vec<String> = crate::sys::lock(&app.pending_unblocks).iter().cloned().collect();
    for path in pending {
        if w.unblock(&path).is_ok() {
            crate::sys::lock(&app.pending_unblocks).remove(&path);
            app.store.log_line(&format!("filter removed on retry: {path}"));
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
        app.store.log_line("filter engine unavailable at startup; saved blocks not re-asserted");
        let blocked: Vec<String> = crate::sys::lock(&app.state).blocked.keys().cloned().collect();
        crate::sys::lock(&app.unenforced_blocks).extend(blocked);
    }
    // Re-assert persisted blocks; sweep anything orphaned first.
    // A rule Windows refuses is kept and retried, never deleted:
    // honesty about enforcement must not cost the user's rule.
    if let Some(w) = &wfp {
        let blocked: Vec<String> = crate::sys::lock(&app.state).blocked.keys().cloned().collect();
        w.sweep_except(&blocked);
        let mut failed = 0usize;
        for path in blocked {
            if let Err(e) = w.block(&path) {
                app.store.log_line(&format!("block restore failed for {path}: {e}"));
                crate::sys::lock(&app.unenforced_blocks).insert(path);
                failed += 1;
            }
        }
        if failed > 0 {
            *crate::sys::lock(&app.notice) = Some(format!(
                "{failed} saved Block rule(s) could not be enforced yet. They are kept and Airo keeps retrying."
            ));
        }
    }
    loop {
        let cmd = match crate::sys::lock(&app.rx).as_ref().map(|r| r.recv_timeout(std::time::Duration::from_secs(30))) {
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
                        if on { w.block(&path) } else { w.unblock(&path) }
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
                            let n = tables::reset_tcp_of(&path);
                            if n > 0 {
                                app.store.log_line(&format!("reset {n} open connection(s) of {path}"));
                            }
                        }
                    }
                    Err(e) => {
                        app.store.log_line(&format!("block change failed: {e}"));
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
                app.store.log_line(&format!("killed {n} process(es) of {path}"));
            }
            Cmd::Focus(on) => {
                crate::sys::lock(&app.state).settings.focus = on;
                persist_state(&app);
            }
            Cmd::Guard(on) => {
                crate::sys::lock(&app.state).settings.guard = on;
                persist_state(&app);
            }
            Cmd::Tray(on) => {
                crate::sys::lock(&app.state).settings.tray = on;
                persist_state(&app);
            }
            Cmd::LimitRate(kb) => {
                crate::sys::lock(&app.state).settings.limit_kb = kb.clamp(10, 100_000);
                persist_state(&app);
            }
            Cmd::AppLimit(path, kb) => {
                let mut st = crate::sys::lock(&app.state);
                if kb == 0 {
                    st.limits.remove(&path);
                } else {
                    st.limits.insert(path, kb.clamp(10, 100_000));
                }
                drop(st);
                persist_state(&app);
            }
            Cmd::Zoom(pct) => {
                crate::sys::lock(&app.state).settings.zoom = pct.clamp(80, 200);
                persist_state(&app);
            }
            Cmd::Tweak(id, on) => {
                app.store.log_line(&format!("tweak {id:?} -> {on}"));
                let guid = app.adapter_guid();
                crate::sys::lock(&app.tweaks).set(id, on, guid.as_deref());
                let rows = crate::sys::lock(&app.tweaks).rows.clone();
                if let Some(r) = rows.iter().find(|r| r.id == id) {
                    app.store.log_line(&format!("tweak {id:?} = {:?} {}", r.phase, r.detail));
                }
            }
            Cmd::RemoveAll => {
                if let Some(w) = &wfp {
                    w.sweep();
                }
                crate::sys::lock(&app.unenforced_blocks).clear();
                crate::sys::lock(&app.pending_unblocks).clear();
                let mut st = crate::sys::lock(&app.state);
                st.modes.clear();
                st.blocked.clear();
                st.limits.clear();
                st.schedules.clear();
                st.settings.focus = false;
                st.settings.profile.clear();
                drop(st);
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
                app.store.log_line(&format!("rate engine unavailable, rules kept: {reason}"));
            }
            Cmd::SaveProfile(name) => {
                let name = name.trim().to_string();
                if name.is_empty() {
                    continue;
                }
                let mut st = crate::sys::lock(&app.state);
                let p = st.capture(&name);
                st.profiles.retain(|x| x.name != name);
                st.profiles.push(p);
                st.settings.profile = name;
                drop(st);
                persist_state(&app);
            }
            Cmd::ApplyProfile(name) => {
                let mut st = crate::sys::lock(&app.state);
                if let Some(p) = st.profiles.iter().find(|p| p.name == name).cloned() {
                    st.apply_profile(&p);
                    drop(st);
                    // Blocks are firewall state, not just a list:
                    // reconcile the filters with the profile, and
                    // never leave a Block saved that the firewall
                    // refused — the row would read Blocked while
                    // traffic flows.
                    let want: Vec<String> = crate::sys::lock(&app.state).blocked.keys().cloned().collect();
                    let mut failed = 0usize;
                    match &wfp {
                        Some(w) => {
                            w.sweep_except(&want);
                            crate::sys::lock(&app.pending_unblocks).clear();
                            crate::sys::lock(&app.unenforced_blocks).retain(|p| want.contains(p));
                            for path in &want {
                                if let Err(e) = w.block(path) {
                                    app.store.log_line(&format!("profile block failed for {path}: {e}"));
                                    crate::sys::lock(&app.unenforced_blocks).insert(path.clone());
                                    failed += 1;
                                } else {
                                    crate::sys::lock(&app.unenforced_blocks).remove(path);
                                }
                            }
                        }
                        None => {
                            crate::sys::lock(&app.unenforced_blocks).retain(|p| want.contains(p));
                            crate::sys::lock(&app.unenforced_blocks).extend(want.iter().cloned());
                            crate::sys::lock(&app.pending_unblocks).retain(|p| !want.contains(p));
                            if !want.is_empty() {
                                *crate::sys::lock(&app.notice) = Some(
                                    "Profile applied, but the filter engine is unavailable: its Block rules are saved, not enforced.".into(),
                                );
                            }
                        }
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
                st.profiles.retain(|p| p.name != name);
                if st.settings.profile == name {
                    st.settings.profile.clear();
                }
                drop(st);
                persist_state(&app);
            }
            Cmd::SetSchedule(sc) => {
                let mut st = crate::sys::lock(&app.state);
                st.schedules.retain(|s| s.path != sc.path);
                st.schedules.push(sc);
                drop(st);
                persist_state(&app);
            }
            Cmd::ClearSchedule(path) => {
                let mut st = crate::sys::lock(&app.state);
                st.schedules.retain(|s| s.path != path);
                drop(st);
                persist_state(&app);
            }
            Cmd::AutoBoost(on) => {
                // Auto-boost is an overlay on the effective modes;
                // it writes no saved rule, so toggling it leaves
                // nothing behind to take back.
                crate::sys::lock(&app.state).settings.autoboost = on;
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
                        *crate::sys::lock(&app.notice) = Some(format!("Usage exported to {}", p.display()));
                        app.store.log_line(&format!("usage exported to {}", p.display()));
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
    let adapters = tables::adapters();
    tables::default_adapter(&adapters).map(|a| a.guid.clone())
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
