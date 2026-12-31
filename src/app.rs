//! App wiring: the shared state, the command channel, and the
//! single control thread that performs every Windows change,
//! verifies it, and persists the result.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::core::settings::{Mode, SortKey, State};
use crate::core::update::{self, Release};
use crate::model::{LatencySnap, Snapshot, TweakId};
use crate::sys::engine::EngineShared;
use crate::sys::{dns, etw, persist, proc, tables, tweaks, updater, wfp};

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
    /// Automatic update checks on/off (the ⋯ menu toggle).
    UpdateCheck(bool),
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

/// Where the update flow stands, for the banner, the badge
/// and the update dialog. One phase at a time; the dialog is
/// only a view of this.
#[derive(Clone, Debug)]
pub enum UpdatePhase {
    Idle,
    Checking,
    Available {
        release: Release,
        manual: bool,
    },
    UpToDate,
    Failed {
        message: String,
        release: Option<Release>,
        /// Whether offering Install again could change
        /// anything (network yes; no asset / no checksum /
        /// read-only folder no).
        retryable: bool,
    },
    Downloading {
        release: Release,
        done: u64,
        total: u64,
    },
    Verifying {
        release: Release,
    },
    Installing {
        release: Release,
    },
}

impl UpdatePhase {
    pub fn busy(&self) -> bool {
        matches!(
            self,
            UpdatePhase::Checking
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Verifying { .. }
                | UpdatePhase::Installing { .. }
        )
    }

    /// The waiting release, when one is on offer or in flight.
    pub fn release(&self) -> Option<&Release> {
        match self {
            UpdatePhase::Available { release, .. }
            | UpdatePhase::Downloading { release, .. }
            | UpdatePhase::Verifying { release }
            | UpdatePhase::Installing { release } => Some(release),
            UpdatePhase::Failed { release, .. } => release.as_ref(),
            _ => None,
        }
    }
}

pub struct UpdateUi {
    pub phase: UpdatePhase,
    /// Version the user put off with Later this run: banner
    /// hidden until next launch, badge stays. The persisted
    /// copy lives in settings and drives the next launch's
    /// throttle bypass.
    pub later_version: String,
    /// Version rolled back from; never offered again.
    pub blocked_version: String,
    /// The waiting offer a re-check replaced with Checking,
    /// restored if the check is cancelled or fails: a stale
    /// offer is refreshed, never lost to a failed refresh.
    pub resume_phase: Option<UpdatePhase>,
}

/// High bit of `install_close_gen` once the window handler
/// has claimed the install close (CAS token -> token|bit).
/// The abort path claims by CAS token -> 0 instead, so
/// exactly one of {window closes, install aborts} wins: a
/// close landing just after the abort watch timed out used
/// to race the abort's staged-discard/phase-Failed, and
/// main then shut down with nothing staged, no install and
/// no relaunch — the app simply vanished.
pub const INSTALL_CLOSE_CLAIMED: u64 = 1 << 63;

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
    /// Over-cap rule count last warned about on save, so the
    /// warning repeats only when the count changes.
    pub overcap_warned: std::sync::atomic::AtomicUsize,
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
    /// Blocked paths whose open connections could not be reset
    /// yet; retried on the block cadence until proven.
    pub pending_resets: Mutex<std::collections::HashSet<String>>,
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
    pub update: Mutex<UpdateUi>,
    /// Cancels the update check or download in flight. Each
    /// flow gets its own token: cancelling one flow can never
    /// be undone by the next flow resetting a shared flag
    /// while the old worker is still reading it.
    pub update_cancel: Mutex<Arc<AtomicBool>>,
    /// First healthy-proof observation: (sampler sequence,
    /// when), taken only while the window was live. Proof
    /// needs the sampler advancing across a real interval
    /// from here.
    pub health_baseline: Mutex<Option<(u64, std::time::Instant)>>,
    /// Generation of the current check/download flow. Cancel,
    /// quit and each new flow bump it; a thread from an older
    /// generation can never stage, install or overwrite the
    /// phase, however its race with the cancel flag lands.
    pub update_gen: std::sync::atomic::AtomicU64,
    /// Install-close token: nonzero while the update thread
    /// has asked the window to close for the swap. WM_CLOSE
    /// carrying this token claims it (INSTALL_CLOSE_CLAIMED)
    /// and closes for real; the abort path claims it back
    /// to 0, and whichever CAS lands first decides. A stale
    /// token (close aborted) is ignored, and nothing stops
    /// before the close is confirmed.
    pub install_close_gen: std::sync::atomic::AtomicU64,
    /// The window is gone (WM_DESTROY seen).
    pub window_gone: AtomicBool,
    /// The window closed because the user quit or the
    /// install asked it to — not because it died. Only a
    /// clean close lets the shutdown healthy-proof confirm
    /// a swapped-in copy; a dead window never confirms.
    pub window_closed_cleanly: AtomicBool,
    /// Set once main has decided to install/relaunch (or a
    /// bounded restore timed out and it proceeds anyway):
    /// no thread of this copy may write state, apply a
    /// tweak, or remove a filter after that, or a wedged
    /// worker finishing late overwrites the new copy's
    /// config and undoes its heal. Shared with Tweaks, whose
    /// restore-point writes obey the same seal.
    pub shutdown_sealed: Arc<AtomicBool>,
    /// A downloaded, verified update waiting for the shutdown
    /// path to swap it in (engine stopped, tweaks restored).
    pub update_staged: Mutex<Option<updater::Staged>>,
    /// The main window, once it exists (0 before). The update
    /// thread posts the close that starts the install.
    pub hwnd: std::sync::atomic::AtomicUsize,
    pub tx: Mutex<std::sync::mpsc::Sender<Cmd>>,
    pub rx: Mutex<Option<std::sync::mpsc::Receiver<Cmd>>>,
}

