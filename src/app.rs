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
    Zoom(u32),
    Tweak(TweakId, bool),
    RemoveAll,
    EngineDown,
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
    /// The physical adapter's GUID, resolved once and cached:
    /// it cannot change mid-session, and re-resolving after an
    /// adapter restart races the adapter coming back.
    pub adapter_guid: Mutex<Option<String>>,
    pub tx: Mutex<std::sync::mpsc::Sender<Cmd>>,
    pub rx: Mutex<Option<std::sync::mpsc::Receiver<Cmd>>>,
}

impl App {
    pub fn new() -> Arc<Self> {
        let store = Arc::new(persist::Store::new());
        let state = Arc::new(Mutex::new(
            store.read("airo.cfg").map(|t| crate::core::settings::parse(&t)).unwrap_or_default(),
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let tw = tweaks::Tweaks::new(store.clone());
        let tweak_rows = tw.shared_rows.clone();
        let tweaks = Arc::new(Mutex::new(tw));
        Arc::new(Self {
            store,
            state,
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
            adapter_guid: Mutex::new(None),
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

/// The control thread: every system mutation happens here, one
/// at a time, verified, then persisted.
pub fn control_loop(app: Arc<App>) {
    let rx = crate::sys::lock(&app.rx).take();
    let rx = match rx {
        Some(r) => r,
        None => return,
    };
    let wfp = wfp::Wfp::open().ok();
    if wfp.is_none() {
        // The rows will still show Blocked from the saved
        // state; the log is where the truth lives.
        app.store.log_line("filter engine unavailable at startup; saved blocks not re-asserted");
    }
    // Re-assert persisted blocks; sweep anything orphaned first.
    if let Some(w) = &wfp {
        let blocked: Vec<String> = crate::sys::lock(&app.state).blocked.keys().cloned().collect();
        w.sweep_except(&blocked);
        for path in blocked {
            if let Err(e) = w.block(&path) {
                app.store.log_line(&format!("block restore failed for {path}: {e}"));
                crate::sys::lock(&app.state).blocked.remove(&path);
            }
        }
        persist_state(&app);
    }
    while let Ok(cmd) = rx.recv() {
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
                drop(st);
                persist_state(&app);
            }
            Cmd::Block(path, on) => {
                let ok = match &wfp {
                    Some(w) => {
                        if on { w.block(&path) } else { w.unblock(&path) }
                    }
                    None => Err("filter engine unavailable".into()),
                };
                match ok {
                    Ok(()) => {
                        if on {
                            let n = tables::reset_tcp_of(&path);
                            if n > 0 {
                                app.store.log_line(&format!("reset {n} open connection(s) of {path}"));
                            }
                        }
                        let mut st = crate::sys::lock(&app.state);
                        if on {
                            st.blocked.insert(path, ());
                        } else {
                            st.blocked.remove(&path);
                        }
                        drop(st);
                        persist_state(&app);
                    }
                    Err(e) => app.store.log_line(&format!("block change failed: {e}")),
                }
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
                let mut st = crate::sys::lock(&app.state);
                st.modes.clear();
                st.blocked.clear();
                st.settings.focus = false;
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
            Cmd::Quit => break,
        }
    }
}

pub fn default_adapter_guid() -> Option<String> {
    let adapters = tables::adapters();
    tables::default_adapter(&adapters).map(|a| a.guid.clone())
}

pub fn persist_state(app: &App) {
    let st = crate::sys::lock(&app.state);
    let text = crate::core::settings::serialize(&st);
    drop(st);
    if let Err(e) = app.store.write("airo.cfg", &text) {
        app.store.log_line(&format!("settings save failed: {e}"));
    }
}