impl App {
    pub fn new() -> Arc<Self> {
        let store = Arc::new(persist::Store::new());
        let (mut state, note) = persist::load_config(&store);
        let usage = persist::load_usage(&store);
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown_sealed = Arc::new(AtomicBool::new(false));
        let tw = tweaks::Tweaks::new(store.clone(), shutdown_sealed.clone());
        let tweak_rows = tw.shared_rows.clone();
        let tweaks = Arc::new(Mutex::new(tw));
        // Restore the waiting offer saved last run, so the
        // banner returns on this launch with no network and
        // Later's "next time Airo opens" is kept even inside
        // the check throttle and with automatic checks off.
        // The verdict is judged again here: a version dismissed
        // or rolled back since, or no longer newer, is dropped
        // with its Later.
        let blocked_version = updater::blocked_version();
        let mut phase = UpdatePhase::Idle;
        let mut later_spent = false;
        if let Some(offer) = updater::load_waiting_offer() {
            let later_matches =
                update::versions_equal(&state.settings.update_later, &offer.release.version);
            match update::check_verdict_kind(
                &offer.release,
                updater::current_version(),
                &blocked_version,
                &state.settings.update_dismissed,
                offer.manual,
            ) {
                update::CheckVerdict::Offer => {
                    phase = UpdatePhase::Available {
                        release: offer.release,
                        manual: offer.manual || later_matches,
                    };
                    later_spent = later_matches;
                }
                update::CheckVerdict::NotOffered(_) => {
                    updater::clear_waiting_offer();
                    later_spent = later_matches;
                }
            }
        }
        // A Later that names the dismissed or blocked version
        // can never be re-offered; it must not bypass the
        // throttle on every launch forever.
        if !state.settings.update_later.is_empty()
            && (update::versions_equal(
                &state.settings.update_later,
                &state.settings.update_dismissed,
            ) || update::versions_equal(&state.settings.update_later, &blocked_version)
                || update::versions_equal(&state.settings.update_later, updater::current_version()))
        {
            later_spent = true;
        }
        if later_spent {
            state.settings.update_later.clear();
        }
        let app = Arc::new(Self {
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
            overcap_warned: std::sync::atomic::AtomicUsize::new(0),
            adapter_guid: Mutex::new(None),
            filter_error: Mutex::new(None),
            unenforced_blocks: Mutex::new(Default::default()),
            pending_unblocks: Mutex::new(Default::default()),
            pending_resets: Mutex::new(Default::default()),
            usage: Mutex::new(usage),
            tz_offset_min: Mutex::new(local_offset_minutes()),
            notice: Mutex::new(note),
            update: Mutex::new(UpdateUi {
                phase,
                later_version: String::new(),
                blocked_version,
                resume_phase: None,
            }),
            update_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
            health_baseline: Mutex::new(None),
            update_gen: std::sync::atomic::AtomicU64::new(0),
            install_close_gen: std::sync::atomic::AtomicU64::new(0),
            window_gone: AtomicBool::new(false),
            window_closed_cleanly: AtomicBool::new(false),
            shutdown_sealed,
            update_staged: Mutex::new(None),
            hwnd: std::sync::atomic::AtomicUsize::new(0),
            tx: Mutex::new(tx),
            rx: Mutex::new(Some(rx)),
        });
        if later_spent {
            persist_state(&app);
        }
        app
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
        // With no Block rules saved there is nothing being
        // left unenforced: say Block is unavailable, not
        // that saved rules may not be enforced.
        let has_blocked = !crate::sys::lock(&app.state).blocked.is_empty();
        *crate::sys::lock(&app.filter_error) = Some(
            if has_blocked {
                "The firewall filter engine connection was lost, so saved Block rules may not be enforced right now. Airo keeps retrying."
            } else {
                "Block is unavailable right now: the firewall filter engine connection was lost. Airo keeps retrying."
            }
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
        crate::sys::lock(&app.pending_resets).remove(path);
    } else if n < 0 {
        app.store.log_line(&format!(
            "could not reset open connection(s) of {path} ({}); will retry",
            -n
        ));
        crate::sys::lock(&app.pending_resets).insert(path.to_string());
    } else {
        crate::sys::lock(&app.pending_resets).remove(path);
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
        crate::sys::lock(&app.pending_resets).retain(|p| blocked.contains_key(p));
    }
    let resets: Vec<String> = crate::sys::lock(&app.pending_resets)
        .iter()
        .cloned()
        .collect();
    for path in resets {
        reset_blocked(app, &path);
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

/// Pending unblocks still worth attempting: queued removals
/// whose app is not saved Blocked again. Sorted so the log
/// order is stable.
fn unblocks_to_attempt(
    pending: &std::collections::HashSet<String>,
    blocked: &std::collections::HashMap<String, ()>,
) -> Vec<String> {
    let mut paths: Vec<String> = pending
        .iter()
        .filter(|p| !blocked.contains_key(*p))
        .cloned()
        .collect();
    paths.sort();
    paths
}

/// One last attempt to remove queued Block filters before
/// exit. The retry cadence is 30 s; quitting inside it used
/// to leave an allowed app blocked by a persistent filter
/// with no saved rule, until the next launch's sweep — and
/// forever if Airo never launched again. Runs on the control
/// thread's Quit (it owns the engine handle) and again from
/// save_and_restore when anything is still queued (session
/// end, or a control thread that never drained). Failures
/// stay queued and logged; the next launch sweep is the
/// backstop, never a claim that removal happened.
fn final_pending_unblocks(app: &App, wfp: &mut Option<wfp::Wfp>) {
    if app.shutdown_sealed.load(Ordering::Relaxed) {
        // The new copy owns the filters now; a late removal
        // here would unblock what it just re-asserted. The
        // queue is in-memory only and the rules on disk are
        // what the new copy reconciles from.
        return;
    }
    let pending = {
        let blocked = crate::sys::lock(&app.state).blocked.clone();
        let mut queued = crate::sys::lock(&app.pending_unblocks);
        queued.retain(|p| !blocked.contains_key(p));
        unblocks_to_attempt(&queued, &blocked)
    };
    if pending.is_empty() {
        return;
    }
    if wfp.is_none() {
        *wfp = wfp::Wfp::open().ok();
        if wfp.is_some() {
            *crate::sys::lock(&app.filter_error) = None;
        }
    }
    for path in pending {
        match wfp.as_ref().map(|w| w.unblock(&path)) {
            Some(Ok(())) => {
                crate::sys::lock(&app.pending_unblocks).remove(&path);
                app.store
                    .log_line(&format!("filter removed on exit: {path}"));
            }
            Some(Err(e)) => {
                app.store.log_line(&format!(
                    "filter removal failed on exit for {path}: {e}; it stays queued for the next launch"
                ));
                if wfp_handle_dead(&e) {
                    // Dead handle: drop it; a fresh one is
                    // opened by the save_and_restore attempt.
                    *wfp = None;
                    return;
                }
            }
            None => {
                app.store.log_line(
                    "filter engine unavailable on exit; queued filter removals stay for the next launch",
                );
                return;
            }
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
        // for the whole session. With no Block rules saved
        // the banner must not claim saved rules are going
        // unenforced: Block is simply unavailable.
        let blocked: Vec<String> = crate::sys::lock(&app.state)
            .blocked
            .keys()
            .cloned()
            .collect();
        let why = if blocked.is_empty() {
            "Block is unavailable right now: Windows would not open the firewall filter engine. Airo keeps retrying."
        } else {
            "Windows would not open the firewall filter engine, so saved Block rules are not being enforced right now."
        };
        *crate::sys::lock(&app.filter_error) = Some(why.to_string());
        app.store
            .log_line("filter engine unavailable at startup; saved blocks not re-asserted");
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
    // The retry cadence is a deadline, not an idle timer:
    // a steady command stream (ctrl-wheel zoom alone sends
    // one per notch) restarted the 30 s recv timeout every
    // time, postponing Block enforcement and pending filter
    // removals for as long as commands kept arriving.
    let retry_every = std::time::Duration::from_secs(30);
    let mut retry_at = std::time::Instant::now() + retry_every;
    loop {
        let wait = retry_at.saturating_duration_since(std::time::Instant::now());
        let cmd = match crate::sys::lock(&app.rx)
            .as_ref()
            .map(|r| r.recv_timeout(wait))
        {
            None => break,
            Some(r) => match r {
                Ok(c) => Some(c),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        if std::time::Instant::now() >= retry_at {
            if cmd.is_none() && app.stop.load(Ordering::Relaxed) {
                break;
            }
            // Quit runs at once (its own arm does the final
            // pending-unblock pass), and a sealed shutdown
            // must not re-assert filters over the new copy.
            if !matches!(cmd, Some(Cmd::Quit)) && !app.shutdown_sealed.load(Ordering::Relaxed) {
                retry_blocks(&app, &mut wfp);
            }
            retry_at = std::time::Instant::now() + retry_every;
        }
        let Some(cmd) = cmd else {
            continue;
        };
        // Sealed (install/relaunch decided, or a bounded
        // restore timed out): a wedged control thread that
        // resumes late must not apply queued commands over
        // the new copy — only Quit still ends the loop.
        if app.shutdown_sealed.load(Ordering::Relaxed) && !matches!(cmd, Cmd::Quit) {
            continue;
        }
        // No stop check here: tray Quit sets stop before the
        // window closes, and breaking on it dropped every
        // command still queued ahead of main's Quit — a Block
        // or mode change clicked just before quitting silently
        // never applied and never saved. The channel is FIFO,
        // so Quit itself is the drain barrier: everything the
        // user asked for before it runs first, then Quit ends
        // the loop. Tweak commands are the one exception and
        // check stop in their own arm, because shutdown
        // restores tweaks either way and none may land after
        // the restore. Session end sends no Quit; there the
        // queue drains the same way and the timeout above
        // ends the loop once it is empty.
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
                // The running engine hears about it now, not on
                // the next sampler tick: a manual Block must stop
                // the app's existing traffic at once. Intent is
                // recorded either way, WFP result or not.
                app.engine.publish_block(&path, on);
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
                if app.stop.load(Ordering::Relaxed) {
                    continue;
                }
                app.store.log_line(&format!("tweak {id:?} -> {on}"));
                let guid = app.adapter_guid();
                {
                    let mut t = crate::sys::lock(&app.tweaks);
                    // Re-check under the lock: session end may
                    // have restored while the GUID resolved.
                    if app.stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    t.set(id, on, guid.as_deref());
                }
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
                // The running engine hears now, not next tick:
                // a just-allowed app's packets must not keep
                // dropping for the sampler window.
                for path in &before {
                    app.engine.publish_block(path, false);
                }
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
                            // Removed Block rules queue their
                            // filter removal exactly as RemoveAll
                            // does: with no engine to sweep, an
                            // unqueued removal stranded the app
                            // blocked past quit (the retry orphan
                            // sweep only runs while Airo lives).
                            let queued =
                                crate::core::policy::unblocks_after_sweep(&before, &want, false);
                            let mut pending = crate::sys::lock(&app.pending_unblocks);
                            pending.retain(|p| !want_set.contains(p));
                            pending.extend(queued);
                            drop(pending);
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
                    // Same immediacy as a manual Block: newly
                    // blocked apps stop in the engine now, and
                    // newly allowed ones stop dropping now.
                    for path in &want {
                        app.engine.publish_block(path, true);
                    }
                    for path in &before {
                        if !want_set.contains(path) {
                            app.engine.publish_block(path, false);
                        }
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
            Cmd::UpdateCheck(on) => {
                crate::sys::lock(&app.state).settings.update_check = on;
                persist_state(&app);
            }
            Cmd::Quit => {
                final_pending_unblocks(&app, &mut wfp);
                break;
            }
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
/// Returns tweak-restore failures, one line each; empty is a
/// clean restore.
/// Lock with a bound: Some(guard) when it lands in time,
/// None when another thread still holds it at the deadline.
/// A poisoned lock still yields its guard, like sys::lock.
fn lock_bounded<T>(
    m: &Mutex<T>,
    timeout: std::time::Duration,
) -> Option<std::sync::MutexGuard<'_, T>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

pub fn save_and_restore(app: &App) -> Vec<String> {
    if app.shutdown_sealed.load(Ordering::Relaxed) {
        // Entered late, after the bounded wait gave up and
        // the install/relaunch was decided: the new copy
        // owns state, filters and tweak heal now. Writing
        // or restoring from here overwrites its config.
        return vec!["Game Boost (restore timed out; kept for the next launch)".to_string()];
    }
    // Stop first, before the restore: workers check this
    // inside the tweaks lock, so an in-flight sampler or
    // control command cannot re-apply a tweak or priority
    // after the restore pass has run.
    app.stop.store(true, Ordering::Relaxed);
    if !app.shutdown_sealed.load(Ordering::Relaxed) {
        // Keep today's usage even if the minute timer had not
        // fired: the file is tiny and the user asked for it.
        let u = crate::sys::lock(&app.usage);
        let text = crate::core::usage::serialize(&u);
        drop(u);
        if let Err(e) = persist::save_usage(&app.store, &text) {
            app.store.log_line(&format!("usage save failed: {e}"));
        }
    }
    // Settings first, before anything that can wait: at
    // session end Windows may terminate the process when its
    // budget runs out, and the save must not sit behind the
    // tweaks lock or the restore itself.
    persist_state(app);
    // Queued filter removals get their final attempt here
    // too when the control thread never drained (session
    // end) or its attempt failed. No-op when none are queued,
    // which is the normal quit after the Quit drain.
    final_pending_unblocks(app, &mut None);
    let guid = app.cached_adapter_guid().or_else(default_adapter_guid);
    // Bounded wait for the tweaks lock: a tweak apply in
    // flight (adapter restart) holds it for seconds, and at
    // session end an unbounded wait ate the whole budget —
    // restore and save both lost to the kill. Past the bound
    // the restore points stay on disk and heal next launch,
    // and the failure is reported, never claimed clean.
    let failures = match lock_bounded(&app.tweaks, std::time::Duration::from_secs(3)) {
        // Sealed while waiting for the lock: the new copy
        // heals from the restore points; do not restore
        // over it.
        Some(_) if app.shutdown_sealed.load(Ordering::Relaxed) => {
            vec!["Game Boost (restore timed out; kept for the next launch)".to_string()]
        }
        Some(mut t) => t.restore_everything(guid.as_deref()),
        None => {
            app.store.log_line(
                "Game Boost restore timed out waiting for a tweak still in progress; restore points kept for the next launch",
            );
            vec!["Game Boost (restore timed out; kept for the next launch)".to_string()]
        }
    };
    persist_state(app);
    failures
}

/// Rules the config file will not carry as live rules:
/// serialize drops over-length paths and profile names,
/// parse keeps over-cardinality excess verbatim but
/// unenforced, and a UNC or relative path (an app running
/// from a network share reports one) is written but kept
/// verbatim and unenforced at parse — rule_path is that
/// exact predicate, length cap included. Either way the
/// rule applies now and is gone (or inert) after a restart,
/// which used to happen silently. Counted here, at the one
/// save choke point, so persist_state can say so.
fn over_cap_dropped(st: &State) -> usize {
    use crate::core::settings::{
        rule_path, MAX_PROFILES, MAX_PROFILE_ENTRIES, MAX_PROFILE_NAME_LEN, MAX_RULES,
        MAX_SCHEDULES,
    };
    let dead = |path: &str| !rule_path(path);
    let mut n = 0usize;
    n += st
        .modes
        .iter()
        .filter(|(p, m)| **m != Mode::Free && dead(p))
        .count();
    n += st.limits.keys().filter(|p| dead(p)).count();
    n += st.blocked.keys().filter(|p| dead(p)).count();
    n += st.schedules.iter().filter(|sc| dead(&sc.path)).count();
    n += st.modes.len().saturating_sub(MAX_RULES);
    n += st.limits.len().saturating_sub(MAX_RULES);
    n += st.blocked.len().saturating_sub(MAX_RULES);
    n += st.schedules.len().saturating_sub(MAX_SCHEDULES);
    n += st.profiles.len().saturating_sub(MAX_PROFILES);
    for p in &st.profiles {
        if p.name.len() > MAX_PROFILE_NAME_LEN {
            n += 1;
            continue;
        }
        n += p
            .modes
            .iter()
            .filter(|(path, m)| *m != Mode::Free && dead(path))
            .count();
        n += p.blocked.iter().filter(|path| dead(path)).count();
        n += p.limits.iter().filter(|(path, _)| dead(path)).count();
        if let Some(schedules) = &p.schedules {
            n += schedules.iter().filter(|sc| dead(&sc.path)).count();
            n += schedules.len().saturating_sub(MAX_PROFILE_ENTRIES);
        }
        n += p.modes.len().saturating_sub(MAX_PROFILE_ENTRIES);
        n += p.blocked.len().saturating_sub(MAX_PROFILE_ENTRIES);
        n += p.limits.len().saturating_sub(MAX_PROFILE_ENTRIES);
    }
    n
}

/// Serializes config writes, and the seal below against
/// them: a persist either lands wholly before the seal or
/// sees it and writes nothing.
static PERSIST_LOCK: Mutex<()> = Mutex::new(());

/// Seal this copy's state writes for good. Called when the
/// install/relaunch decision is made (and when a bounded
/// restore times out and main proceeds anyway): after this,
/// persist_state, queued control commands, pending
/// unblocks and tweak restore-point writes from any wedged
/// thread of this copy are refused, so nothing lands on
/// top of the new copy's state.
pub fn seal_state_writes(app: &App) {
    let _persist = crate::sys::lock(&PERSIST_LOCK);
    app.shutdown_sealed.store(true, Ordering::Relaxed);
}

pub fn persist_state(app: &App) {
    // One mutex across clone + serialize + write: two racing
    // persists must land in clone order, or the slower write
    // of an older clone resurrects what the newer one cleared
    // (a Dismiss or Later coming back). The state lock itself
    // is still dropped before the write, so the atomic write +
    // fsync does not stall the sampler and UI.
    let _persist = crate::sys::lock(&PERSIST_LOCK);
    if app.shutdown_sealed.load(Ordering::Relaxed) {
        return;
    }
    let st = crate::sys::lock(&app.state).clone();
    // Rules serialize/parse will not carry live (over-cap,
    // UNC, relative); say so once per changed count instead
    // of letting the rule vanish on restart without a word.
    let dropped = over_cap_dropped(&st);
    if dropped != app.overcap_warned.swap(dropped, Ordering::Relaxed) && dropped > 0 {
        app.store.log_line(&format!(
            "{dropped} rule(s) cannot be saved as live rules (over the config caps, or a UNC/relative path)"
        ));
        *crate::sys::lock(&app.notice) = Some(format!(
            "{dropped} rule(s) cannot be kept after a restart (too large to save, or a network/relative path). They apply until Airo closes."
        ));
    }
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

// --- Auto-update ---
// Checks and downloads run on their own threads, never on the
// UI or control thread. A check only asks; the download starts
// on the Install click alone; the swap itself happens on the
// shutdown path in main, after the engine has handed its
// packets back and Game Boost tweaks are restored.

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl App {
    fn next_update_gen(&self) -> u64 {
        self.update_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn gen_current(&self, gen: u64) -> bool {
        self.update_gen.load(Ordering::Relaxed) == gen
    }

    /// A fresh cancel token for a new flow. The old flow keeps
    /// its own token, cancelled or not, whatever this flow does.
    fn fresh_cancel(&self) -> Arc<AtomicBool> {
        fresh_cancel_token(&self.update_cancel)
    }

    fn cancel_current(&self) {
        crate::sys::lock(&self.update_cancel).store(true, Ordering::Relaxed);
    }

    /// Clear the saved Later (and, when asked, this run's
    /// banner suppression). Later is spent by an install, a
    /// verdict that no longer offers its version, a dismissal
    /// and a Close on a failed offer — never left to bypass
    /// the throttle on every launch forever.
    fn clear_later(&self, session_too: bool) {
        // Update lock before state lock, the order painting
        // uses, never the reverse.
        if session_too {
            crate::sys::lock(&self.update).later_version.clear();
        }
        let mut changed = false;
        {
            let mut st = crate::sys::lock(&self.state);
            if !st.settings.update_later.is_empty() {
                st.settings.update_later.clear();
                changed = true;
            }
        }
        if changed {
            persist_state(self);
        }
    }

    /// Start an update check unless one is already in flight
    /// (or a download/install owns the flow). A waiting or
    /// failed offer is re-checked the same way: the offer is
    /// held aside and restored if the refresh fails or is
    /// cancelled, replaced when a newer release (or the same
    /// version with a fresh asset) answers. Automatic failure
    /// is silent; a manual check always answers in the dialog,
    /// including "that version was dismissed" — a manual check
    /// never resurrects a dismissed version, but it does
    /// re-offer a rolled-back one: the user asking by hand
    /// outranks the automatic block.
    pub fn check_updates(self: &Arc<Self>, manual: bool) {
        self.check_updates_kind(manual, false);
    }

    fn check_updates_kind(self: &Arc<Self>, manual: bool, later_remind: bool) {
        let (gen, blocked) = {
            let mut ui = crate::sys::lock(&self.update);
            if ui.phase.busy() {
                return;
            }
            // Hold a waiting/failed offer aside for the refresh.
            ui.resume_phase = match &ui.phase {
                UpdatePhase::Available { .. }
                | UpdatePhase::Failed {
                    release: Some(_), ..
                } => Some(ui.phase.clone()),
                _ => None,
            };
            ui.phase = UpdatePhase::Checking;
            (self.next_update_gen(), ui.blocked_version.clone())
        };
        let cancel = self.fresh_cancel();
        // Every check, automatic or manual, starts the 6-hour
        // throttle: a failing check must not retry in a loop.
        // A pre-epoch clock records nothing (auto checks stay
        // off until the clock is sane; see auto_check_due).
        let now = unix_now_secs();
        if now > 0 {
            crate::sys::lock(&self.state).settings.update_last_check = now;
            persist_state(self);
        }
        let dismissed = crate::sys::lock(&self.state)
            .settings
            .update_dismissed
            .clone();
        let app = self.clone();
        std::thread::spawn(move || {
            run_update_worker(&app, gen, || {
                let result = updater::check_latest_kind(&cancel, &blocked, &dismissed, manual);
                if !app.gen_current(gen) {
                    return; // Cancelled or superseded meanwhile.
                }
                // Decide the new phase and the side effects under
                // the lock; run the side effects after dropping it.
                enum Side {
                    None,
                    Offer(Release, bool),
                    NotOffered,
                }
                let (side, log) = {
                    let mut ui = crate::sys::lock(&app.update);
                    if !matches!(ui.phase, UpdatePhase::Checking) {
                        return;
                    }
                    let resume = ui.resume_phase.take();
                    match result {
                        Ok(release) => {
                            let (dismissed, later) = {
                                let st = crate::sys::lock(&app.state);
                                (
                                    st.settings.update_dismissed.clone(),
                                    st.settings.update_later.clone(),
                                )
                            };
                            match update::check_verdict_kind(
                                &release,
                                updater::current_version(),
                                &ui.blocked_version,
                                &dismissed,
                                manual,
                            ) {
                                update::CheckVerdict::Offer => {
                                    let log = format!("update {} is available", release.version);
                                    // The persisted Later is spent by
                                    // this re-offer, unless the user
                                    // put this version off during this
                                    // run: then it still owes a remind
                                    // next launch.
                                    let clear_later = !later.is_empty()
                                        && !update::versions_equal(
                                            &ui.later_version,
                                            &release.version,
                                        );
                                    ui.phase = UpdatePhase::Available {
                                        release: release.clone(),
                                        manual: manual || later_remind,
                                    };
                                    (Side::Offer(release, clear_later), Some(log))
                                }
                                update::CheckVerdict::NotOffered(message) => {
                                    let log = format!(
                                        "update {} not offered: {message}",
                                        release.version
                                    );
                                    // Whatever Later was waiting for
                                    // is no longer offered — including
                                    // when it names this very version
                                    // (dismissed, blocked, no longer
                                    // newer): clear it, session too.
                                    ui.later_version.clear();
                                    ui.phase = if !manual {
                                        UpdatePhase::Idle
                                    } else if message.starts_with("You're up to date") {
                                        UpdatePhase::UpToDate
                                    } else {
                                        UpdatePhase::Failed {
                                            message,
                                            release: None,
                                            retryable: false,
                                        }
                                    };
                                    (Side::NotOffered, Some(log))
                                }
                            }
                        }
                        Err(e) if e == "cancelled" => {
                            ui.phase = resume.unwrap_or(UpdatePhase::Idle);
                            (Side::None, None)
                        }
                        Err(e) => {
                            let log = format!("update check failed: {e}");
                            ui.phase = match (manual, resume) {
                                // A failed refresh keeps the waiting
                                // offer, with the failure shown on it.
                                (true, Some(resume)) => UpdatePhase::Failed {
                                    message: format!("Update check failed: {e}."),
                                    release: resume.release().cloned(),
                                    retryable: true,
                                },
                                (true, None) => UpdatePhase::Failed {
                                    message: format!("Update check failed: {e}."),
                                    release: None,
                                    retryable: false,
                                },
                                (false, Some(resume)) => resume,
                                (false, None) => UpdatePhase::Idle,
                            };
                            (Side::None, Some(log))
                        }
                    }
                };
                if let Some(log) = log {
                    app.store.log_line(&log);
                }
                match side {
                    Side::Offer(release, clear_later) => {
                        updater::save_waiting_offer(&release, now, manual || later_remind);
                        if clear_later {
                            app.clear_later(false);
                        }
                    }
                    Side::NotOffered => {
                        updater::clear_waiting_offer();
                        app.clear_later(false);
                    }
                    Side::None => {}
                }
            });
        });
    }

    /// The Install click: download, verify, stage — then ask
    /// the window to close for real, so main's shutdown path
    /// stops the engine fail-open, restores tweaks, swaps the
    /// exe and relaunches. Nothing stops before the close is
    /// confirmed: if the window cannot close, the staged
    /// update is discarded and the phase says so, with the
    /// engine and tweaks exactly as they were. Nothing here
    /// blocks the UI.
    pub fn install_update(self: &Arc<Self>) {
        let release = {
            let ui = crate::sys::lock(&self.update);
            match &ui.phase {
                UpdatePhase::Available { release, .. } => release.clone(),
                UpdatePhase::Failed {
                    release: Some(release),
                    retryable: true,
                    ..
                } => release.clone(),
                _ => return,
            }
        };
        // The Install click spends any Later: a successful
        // install must not leave a Later bypassing every
        // launch. The saved offer is kept, not cleared: every
        // failure/discard path below re-saves it with a current
        // timestamp, and main clears it only once the swap has
        // actually landed — clearing it here lost the waiting
        // offer on any install-stage failure.
        self.clear_later(true);
        // Refuse before any download when the release cannot
        // install (no checksum, downgrade, rolled back,
        // dismissed). These are not retryable identically.
        let blocked = crate::sys::lock(&self.update).blocked_version.clone();
        let dismissed = crate::sys::lock(&self.state)
            .settings
            .update_dismissed
            .clone();
        if let Err(e) = update::install_guard_kind(
            &release,
            updater::current_version(),
            &blocked,
            &dismissed,
            true,
        )
        .and_then(|()| update::checksum_preflight(&release))
        {
            updater::save_waiting_offer(&release, unix_now_secs(), true);
            crate::sys::lock(&self.update).phase = UpdatePhase::Failed {
                message: e,
                release: Some(release),
                retryable: false,
            };
            return;
        }
        let gen = self.next_update_gen();
        let cancel = self.fresh_cancel();
        let total = release.asset.as_ref().map(|a| a.size).unwrap_or(0);
        crate::sys::lock(&self.update).phase = UpdatePhase::Downloading {
            release: release.clone(),
            done: 0,
            total,
        };
        let app = self.clone();
        std::thread::spawn(move || {
            run_update_worker(&app, gen, || {
                let progress_app = app.clone();
                let progress_release = release.clone();
                let result =
                    updater::download_and_stage(&release, &dismissed, &cancel, &mut |progress| {
                        let mut ui = crate::sys::lock(&progress_app.update);
                        // Generation rechecked under the lock
                        // cancel_update bumps it under: a check
                        // before the lock let a stale callback
                        // overwrite the cancelled phase.
                        if !progress_app.gen_current(gen) {
                            return; // Cancelled: phase already moved.
                        }
                        ui.phase = match progress {
                            updater::Progress::Downloading { done, total } => {
                                UpdatePhase::Downloading {
                                    release: progress_release.clone(),
                                    done,
                                    total,
                                }
                            }
                            updater::Progress::Verifying | updater::Progress::Staged => {
                                UpdatePhase::Verifying {
                                    release: progress_release.clone(),
                                }
                            }
                        };
                    });
                if !app.gen_current(gen) {
                    // Cancel or quit won the race: whatever landed
                    // on disk goes, nothing installs.
                    if let Ok(staged) = result {
                        updater::discard_staged(&staged);
                    }
                    return;
                }
                match result {
                    Ok(staged) => {
                        // Claim Installing atomically: generation
                        // and phase rechecked under the lock
                        // cancel_update bumps/sets under, and
                        // Installing set in the same hold. The
                        // old check-then-persist-then-set let a
                        // cancel (or quit-cancel) landing during
                        // the saves be overwritten — the app
                        // closed and installed anyway. Once
                        // claimed, cancel sees Installing and
                        // rightly refuses.
                        let claimed = {
                            let mut ui = crate::sys::lock(&app.update);
                            if app.gen_current(gen)
                                && matches!(
                                    ui.phase,
                                    UpdatePhase::Downloading { .. } | UpdatePhase::Verifying { .. }
                                )
                            {
                                ui.phase = UpdatePhase::Installing {
                                    release: release.clone(),
                                };
                                true
                            } else {
                                false
                            }
                        };
                        if !claimed {
                            updater::discard_staged(&staged);
                            return;
                        }
                        app.store.log_line(&format!(
                            "update {} downloaded and verified; installing",
                            staged.version
                        ));
                        // Save settings and usage first, before
                        // anything stops.
                        persist_state(&app);
                        {
                            let u = crate::sys::lock(&app.usage);
                            let text = crate::core::usage::serialize(&u);
                            drop(u);
                            let _ = persist::save_usage(&app.store, &text);
                        }
                        *crate::sys::lock(&app.update_staged) = Some(staged);
                        app.close_for_install(gen);
                    }
                    Err(e) if e.message == "cancelled" => {
                        // A cancel that already moved the phase
                        // owns it (and saved the offer); a stale
                        // worker must not overwrite a newer flow.
                        let ours = {
                            let mut ui = crate::sys::lock(&app.update);
                            let ours = app.gen_current(gen);
                            if ours {
                                ui.phase = UpdatePhase::Available {
                                    release: release.clone(),
                                    manual: true,
                                };
                            }
                            ours
                        };
                        if ours {
                            app.store.log_line("update download cancelled");
                            updater::save_waiting_offer(&release, unix_now_secs(), true);
                        }
                    }
                    Err(e) => {
                        let ours = {
                            let mut ui = crate::sys::lock(&app.update);
                            let ours = app.gen_current(gen);
                            if ours {
                                ui.phase = UpdatePhase::Failed {
                                    message: e.message.clone(),
                                    release: Some(release.clone()),
                                    retryable: e.retryable,
                                };
                            }
                            ours
                        };
                        if ours {
                            app.store
                                .log_line(&format!("update download failed: {}", e.message));
                            // Retryable or not, the waiting offer is
                            // re-saved with a current timestamp: the
                            // banner returns next launch instead of the
                            // update vanishing until the next check.
                            updater::save_waiting_offer(&release, unix_now_secs(), true);
                        }
                    }
                }
            });
        });
    }

    /// Ask the window to close for the install swap, and
    /// watch that it does. No worker stops here: main's
    /// shutdown path runs only once the window is really
    /// gone. A missing or hung window aborts the install —
    /// staged update discarded, phase Failed (retryable),
    /// engine and tweaks untouched — instead of stranding a
    /// half-stopped app or installing at a later quit.
    fn close_for_install(self: &Arc<Self>, gen: u64) {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        // `claim` once the token is stored: aborting must win
        // the CAS against the window handler, or the close
        // already landed and main's shutdown owns the staged
        // update — discarding it here left main with nothing
        // to install and nothing to relaunch.
        let abort = |app: &Arc<Self>, why: &str, claim: bool| {
            if claim
                && app
                    .install_close_gen
                    .compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_err()
            {
                return;
            }
            if let Some(staged) = crate::sys::lock(&app.update_staged).take() {
                updater::discard_staged(&staged);
            }
            let release = crate::sys::lock(&app.update).phase.release().cloned();
            app.store
                .log_line(&format!("update install aborted: {why}"));
            if let Some(release) = &release {
                updater::save_waiting_offer(release, unix_now_secs(), true);
            }
            crate::sys::lock(&app.update).phase = UpdatePhase::Failed {
                message: format!(
                    "Airo could not close itself to install the update ({why}), so the downloaded update was discarded. Nothing was stopped or changed; click Install to try again."
                ),
                release,
                retryable: true,
            };
        };
        if hwnd == 0 {
            abort(self, "the window is already gone", false);
            return;
        }
        if self.window_gone.load(Ordering::Relaxed) {
            // The window closed on its own (quit during
            // Installing): main's shutdown owns the staged
            // update exactly as if our close had landed.
            return;
        }
        self.install_close_gen.store(gen, Ordering::Relaxed);
        let posted = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                hwnd as *mut _,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                gen as usize,
                0,
            )
        };
        if posted == 0 {
            abort(self, "the close request could not be posted", true);
            return;
        }
        // Bounded watch: the close must land promptly.
        for _ in 0..100 {
            if self.window_gone.load(Ordering::Relaxed) {
                return; // Main's shutdown path owns it now.
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !self.window_gone.load(Ordering::Relaxed) {
            abort(self, "the window did not close", true);
        }
    }

    /// Cancel a check or download: immediate state change,
    /// generation bumped so the worker thread can never
    /// stage or install after this, whatever it was doing.
    /// Installing is not cancellable here — the swap close
    /// is already in flight.
    pub fn cancel_update(&self) {
        let mut save_offer: Option<Release> = None;
        {
            let mut ui = crate::sys::lock(&self.update);
            match &ui.phase {
                UpdatePhase::Checking => {
                    self.next_update_gen();
                    self.cancel_current();
                    // A cancelled refresh restores the waiting
                    // offer it replaced.
                    ui.phase = ui.resume_phase.take().unwrap_or(UpdatePhase::Idle);
                }
                UpdatePhase::Downloading { release, .. } | UpdatePhase::Verifying { release } => {
                    let release = release.clone();
                    self.next_update_gen();
                    self.cancel_current();
                    save_offer = Some(release.clone());
                    ui.phase = UpdatePhase::Available {
                        release,
                        manual: true,
                    };
                }
                _ => {}
            }
        }
        if let Some(release) = save_offer {
            updater::save_waiting_offer(&release, unix_now_secs(), true);
        }
    }

    /// Quit during a check/download is deterministic: cancel
    /// it, discard anything staged, and let shutdown proceed
    /// with nothing to install. An install already closing
    /// for the swap is left to finish.
    pub fn cancel_update_for_quit(&self) {
        let installing = matches!(
            crate::sys::lock(&self.update).phase,
            UpdatePhase::Installing { .. }
        );
        if installing {
            return;
        }
        self.cancel_update();
        if let Some(staged) = crate::sys::lock(&self.update_staged).take() {
            updater::discard_staged(&staged);
        }
    }

    /// Later and Close share one dialog action; this decides
    /// which it was. Later is only the Later button: a waiting
    /// installable offer, or a retryable failure. Every other
    /// Close (a failure that cannot retry, an offer that
    /// cannot install, up to date) must not stick a Later that
    /// would bypass the throttle on every launch.
    /// The banner's ✕: put this version off until next
    /// launch, installable or not. A release that cannot
    /// install (no checksum, implausible size) still banners;
    /// its ✕ must work, or only the dialog's permanent
    /// Dismiss could clear it.
    pub fn banner_later(&self) {
        let version = {
            let mut ui = crate::sys::lock(&self.update);
            match &ui.phase {
                UpdatePhase::Available { release, .. } => {
                    let version = update::canonical_version(&release.version)
                        .unwrap_or_else(|| release.version.clone());
                    ui.later_version = version.clone();
                    Some(version)
                }
                _ => None,
            }
        };
        if let Some(version) = version {
            crate::sys::lock(&self.state).settings.update_later = version;
            persist_state(self);
        }
    }

    pub fn later_update(&self) {
        enum Act {
            Later(String),
            CloseClearLater,
            CloseClearLaterAndOffer,
            Nothing,
        }
        let act = {
            let mut ui = crate::sys::lock(&self.update);
            match &ui.phase {
                UpdatePhase::Available { release, .. }
                    if update::checksum_preflight(release).is_ok() =>
                {
                    let version = update::canonical_version(&release.version)
                        .unwrap_or_else(|| release.version.clone());
                    ui.later_version = version.clone();
                    Act::Later(version)
                }
                UpdatePhase::Failed {
                    release: Some(release),
                    retryable: true,
                    ..
                } => {
                    let version = update::canonical_version(&release.version)
                        .unwrap_or_else(|| release.version.clone());
                    ui.later_version = version.clone();
                    Act::Later(version)
                }
                UpdatePhase::Failed {
                    release: Some(_), ..
                } => Act::CloseClearLaterAndOffer,
                UpdatePhase::Available { .. } | UpdatePhase::UpToDate => Act::CloseClearLater,
                _ => Act::Nothing,
            }
        };
        match act {
            Act::Later(version) => {
                crate::sys::lock(&self.state).settings.update_later = version;
                persist_state(self);
            }
            Act::CloseClearLater => self.clear_later(true),
            Act::CloseClearLaterAndOffer => {
                self.clear_later(true);
                updater::clear_waiting_offer();
            }
            Act::Nothing => {}
        }
    }

    /// Dismiss: saved, and final for that version — phase
    /// cleared so banner, badge, menu offer and Install are
    /// all gone; a manual check only reports the dismissal.
    /// Phase-guarded to a waiting/failed offer (Later already
    /// is): mid-download the worker would install the
    /// dismissed version anyway.
    pub fn dismiss_update(&self) {
        let version = {
            let mut ui = crate::sys::lock(&self.update);
            let version = if phase_dismissible(&ui.phase) {
                ui.phase.release().map(|r| {
                    update::canonical_version(&r.version).unwrap_or_else(|| r.version.clone())
                })
            } else {
                None
            };
            if version.is_some() {
                ui.phase = UpdatePhase::Idle;
                ui.later_version.clear();
                ui.resume_phase = None;
            }
            version
        };
        if let Some(version) = version {
            {
                let mut st = crate::sys::lock(&self.state);
                st.settings.update_dismissed = version;
                st.settings.update_later.clear();
            }
            persist_state(self);
            updater::clear_waiting_offer();
        }
    }

    /// Healthy-start proof for a swapped-in copy: liveness
    /// only — the window is live and the sampler advanced
    /// across at least two seconds since the first
    /// observation. Painted frames are not required and
    /// visibility is irrelevant: a copy hidden to the tray
    /// or minimized before its first paint, or wedged in
    /// paint, is still a working copy, and demanding paint
    /// rolled exactly those back to the old version. A
    /// window that died never confirms; a clean quit before
    /// the two seconds does not either: the attempt stands
    /// and counts toward rollback.
    pub fn healthy_proof(&self) -> bool {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        // A stale nonzero handle is not a window: a copy
        // whose window died kept both the handle and the
        // advancing sampler, and confirmed itself healthy
        // windowless. Live window, or a clean close after a
        // live baseline — nothing else confirms.
        let is_window = hwnd != 0
            && unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd as *mut _) != 0
            };
        if !update::healthy_window_ok(
            hwnd != 0,
            is_window,
            self.window_gone.load(Ordering::Relaxed),
            self.window_closed_cleanly.load(Ordering::Relaxed),
        ) {
            return false;
        }
        let seq = crate::sys::lock(&self.snap).seq;
        if seq == 0 {
            return false;
        }
        let mut baseline = crate::sys::lock(&self.health_baseline);
        match *baseline {
            None => {
                // Baseline only from a live window: a clean
                // close with no baseline proves nothing about
                // how long the copy ran.
                if !is_window {
                    return false;
                }
                *baseline = Some((seq, std::time::Instant::now()));
                false
            }
            Some((first_seq, since)) => {
                update::healthy_proof_met(first_seq, seq, since.elapsed().as_millis() as u64)
            }
        }
    }
}

/// A fresh cancel token installed in the slot; the previous
/// token keeps whatever state its flow left it in.
fn fresh_cancel_token(slot: &Mutex<Arc<AtomicBool>>) -> Arc<AtomicBool> {
    let token = Arc::new(AtomicBool::new(false));
    *crate::sys::lock(slot) = token.clone();
    token
}

/// The phase a panicked update worker leaves behind, or
/// None when the phase needs no rescue. A check panic
/// restores the waiting offer it replaced; a download or
/// install panic becomes a retryable failure carrying the
/// release, so Install can be clicked again. Without this a
/// panic left the phase busy forever: no check, no install,
/// and the automatic loop ineligible for the whole session.
fn phase_after_worker_panic(
    phase: &UpdatePhase,
    resume: Option<UpdatePhase>,
) -> Option<UpdatePhase> {
    match phase {
        UpdatePhase::Checking => Some(resume.unwrap_or(UpdatePhase::Idle)),
        UpdatePhase::Downloading { release, .. }
        | UpdatePhase::Verifying { release }
        | UpdatePhase::Installing { release } => Some(UpdatePhase::Failed {
            message:
                "The update hit an internal fault and stopped. Nothing was installed; click Install to try again."
                    .into(),
            release: Some(release.clone()),
            retryable: true,
        }),
        _ => None,
    }
}

/// Run one update worker body supervised: a panic is caught,
/// counted, logged, and the phase rescued (above) instead of
/// stranding the flow. A superseded generation rescues
/// nothing — its phase already belongs to a newer flow. An
/// Installing phase with the window already gone is main's
/// shutdown path now, so it is left exactly as it stands.
fn run_update_worker(app: &Arc<App>, gen: u64, body: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_ok() {
        return;
    }
    app.thread_restarts.fetch_add(1, Ordering::Relaxed);
    if !app.gen_current(gen) {
        return;
    }
    let rescued = {
        let mut ui = crate::sys::lock(&app.update);
        // Installing with the close claimed by the window
        // (or the window already gone) is main's shutdown:
        // rescuing here would discard the staged update
        // under it. Installing with the token still ours is
        // claimed back to 0 first, so a queued close message
        // is ignored and the window stays for the retry.
        let close_claimed =
            app.install_close_gen.load(Ordering::Relaxed) & INSTALL_CLOSE_CLAIMED != 0;
        let installing = matches!(ui.phase, UpdatePhase::Installing { .. });
        if installing
            && (close_claimed
                || app.window_gone.load(Ordering::Relaxed)
                || (app.install_close_gen.load(Ordering::Relaxed) == gen
                    && app
                        .install_close_gen
                        .compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Relaxed)
                        .is_err()))
        {
            None
        } else {
            let resume = ui.resume_phase.take();
            match phase_after_worker_panic(&ui.phase, resume) {
                Some(phase) => {
                    ui.phase = phase;
                    Some(())
                }
                None => None,
            }
        }
    };
    if rescued.is_some() {
        // A staged download from the faulted flow must not
        // install at a later quit.
        if let Some(staged) = crate::sys::lock(&app.update_staged).take() {
            updater::discard_staged(&staged);
        }
        app.install_close_gen.store(0, Ordering::Relaxed);
        app.store
            .log_line("update worker faulted; the update flow was reset so it can be retried");
    }
}

/// Whether Dismiss may act in this phase: only a waiting or
/// failed offer. During Downloading/Verifying (or Installing)
/// a dismiss would save the dismissal while the worker —
/// already past its install guard — still stages, closes and
/// installs that very version; Cancel is the in-flight exit.
fn phase_dismissible(phase: &UpdatePhase) -> bool {
    matches!(
        phase,
        UpdatePhase::Available { .. }
            | UpdatePhase::Failed {
                release: Some(_),
                ..
            }
    )
}

/// Whether the automatic loop may (re-)check from this phase:
/// idle phases and a waiting or failed offer (refreshed on
/// the throttle), never a flow already in flight.
fn auto_check_eligible(phase: &UpdatePhase) -> bool {
    matches!(
        phase,
        UpdatePhase::Idle
            | UpdatePhase::UpToDate
            | UpdatePhase::Available { .. }
            | UpdatePhase::Failed { .. }
    )
}

/// The automatic check loop: at most once per 6 hours, only
/// while the setting is on, never forcing the window open —
/// a found update waits as banner and badge. A waiting or
/// failed offer is re-checked on the same throttle, so a
/// newer release (or a refreshed asset) replaces a stale
/// offer instead of it sitting forever. A saved Later
/// bypasses the throttle once per launch so the banner
/// returns next time Airo opens, even with automatic checks
/// off: the user explicitly asked to be reminded. Sleeps in
/// short slices so quitting never waits on it.
pub fn spawn_auto_update(app: Arc<App>) {
    std::thread::spawn(move || {
        // Supervised like the other workers: a fault in the
        // loop restarts it instead of ending automatic checks
        // silently for the rest of the session.
        loop {
            let a = app.clone();
            let faulted =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || auto_update_loop(a)))
                    .is_err();
            if app.stop.load(Ordering::Relaxed) {
                return;
            }
            if faulted {
                app.thread_restarts.fetch_add(1, Ordering::Relaxed);
                app.store
                    .log_line("automatic update check loop faulted; restarting it");
            }
            for _ in 0..50 {
                if app.stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    });
}

fn auto_update_loop(app: Arc<App>) {
    let mut later_bypass_used = false;
    loop {
        if app.stop.load(Ordering::Relaxed) {
            return;
        }
        let (enabled, last, later) = {
            let st = crate::sys::lock(&app.state);
            (
                st.settings.update_check,
                st.settings.update_last_check,
                st.settings.update_later.clone(),
            )
        };
        let (eligible, waiting_version) = {
            let ui = crate::sys::lock(&app.update);
            (
                auto_check_eligible(&ui.phase),
                ui.phase.release().map(|r| r.version.clone()),
            )
        };
        let mut later_due = !later.is_empty() && !later_bypass_used;
        if later_due && waiting_version.is_some() {
            // An offer is already waiting this run (restored
            // at launch, or put off with Later just now):
            // the remind has happened or is the user's own
            // choice this run, so no bypass check fires.
            later_bypass_used = true;
            later_due = false;
            if !update::versions_equal(waiting_version.as_deref().unwrap_or(""), &later) {
                app.clear_later(false);
            }
        }
        let due = enabled && update::auto_check_due(unix_now_secs(), last);
        if eligible && (later_due || due) {
            if later_due {
                later_bypass_used = true;
            }
            app.check_updates_kind(false, later_due);
        }
        for _ in 0..60 {
            if app.stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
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
    fn cancel_token_is_per_generation() {
        let slot = Mutex::new(Arc::new(AtomicBool::new(false)));
        let first = fresh_cancel_token(&slot);
        // Cancel the first flow, then start a second: the old
        // worker's token stays cancelled, the new one is live.
        first.store(true, Ordering::Relaxed);
        let second = fresh_cancel_token(&slot);
        assert!(first.load(Ordering::Relaxed), "old worker stays cancelled");
        assert!(!second.load(Ordering::Relaxed), "new flow runs");
        // Cancelling through the slot hits only the current flow.
        crate::sys::lock(&slot).store(true, Ordering::Relaxed);
        assert!(second.load(Ordering::Relaxed));
    }

    #[test]
    fn auto_check_eligible_phases_exact() {
        let release = Release {
            version: "0.5.0".into(),
            notes: String::new(),
            html_url: String::new(),
            asset: None,
            draft: false,
            prerelease: false,
            checksum_error: None,
        };
        // Idle and waiting/failed offers re-check on the throttle.
        assert!(auto_check_eligible(&UpdatePhase::Idle));
        assert!(auto_check_eligible(&UpdatePhase::UpToDate));
        assert!(auto_check_eligible(&UpdatePhase::Available {
            release: release.clone(),
            manual: false,
        }));
        assert!(auto_check_eligible(&UpdatePhase::Failed {
            message: "x".into(),
            release: Some(release.clone()),
            retryable: true,
        }));
        assert!(auto_check_eligible(&UpdatePhase::Failed {
            message: "x".into(),
            release: None,
            retryable: false,
        }));
        // A flow in flight is never re-checked over itself.
        assert!(!auto_check_eligible(&UpdatePhase::Checking));
        assert!(!auto_check_eligible(&UpdatePhase::Downloading {
            release: release.clone(),
            done: 0,
            total: 1,
        }));
        assert!(!auto_check_eligible(&UpdatePhase::Verifying {
            release: release.clone()
        }));
        assert!(!auto_check_eligible(&UpdatePhase::Installing { release }));
    }

    #[test]
    fn dismiss_only_from_waiting_or_failed() {
        let release = Release {
            version: "0.5.0".into(),
            notes: String::new(),
            html_url: String::new(),
            asset: None,
            draft: false,
            prerelease: false,
            checksum_error: None,
        };
        assert!(phase_dismissible(&UpdatePhase::Available {
            release: release.clone(),
            manual: false,
        }));
        assert!(phase_dismissible(&UpdatePhase::Failed {
            message: "x".into(),
            release: Some(release.clone()),
            retryable: true,
        }));
        // In flight, Dismiss must not act: the worker would
        // install the dismissed version anyway.
        assert!(!phase_dismissible(&UpdatePhase::Downloading {
            release: release.clone(),
            done: 0,
            total: 1,
        }));
        assert!(!phase_dismissible(&UpdatePhase::Verifying {
            release: release.clone()
        }));
        assert!(!phase_dismissible(&UpdatePhase::Installing { release }));
        assert!(!phase_dismissible(&UpdatePhase::Checking));
        assert!(!phase_dismissible(&UpdatePhase::Idle));
        assert!(!phase_dismissible(&UpdatePhase::Failed {
            message: "x".into(),
            release: None,
            retryable: false,
        }));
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

    #[test]
    fn final_unblocks_skip_apps_blocked_again() {
        let pending: std::collections::HashSet<String> =
            ["c:\\b.exe".into(), "c:\\a.exe".into(), "c:\\c.exe".into()]
                .into_iter()
                .collect();
        let mut blocked = std::collections::HashMap::new();
        blocked.insert("c:\\b.exe".to_string(), ());
        // Sorted, and the re-blocked app is never unblocked
        // by the exit attempt.
        assert_eq!(
            unblocks_to_attempt(&pending, &blocked),
            vec!["c:\\a.exe".to_string(), "c:\\c.exe".to_string()]
        );
        assert!(unblocks_to_attempt(&Default::default(), &blocked).is_empty());
    }

    #[test]
    fn bounded_lock_gives_up_instead_of_hanging() {
        let m = Mutex::new(1u32);
        // Free lock lands at once.
        assert_eq!(
            *lock_bounded(&m, std::time::Duration::from_secs(1)).unwrap(),
            1
        );
        // Held lock: None at the bound, not a hang — the
        // session-end tweaks wait depends on this.
        let _held = m.lock().unwrap();
        let started = std::time::Instant::now();
        assert!(lock_bounded(&m, std::time::Duration::from_millis(50)).is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn over_cap_rules_are_counted_not_silent() {
        use crate::core::settings::MAX_PATH_LEN;
        let mut st = State::default();
        assert_eq!(over_cap_dropped(&st), 0);
        st.modes.insert("c:\\ok.exe".into(), Mode::Boost);
        assert_eq!(over_cap_dropped(&st), 0);
        let long = format!("c:\\{}.exe", "a".repeat(MAX_PATH_LEN));
        st.modes.insert(long.clone(), Mode::Boost);
        st.blocked.insert(long, ());
        assert_eq!(over_cap_dropped(&st), 2);
        // A Free entry is not written anyway; it is not a
        // dropped rule.
        let long2 = format!("c:\\{}.exe", "b".repeat(MAX_PATH_LEN));
        st.modes.insert(long2, Mode::Free);
        assert_eq!(over_cap_dropped(&st), 2);
        // UNC and relative paths apply live but parse keeps
        // them verbatim and unenforced after a restart:
        // counted, so the warning covers them too. The
        // verbatim drive form stays a live rule.
        st.blocked.insert(r"\\server\share\app.exe".into(), ());
        st.modes.insert("relative.exe".into(), Mode::Limit);
        st.limits.insert(r"c:relative.exe".into(), 100);
        st.modes.insert(r"\\?\c:\ok2.exe".into(), Mode::Boost);
        assert_eq!(over_cap_dropped(&st), 5);
    }

    #[test]
    fn worker_panic_rescues_the_phase() {
        let release = Release {
            version: "0.5.0".into(),
            notes: String::new(),
            html_url: String::new(),
            asset: None,
            draft: false,
            prerelease: false,
            checksum_error: None,
        };
        // Check panic restores the waiting offer, or Idle.
        let resume = UpdatePhase::Available {
            release: release.clone(),
            manual: false,
        };
        assert!(matches!(
            phase_after_worker_panic(&UpdatePhase::Checking, Some(resume)),
            Some(UpdatePhase::Available { .. })
        ));
        assert!(matches!(
            phase_after_worker_panic(&UpdatePhase::Checking, None),
            Some(UpdatePhase::Idle)
        ));
        // Download/install panic: retryable failure with the
        // release, never a busy phase with no worker.
        for phase in [
            UpdatePhase::Downloading {
                release: release.clone(),
                done: 1,
                total: 2,
            },
            UpdatePhase::Verifying {
                release: release.clone(),
            },
            UpdatePhase::Installing {
                release: release.clone(),
            },
        ] {
            assert!(matches!(
                phase_after_worker_panic(&phase, None),
                Some(UpdatePhase::Failed {
                    release: Some(_),
                    retryable: true,
                    ..
                })
            ));
        }
        // Idle phases need no rescue.
        assert!(phase_after_worker_panic(&UpdatePhase::Idle, None).is_none());
        assert!(phase_after_worker_panic(&UpdatePhase::UpToDate, None).is_none());
    }
}
