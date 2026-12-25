//! The rate engine: one packet capture, one scheduler. Boost,
//! Limit and Focus budgets ride the same pacer; Block drops here
//! too while the engine runs. Opens only while a rate policy
//! exists, closes the moment the last one goes.
//!
//! Safety contract, learned the hard way: while the capture is
//! open, every TCP/UDP packet on the machine passes through
//! this code, so the engine must fail OPEN. A stalled loop, a
//! failing send, a full queue — each one ends the session and
//! closes the capture, which hands the network back untouched.
//! Shaping is always optional; connectivity is not.
//!
//! Shape: a reader thread does nothing but blocking receives
//! and hands packets to the scheduler over a channel (on
//! overflow it reinjects at once rather than queue). The
//! scheduler owns the queues and the pacers. No overlapped
//! I/O, no batch buffers, no manual-reset events: the dull
//! pattern is the one that cannot wedge.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::GetLastError;

use crate::core::attrib::{self, FragCache, PortOwner};
use crate::core::pkt;
use crate::core::policy::{
    flush_step, held_step, reader_step, restart_wait, HeldStep, ReaderStep, RestartBackoff,
};
use crate::core::shape::{queue_fits, rescaled_due, wire_len, Lanes, Pacer};
use crate::model::{EngineState, Policy};

use super::driver::{
    self, Api, ADDR_LEN, FLAG_RECV_ONLY, FLAG_SNIFF, LAYER_FLOW, LAYER_NETWORK, PARAM_QUEUE_LENGTH,
    PARAM_QUEUE_SIZE, PARAM_QUEUE_TIME, SHUTDOWN_BOTH, SHUTDOWN_RECV,
};
use super::lock;

/// (proto, v6, local address, local port)
pub type SockKey = (u8, bool, [u8; 16], u16);

/// An app's identity (lowercase exe path), shared rather than
/// copied: the hot path clones one per packet.
pub type AppKey = Arc<str>;

/// The socket table, swapped whole when the sampler rescans.
/// A value of None is a port two apps share: it attributes
/// to neither (see core::attrib::claim_port).
pub type PortMap = Arc<HashMap<SockKey, Option<AppKey>>>;

/// What the engine does with one app's packets.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Rule {
    Drop,
    Boost,
    Cap(u64),
}

/// The policy as a lookup table. Block wins over Boost, Boost over
/// a cap, matching how rules are set (an app has one mode).
fn rules_of(pol: &Policy) -> HashMap<String, Rule> {
    let mut m: HashMap<String, Rule> =
        HashMap::with_capacity(pol.caps.len() + pol.boosted.len() + pol.blocked.len());
    for (p, c) in &pol.caps {
        if *c > 0 {
            m.insert(p.clone(), Rule::Cap(*c));
        }
    }
    for p in &pol.boosted {
        m.insert(p.clone(), Rule::Boost);
    }
    for p in &pol.blocked {
        m.insert(p.clone(), Rule::Drop);
    }
    m
}

pub struct EngineShared {
    pub policy: Mutex<Policy>,
    pub policy_version: AtomicU64,
    /// Policy the running session built its rules from; None
    /// when no session is up. Diagnostics compares saved rules
    /// against this, not against the desired policy.
    pub applied: Mutex<Option<Policy>>,
    pub state: Mutex<EngineState>,
    /// Fallback attribution from the OS tables, versioned so
    /// the scheduler snapshots it instead of locking per packet.
    pub ports: Mutex<(u64, PortMap)>,
    pub ports_version: AtomicU64,
    /// Exact attribution from flow events, versioned so the
    /// scheduler snapshots it instead of locking per packet.
    /// Arc-swapped like the socket table: snapshots (the
    /// scheduler's, the reader's rollback) are pointer
    /// clones, never a whole-map clone on the overloaded
    /// hand-back path. Writers copy on write, once per
    /// flow event, off the packet path.
    pub flows: Mutex<Arc<HashMap<SockKey, Option<AppKey>>>>,
    pub flows_version: AtomicU64,
    /// Bumped by publish_block so a sampler tick that read
    /// the rules before a manual Block cannot publish its
    /// stale policy over the block (see publish_block).
    pub block_version: AtomicU64,
    /// A packet arrived for a port no table claims: the
    /// sampler rescans sockets at once (rate-limited on
    /// both sides) instead of the flow riding unshaped
    /// until the next 2 s scan.
    pub ports_want: AtomicBool,
    ports_want_at: AtomicU64,
    /// A capture handle is open right now. stop_and_wait
    /// polls this; the capture guard clears it on close.
    pub session_live: AtomicBool,
    /// Pacer/lane debt of shapes removed in the last
    /// churn window, across sessions: toggling a rule off
    /// and back on must not grant a fresh burst.
    pub debt: Mutex<HashMap<AppKey, ShapeDebt>>,
    /// First-fragment ports, so later fragments attribute to
    /// the same app. Locked only for fragmented packets,
    /// which are rare next to the whole capture; the reader's
    /// hand-back paths and the scheduler share it, so a
    /// datagram split across both still attributes whole.
    pub frags: Mutex<FragCache>,
    pub wake_m: Mutex<()>,
    pub wake: Condvar,
    pub stop: AtomicBool,
}

impl EngineShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            policy: Mutex::new(Policy::default()),
            policy_version: AtomicU64::new(0),
            applied: Mutex::new(None),
            state: Mutex::new(EngineState::Idle),
            ports: Mutex::new((0, Arc::new(HashMap::new()))),
            ports_version: AtomicU64::new(0),
            flows: Mutex::new(Arc::new(HashMap::new())),
            flows_version: AtomicU64::new(0),
            block_version: AtomicU64::new(0),
            ports_want: AtomicBool::new(false),
            ports_want_at: AtomicU64::new(0),
            session_live: AtomicBool::new(false),
            debt: Mutex::new(HashMap::new()),
            frags: Mutex::new(FragCache::default()),
            wake_m: Mutex::new(()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub fn publish(&self, p: Policy) {
        *lock(&self.policy) = p;
        self.policy_version.fetch_add(1, Ordering::Release);
        let _g = lock(&self.wake_m);
        self.wake.notify_all();
    }

    /// Apply a manual Block (or unblock) to the running
    /// policy at once, preserving caps and boosts: the
    /// sampler only republishes on its tick (2 s hidden),
    /// and a blocked app's held and new packets rode its
    /// authorized flow until then. Block alone never opens
    /// the capture (`any` is unchanged; the firewall owns
    /// block-only enforcement), it only lands in the rules
    /// a running session already applies. The sampler's
    /// next tick rebuilds the same blocked set from state,
    /// and publish_if_block_version stops a tick that read
    /// state before this call from undoing it.
    pub fn publish_block(&self, path: &str, on: bool) {
        {
            let mut pol = lock(&self.policy);
            if on {
                if !pol.blocked.iter().any(|b| b == path) {
                    pol.blocked.push(path.to_string());
                    pol.blocked.sort();
                }
            } else {
                pol.blocked.retain(|b| b != path);
            }
        }
        self.block_version.fetch_add(1, Ordering::Release);
        self.policy_version.fetch_add(1, Ordering::Release);
        let _g = lock(&self.wake_m);
        self.wake.notify_all();
    }

    pub fn block_version(&self) -> u64 {
        self.block_version.load(Ordering::Acquire)
    }

    /// The sampler's publish, guarded: if a manual Block
    /// landed after this tick read the rules, its built
    /// policy is stale in exactly the blocked set, so it
    /// is dropped whole and the next tick (which reads
    /// fresh state) publishes instead. Caps lag one tick;
    /// a block is never undone by a stale tick.
    pub fn publish_if_block_version(&self, p: Policy, seen_block_version: u64) -> bool {
        {
            let mut pol = lock(&self.policy);
            if self.block_version.load(Ordering::Acquire) != seen_block_version {
                return false;
            }
            if *pol == p {
                return false;
            }
            *pol = p;
        }
        self.policy_version.fetch_add(1, Ordering::Release);
        let _g = lock(&self.wake_m);
        self.wake.notify_all();
        true
    }

    /// Ask the sampler for an immediate socket rescan.
    /// Rate-limited here (one ask per 100 ms, atomic only,
    /// no lock on the packet path) and again in the
    /// sampler, so an unknown-port flood cannot turn into
    /// a scan flood. A new flow's first packets are the
    /// ones that matter: without this they passed
    /// unshaped for up to the 2 s scan cadence, and a
    /// short flow could finish inside that window.
    pub fn request_ports_refresh(&self) {
        let now = now_ns();
        let last = self.ports_want_at.load(Ordering::Relaxed);
        if refresh_due(last, now)
            && self
                .ports_want_at
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.ports_want.store(true, Ordering::Release);
        }
    }

    /// Take a pending rescan ask, if any.
    pub fn take_ports_want(&self) -> bool {
        self.ports_want.swap(false, Ordering::AcqRel)
    }

    /// Stop the engine and wait, bounded, for the capture
    /// to close: the session-end path (WM_ENDSESSION) may
    /// be terminated the moment its handler returns, so
    /// held packets must be handed back and the handle
    /// closed before then, not whenever the process dies.
    /// The shaper checks stop every loop (50 ms at most),
    /// flushes held and channel packets (Block exception
    /// kept), joins the reader and closes; this only polls
    /// the guard's live flag, holding no lock, so the
    /// bound is the caller's timeout even if a driver send
    /// wedges. True when no capture is open. Never call
    /// from the engine thread itself.
    pub fn stop_and_wait(&self, timeout: Duration) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        {
            let _g = lock(&self.wake_m);
            self.wake.notify_all();
        }
        let deadline = Instant::now() + timeout;
        while self.session_live.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Swap the socket table whole and announce it: the
    /// version bump comes after the swap, so a scheduler that
    /// sees the new version always finds the new table.
    pub fn publish_ports(&self, map: PortMap) {
        {
            let mut p = lock(&self.ports);
            p.0 += 1;
            p.1 = map;
        }
        self.ports_version.fetch_add(1, Ordering::Release);
    }

    pub fn set_state(&self, s: EngineState) {
        *lock(&self.state) = s;
    }

    /// Roll flow attribution back to empty and announce it,
    /// so the scheduler's next snapshot falls back to the
    /// socket table. Run whenever a flow handle ends: the
    /// driver never replays events from before a handle
    /// opened, so claims a dead session left behind would
    /// otherwise attribute a reused port to its old app
    /// forever (see core::attrib::rollback_flow_table).
    pub fn clear_flows(&self) {
        let mut f = lock(&self.flows);
        if !f.is_empty() {
            *f = Arc::new(HashMap::new());
            drop(f);
            self.flows_version.fetch_add(1, Ordering::Release);
        }
    }

    fn wait_wake(&self, ms: u64) {
        let g = lock(&self.wake_m);
        let _ = self.wake.wait_timeout(g, Duration::from_millis(ms));
    }
}

fn epoch() -> &'static std::sync::OnceLock<Instant> {
    static E: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    &E
}

fn now_ns() -> u64 {
    epoch().get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// One rescan ask per 100 ms at most: the sampler's scan
/// itself is the expensive half, and 100 ms is already
/// twenty times tighter than the 2 s cadence it replaces
/// for a new flow. Zero means never asked.
fn refresh_due(last_ns: u64, now_ns: u64) -> bool {
    last_ns == 0 || now_ns.saturating_sub(last_ns) >= 100_000_000
}

/// A removed shape's pacer and lane state, kept for the
/// churn window so a rule toggled back on resumes its
/// debt instead of a fresh burst and a full lane.
#[derive(Clone)]
pub struct ShapeDebt {
    up: Pacer,
    down: Pacer,
    lanes: Lanes,
    cap: u64,
    at: Instant,
}

/// How long removed-shape debt is kept. Long enough to
/// cover rule toggling and Focus churn, short enough
/// that a genuinely new rule next minute starts clean
/// (the debt would have decayed by then anyway).
const DEBT_WINDOW: Duration = Duration::from_secs(30);
const DEBT_MAX: usize = 256;

fn prune_debt(debt: &mut HashMap<AppKey, ShapeDebt>) {
    debt.retain(|_, d| d.at.elapsed() < DEBT_WINDOW);
    while debt.len() > DEBT_MAX {
        let oldest = debt
            .iter()
            .min_by_key(|(_, d)| d.at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                debt.remove(&k);
            }
            None => break,
        }
    }
}

struct Held {
    data: Vec<u8>,
    addr: [u8; ADDR_LEN],
    due: u64,
    queued: u64,
}

struct AppShape {
    up: Pacer,
    down: Pacer,
    q_up: VecDeque<Held>,
    q_down: VecDeque<Held>,
    q_up_bytes: usize,
    q_down_bytes: usize,
    cap: u64,
    lanes: Lanes,
}

impl AppShape {
    fn new(cap: u64) -> Self {
        Self {
            up: Pacer::new(cap),
            down: Pacer::new(cap),
            q_up: VecDeque::new(),
            q_down: VecDeque::new(),
            q_up_bytes: 0,
            q_down_bytes: 0,
            cap,
            lanes: Lanes::new(cap, now_ns()),
        }
    }

    fn q_bytes(&self) -> usize {
        self.q_up_bytes + self.q_down_bytes
    }
}

const MAX_WAIT_NS: u64 = 2_000_000_000;
/// All held packets together, across apps.
const GLOBAL_Q_MAX: usize = 32 * 1024 * 1024;
/// Largest packet the driver can hand over (MTU max).
const PKT_BUF: usize = 40 + 0xFFFF;
/// Reader -> scheduler backlog before the reader reinjects
/// instead of queueing (fail open under overload).
const CHANNEL_CAP: usize = 2048;
/// Consecutive send failures that end the session: a send path
/// that broken must not hold the machine's traffic hostage.
const SEND_FAIL_LIMIT: u32 = 16;
/// How long the driver itself queues a packet before
/// dropping it (PARAM_QUEUE_TIME, milliseconds).
const QUEUE_TIME_MS: u64 = 2000;
/// Scheduler silence (while packets are arriving) after
/// which the reader force-ends the session. Must stay
/// below the driver queue time, with margin for the
/// reader's shutdown and drain: at the old 4 s the driver
/// had already dropped queued packets a full queue-time
/// before the watchdog fired. The scheduler heartbeats
/// every loop (50 ms at most), so 1.5 s is thirty missed
/// beats, never a busy flush.
const WATCHDOG_NS: u64 = 1_500_000_000;
const _: () = assert!(WATCHDOG_NS < QUEUE_TIME_MS * 1_000_000);

struct Packet {
    data: Vec<u8>,
    addr: [u8; ADDR_LEN],
}

/// One counter set per sending thread. The scheduler and
/// the reader each own one: reader hand-back successes
/// used to reset the scheduler's consecutive failures, so
/// a scheduler send path failing on every held packet
/// never tripped the breaker while overflow traffic kept
/// succeeding beside it.
#[derive(Default)]
struct SendHealth {
    consecutive_failures: u32,
    sent: u64,
    failed: u64,
}

impl SendHealth {
    fn send(&mut self, a: Api, handle: isize, data: &[u8], addr: &[u8; ADDR_LEN]) -> bool {
        let mut sent = 0u32;
        let ok = unsafe {
            (a.send)(
                handle,
                data.as_ptr(),
                data.len() as u32,
                &mut sent,
                addr.as_ptr(),
            )
        };
        if ok != 0 && sent as usize == data.len() {
            self.consecutive_failures = 0;
            self.sent += 1;
            true
        } else {
            self.consecutive_failures += 1;
            self.failed += 1;
            false
        }
    }

    fn broken(&self) -> bool {
        self.consecutive_failures >= SEND_FAIL_LIMIT
    }
}

/// Whether a failed capture open should drop the loaded
/// driver API so the next attempt re-extracts the driver
/// files before loading again. Error 2 is the driver file
/// itself missing (deleted or quarantined after the DLL
/// loaded): the loaded DLL will keep answering 2 forever,
/// because extraction only ran on the way in. Any other
/// error gets three consecutive opens first, so a transient
/// refusal does not churn extraction, and a persistent one
/// still re-checks the files on disk.
fn drop_api_after_open_failure(code: u32, consecutive: u32) -> bool {
    code == 2 || consecutive >= 3
}

/// RAII owner of the capture handle. The shaper's own
/// faults are caught, but a panic or spawn failure
/// anywhere else in a session (configure, the flow
/// thread spawn, the joins) used to unwind past the
/// shutdown and close below, leaking an open capture:
/// the supervisor restarted the engine, a second capture
/// opened, and the first kept diverting packets into a
/// queue nobody drained — the whole machine offline.
/// The guard shuts down and closes on every exit path,
/// unwind included; the normal path closes through it
/// explicitly after the joins, exactly once.
struct CaptureGuard {
    a: Api,
    handle: Option<isize>,
    shared: Arc<EngineShared>,
    flow_stop: Option<Arc<AtomicBool>>,
    flow_live: Option<Arc<Mutex<LiveFlowSlot>>>,
}

impl CaptureGuard {
    fn new(a: Api, handle: isize, shared: Arc<EngineShared>) -> Self {
        shared.session_live.store(true, Ordering::Release);
        Self {
            a,
            handle: Some(handle),
            shared,
            flow_stop: None,
            flow_live: None,
        }
    }

    fn handle(&self) -> isize {
        self.handle.expect("capture handle used after close")
    }

    fn watch_flow(&mut self, stop: Arc<AtomicBool>, live: Arc<Mutex<LiveFlowSlot>>) {
        self.flow_stop = Some(stop);
        self.flow_live = Some(live);
    }

    fn shutdown_both(&self) {
        if let Some(h) = self.handle {
            unsafe { (self.a.shutdown)(h, SHUTDOWN_BOTH) };
        }
    }

    /// Close exactly once; later calls and the drop are
    /// no-ops. Clears the live flag stop_and_wait polls.
    fn close_now(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe { (self.a.close)(h) };
            self.shared.session_live.store(false, Ordering::Release);
        }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if self.handle.is_some() {
            // Unwind or early exit with the capture still
            // open: stop new queueing, stop the flow loop,
            // then close, which hands the network back.
            self.shutdown_both();
            if let Some(stop) = &self.flow_stop {
                stop.store(true, Ordering::Relaxed);
            }
            if let Some(live) = &self.flow_live {
                let slot = lock(live);
                if let Some((_, fh)) = slot.target() {
                    unsafe { (self.a.shutdown)(fh, SHUTDOWN_RECV) };
                }
            }
            self.close_now();
        }
    }
}

/// The live flow handle, generation-stamped. Only the
/// flow supervisor closes handles it opens; the session
/// end only shuts the current one down, holding the slot
/// lock across the call so the supervisor cannot clear
/// and close (and the value be reused by another open)
/// between the read and the shutdown. A generation only
/// ever clears its own slot.
#[derive(Default)]
struct LiveFlowSlot {
    next_gen: u64,
    current: Option<(u64, isize)>,
}

impl LiveFlowSlot {
    fn publish(&mut self, handle: isize) -> u64 {
        self.next_gen += 1;
        self.current = Some((self.next_gen, handle));
        self.next_gen
    }

    fn target(&self) -> Option<(u64, isize)> {
        self.current
    }

    /// Clear only if this generation still owns the slot.
    fn clear(&mut self, gen: u64) -> bool {
        if self.current.is_some_and(|(g, _)| g == gen) {
            self.current = None;
            true
        } else {
            false
        }
    }
}

pub fn run(shared: Arc<EngineShared>, exe_dir: std::path::PathBuf, writable: bool) {
    let mut api: Option<Api> = None;
    let mut backoff = 2u64;
    let mut open_failures = 0u32;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let pol = lock(&shared.policy).clone();
        if !pol.any {
            shared.set_state(EngineState::Idle);
            shared.wait_wake(1000);
            continue;
        }
        if api.is_none() {
            match driver::load(&exe_dir, writable) {
                Ok(a) => api = Some(a),
                Err(e) => {
                    shared.set_state(EngineState::Unavailable(e));
                    let (wait, next) = restart_wait(backoff, None);
                    shared.wait_wake(wait * 1000);
                    backoff = next;
                    continue;
                }
            }
        }
        let a = api.unwrap();
        let filter = b"(tcp or udp) and !loopback\0";
        // Live from just before the open, so stop_and_wait
        // cannot slip through the open-to-guard window.
        shared.session_live.store(true, Ordering::Release);
        let handle = unsafe { (a.open)(filter.as_ptr(), LAYER_NETWORK, 0, 0) };
        if handle == -1 || handle == 0 {
            shared.session_live.store(false, Ordering::Release);
            let code = unsafe { GetLastError() };
            open_failures += 1;
            if drop_api_after_open_failure(code, open_failures) {
                // Re-extract on the next attempt: the .sys may
                // have been deleted or quarantined after the
                // DLL loaded, and only extraction puts it back.
                api = None;
                open_failures = 0;
            }
            shared.set_state(EngineState::Unavailable(driver::open_error(code)));
            let (wait, next) = restart_wait(backoff, None);
            shared.wait_wake(wait * 1000);
            backoff = next;
            continue;
        }
        open_failures = 0;
        // No backoff reset here: opening proves nothing yet.
        // Only a session that actually runs earns the short
        // wait again (see restart_wait).
        let session_started = Instant::now();
        // From here the guard owns the handle: any panic
        // or spawn failure below closes the capture
        // instead of leaking it open (see CaptureGuard).
        let mut guard = CaptureGuard::new(a, handle, shared.clone());
        let handle = guard.handle();
        configure(a, handle);
        let flow_stop = Arc::new(AtomicBool::new(false));
        // The flow handle gets a supervisor, not one attempt:
        // an open that failed at session start used to leave
        // attribution socket-table-only for the whole session,
        // however transient the refusal was. The supervisor
        // retries the open on the restart backoff, and reopens
        // after a flow loop that died under it, until the
        // session ends. The live handle is shared so the
        // session end below can shut it down and unblock the
        // loop's receive.
        let flow_live: Arc<Mutex<LiveFlowSlot>> = Arc::new(Mutex::new(LiveFlowSlot::default()));
        guard.watch_flow(flow_stop.clone(), flow_live.clone());
        let ft = {
            let fs = shared.clone();
            let stop = flow_stop.clone();
            let live = flow_live.clone();
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    flow_supervisor(a, fs, stop, live)
                }));
            })
        };
        // The state says Running only once the reader thread is
        // actually draining the capture: a session that dies
        // between the open and the first receive must not read
        // as "running" for even one tick.
        // A fault inside the session must never strand the
        // capture open with nobody draining it — that is the
        // whole machine offline. Catch, close below, reopen
        // after backoff like any other session error.
        let err = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shaper(a, handle, &shared, &pol))) {
            Ok(e) => e,
            Err(_) => Some("The traffic engine hit a fault and restarted. Rules were paused for a moment; your connection stayed up.".to_string()),
        };
        *lock(&shared.applied) = None;
        // Session over: closing the capture hands every packet
        // back to the machine, whatever state the queues are in.
        guard.shutdown_both();
        flow_stop.store(true, Ordering::Relaxed);
        {
            // Hold the slot across the shutdown: the
            // supervisor clears and closes under the same
            // lock, so this handle cannot be closed and
            // its value reused before the shutdown lands.
            let slot = lock(&flow_live);
            if let Some((_, fh)) = slot.target() {
                unsafe { (a.shutdown)(fh, SHUTDOWN_RECV) };
            }
        }
        let _ = ft.join();
        // The flow loop rolls its claims back on exit; do it
        // again here so a panicked flow thread (or a flow
        // handle that never opened over a previous session's
        // table) cannot leave stale attribution behind.
        shared.clear_flows();
        guard.close_now();
        // The supervisor closed its own flow handle on the
        // way out (it owns every handle it opens).
        if let Some(e) = err {
            // Back off before reopening: a receive that fails at
            // once used to make this loop spin a core.
            shared.set_state(EngineState::Unavailable(e));
            let (wait, next) = restart_wait(backoff, Some(session_started.elapsed().as_secs()));
            shared.wait_wake(wait * 1000);
            backoff = next;
        } else {
            // A clean end (policy emptied, or stop): no rate
            // policy is active any more, and the state must say
            // so rather than leaving "Running" over a closed
            // capture.
            backoff = 2;
            shared.set_state(EngineState::Idle);
        }
    }
}

/// Set the driver queues, best effort. Queue tuning is
/// performance, not safety: if the driver clamps a value or
/// refuses a set, its own defaults are safe and the session
/// runs anyway. (An earlier version of this code gated the
/// session on a readback whose GetParam signature was wrong —
/// BOOL with an out-pointer, read as if it returned the value —
/// so the gate fired on the checker itself. The banner told
/// the truth and the connection stayed up: fail-open worked,
/// and the gate did not come back.)
fn configure(a: Api, handle: isize) {
    let Some(sp) = a.set_param else { return };
    for (param, value) in [
        (PARAM_QUEUE_LENGTH, 16384u64),
        (PARAM_QUEUE_TIME, QUEUE_TIME_MS),
        (PARAM_QUEUE_SIZE, 16 * 1024 * 1024),
    ] {
        unsafe { sp(handle, param, value) };
    }
}

/// The reader thread: blocking receives, nothing else. On
/// channel overflow it reinjects immediately — a packet passed
/// unshaped is a small sin; a packet dropped is the machine
/// offline. It also watches the scheduler's heartbeat: silence
/// while traffic arrives means the scheduler is wedged, so it
/// shuts the capture down and the session fails open.
fn reader_loop(
    a: Api,
    handle: isize,
    tx: SyncSender<Packet>,
    stop: Arc<AtomicBool>,
    heartbeat: Arc<AtomicU64>,
    health: Arc<Mutex<SendHealth>>,
    shared: Arc<EngineShared>,
) {
    let mut buf = vec![0u8; PKT_BUF];
    let mut addr = [0u8; ADDR_LEN];
    // Rollback snapshot for the overflow hand-back below,
    // refreshed when the policy version moves (and at most
    // every 2 s besides, so its port/flow tables cannot go
    // stale for a whole session): taking one per overflow
    // packet would clone the flow table on exactly the
    // overloaded path that can least afford it, and a
    // snapshot from before the last policy change could
    // hand a newly blocked app its packets back.
    let mut snap_cache: Option<(u64, Instant, Rollback)> = None;
    // One cached rollback for every hand-back path:
    // refreshed on a policy change (a snapshot from
    // before it could hand a newly blocked app its
    // packets back) and at most every 2 s besides, so
    // the overflow path never clones tables per packet.
    fn cached<'c>(
        cache: &'c mut Option<(u64, Instant, Rollback)>,
        shared: &EngineShared,
    ) -> &'c Rollback {
        let ver = shared.policy_version.load(Ordering::Acquire);
        let stale = cache
            .as_ref()
            .is_none_or(|(v, at, _)| *v != ver || at.elapsed() >= Duration::from_secs(2));
        if stale {
            *cache = Some((ver, Instant::now(), rollback_snapshot(shared)));
        }
        &cache.as_ref().unwrap().2
    }
    loop {
        let mut len = 0u32;
        let ok = unsafe {
            (a.recv)(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut len,
                addr.as_mut_ptr(),
            )
        };
        if ok == 0 {
            // Shutdown with the queue drained, or a dead
            // handle: the session is ending.
            return;
        }
        if len == 0 || len as usize > buf.len() {
            // Nothing, or a packet the buffer truncated:
            // neither can be handed back whole.
            continue;
        }
        let hb = heartbeat.load(Ordering::Relaxed);
        let silent = hb != 0 && now_ns().saturating_sub(hb) > WATCHDOG_NS;
        if reader_step(stop.load(Ordering::Relaxed), silent) == ReaderStep::HandBackAndDrain {
            // The session is ending (or the scheduler is
            // wedged): this packet and everything the driver
            // still queues go straight back. Dropping them
            // here, or forwarding into a channel nobody will
            // drain, lost traffic the capture had already
            // taken; closing the handle only frees what the
            // driver still holds. Shutdown RECV stops new
            // queueing while queued packets stay receivable,
            // so the drain ends when the queue is empty.
            // Send stays open, so the scheduler can still
            // flush what it holds.
            unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
            let snap = cached(&mut snap_cache, &shared);
            hand_back(
                a,
                handle,
                &health,
                &buf[..len as usize],
                &addr,
                snap,
                &shared,
            );
            drain_queue(a, handle, &health, &mut buf, &mut addr, snap, &shared);
            if lock(&health).broken() {
                unsafe { (a.shutdown)(handle, SHUTDOWN_BOTH) };
            }
            return;
        }
        let pkt = Packet {
            data: buf[..len as usize].to_vec(),
            addr,
        };
        match tx.try_send(pkt) {
            Ok(()) => {}
            Err(TrySendError::Full(p)) => {
                // Overflow is not an exemption from Block: a
                // blocked app's packet reinjected here rides
                // its already-authorized flow straight past
                // the firewall filters, the same hole the
                // held-queue flush closes. Everyone else is
                // handed back unshaped, fail-open as before.
                let snap = cached(&mut snap_cache, &shared);
                hand_back(a, handle, &health, &p.data, &p.addr, snap, &shared);
                if lock(&health).broken() {
                    // The reader's own send path is broken:
                    // end the session fail-open instead of
                    // dropping every overflow packet quietly.
                    // Shutdown both ways; the channel closing
                    // behind this return ends the scheduler.
                    unsafe { (a.shutdown)(handle, SHUTDOWN_BOTH) };
                    return;
                }
            }
            Err(TrySendError::Disconnected(p)) => {
                // The scheduler is gone: hand this packet and
                // the queued rest back instead of dropping
                // them on the way out.
                unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
                let snap = cached(&mut snap_cache, &shared);
                hand_back(a, handle, &health, &p.data, &p.addr, snap, &shared);
                drain_queue(a, handle, &health, &mut buf, &mut addr, snap, &shared);
                if lock(&health).broken() {
                    unsafe { (a.shutdown)(handle, SHUTDOWN_BOTH) };
                }
                return;
            }
        }
    }
}

/// Reinject everything the driver still queues, until the
/// queue is empty (receive fails) or the handle dies. Only
/// called after a RECV shutdown, so no new packets join the
/// queue and the drain always ends.
fn drain_queue(
    a: Api,
    handle: isize,
    health: &Mutex<SendHealth>,
    buf: &mut [u8],
    addr: &mut [u8; ADDR_LEN],
    snap: &Rollback,
    shared: &EngineShared,
) {
    loop {
        let mut len = 0u32;
        let ok = unsafe {
            (a.recv)(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut len,
                addr.as_mut_ptr(),
            )
        };
        if ok == 0 {
            return;
        }
        if len == 0 || len as usize > buf.len() {
            continue;
        }
        hand_back(a, handle, health, &buf[..len as usize], addr, snap, shared);
        if lock(health).broken() {
            // Sends are failing outright: stop draining
            // into a dead path. The caller shuts the
            // capture down and closing it hands whatever
            // the driver still queues back untouched.
            return;
        }
    }
}

/// Rules and attribution as they stand when a session rolls
/// back, taken once for the whole drain: the hand-back paths
/// (reader's hand, driver queue, reader channel) must apply
/// the same Block exception the held queues do, or a blocked
/// app's packets already taken from the driver ride an
/// already-authorized flow straight past the firewall filters
/// the moment the last Limit/Boost goes away. Everyone else
/// keeps the fail-open hand-back (see core::policy::flush_step).
struct Rollback {
    rules: HashMap<String, Rule>,
    ports: PortMap,
    flows: Arc<HashMap<SockKey, Option<AppKey>>>,
}

fn rollback_snapshot(shared: &EngineShared) -> Rollback {
    Rollback {
        rules: rules_of(&lock(&shared.policy)),
        ports: lock(&shared.ports).1.clone(),
        // Pointer clone, not a map clone: this runs on
        // the overloaded path.
        flows: lock(&shared.flows).clone(),
    }
}

/// Whether a taken packet may be handed back under these
/// rules: only a proven blocked owner is refused. Unknown
/// and unparseable packets go back — fail-open.
fn hand_back_step(
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    snap: &Rollback,
    shared: &EngineShared,
) -> HeldStep {
    flush_decision(data, addr, &snap.ports, &snap.flows, &snap.rules, shared)
}

/// Hand-back decision for one taken packet: a poisoned
/// tiny-fragment datagram drops, a proven blocked owner
/// drops, everything else goes back fail-open.
fn flush_decision(
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    ports: &HashMap<SockKey, Option<AppKey>>,
    flows: &HashMap<SockKey, Option<AppKey>>,
    rules: &HashMap<String, Rule>,
    shared: &EngineShared,
) -> HeldStep {
    match packet_owner(data, addr, ports, flows, shared) {
        Some((info, _, _, _)) if info.frag_poisoned => HeldStep::DropBlocked,
        Some((_, _, path, _)) => {
            flush_step(path.map(|path| matches!(rules.get(&*path), Some(Rule::Drop))))
        }
        None => flush_step(None),
    }
}

/// Hand one taken packet back, unless it is proven to belong
/// to a blocked app.
fn hand_back(
    a: Api,
    handle: isize,
    health: &Mutex<SendHealth>,
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    snap: &Rollback,
    shared: &EngineShared,
) {
    if hand_back_step(data, addr, snap, shared) == HeldStep::Send {
        lock(health).send(a, handle, data, addr);
    }
}

/// Returns Some(error) if the loop died unexpectedly.
fn shaper(a: Api, handle: isize, shared: &Arc<EngineShared>, _initial: &Policy) -> Option<String> {
    let mut shapes: HashMap<AppKey, AppShape> = HashMap::new();
    // Re-read policy and version together: driver load + capture
    // open took time, and a policy published in that window must
    // not be counted as already applied.
    let (mut pol_ver, pol) = loop {
        let v = shared.policy_version.load(Ordering::Acquire);
        let pol = lock(&shared.policy).clone();
        if shared.policy_version.load(Ordering::Acquire) == v {
            break (v, pol);
        }
    };
    if !pol.any {
        return None;
    }
    let mut rules = rules_of(&pol);
    *lock(&shared.applied) = Some(pol);
    let mut ports_cache: PortMap = Arc::new(HashMap::new());
    let mut ports_ver = u64::MAX;
    let mut flows_cache: Arc<HashMap<SockKey, Option<AppKey>>> = Arc::new(HashMap::new());
    let mut flows_ver = u64::MAX;
    let mut flows_at = Instant::now() - Duration::from_secs(1);
    // An unknown-port packet asks for the next flow
    // snapshot early (see the refresh below).
    let mut flows_force = false;
    // Debt tombstones from the last session / removal.
    let mut tombstones: HashMap<AppKey, ShapeDebt> = std::mem::take(&mut *lock(&shared.debt));
    prune_debt(&mut tombstones);
    let mut global_q: usize = 0;
    // Scheduler and reader send health are separate
    // counters (see SendHealth).
    let health = Arc::new(Mutex::new(SendHealth::default()));
    let reader_health = Arc::new(Mutex::new(SendHealth::default()));
    let heartbeat = Arc::new(AtomicU64::new(now_ns()));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (tx, rx): (SyncSender<Packet>, Receiver<Packet>) = sync_channel(CHANNEL_CAP);
    let reader = {
        let (a2, stop2, hb2, h2, sh2) = (
            a,
            reader_stop.clone(),
            heartbeat.clone(),
            reader_health.clone(),
            shared.clone(),
        );
        std::thread::spawn(move || reader_loop(a2, handle, tx, stop2, hb2, h2, sh2))
    };
    // The reader exists now: the session is really running.
    shared.set_state(EngineState::Running);

    // A fault inside the session loop must not skip the
    // flush below: held and channel packets are user-space,
    // closing the capture does not free them, and dropping
    // them on unwind lost traffic Airo had already taken.
    // Catch here, flush, and report the fault as the session
    // error; run() then closes and reopens as usual.
    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        'session: loop {
        heartbeat.store(now_ns(), Ordering::Relaxed);
        if shared.stop.load(Ordering::Relaxed) {
            break None;
        }
        let ver = shared.policy_version.load(Ordering::Acquire);
        if ver != pol_ver {
            let pol = lock(&shared.policy).clone();
            pol_ver = ver;
            rules = rules_of(&pol);
            if !pol.any {
                // Rules still updated: the flush below must
                // know a last capped app turned Blocked, or it
                // would hand its held packets back.
                break None;
            }
            *lock(&shared.applied) = Some(pol);
            // Apply the change to the shapers now, not on each
            // app's next packet: a rate change used to sit
            // unapplied until traffic arrived, and un-capping
            // an app left its held packets waiting out the old
            // pace (up to the 1.5 s debt cap) for no reason.
            // A Block that lands on a capped app drops what
            // the pacer is holding for it right now: held
            // packets flushed at their due time would ride an
            // already-authorized flow straight past the new
            // firewall filters. An app no longer capped (Free
            // or Boost) flushes its held packets at once. A
            // still-capped app rescales to the new rate.
            {
                let now = now_ns();
                let mut h = lock(&health);
                for (p, s) in shapes.iter_mut() {
                    match rules.get(&**p) {
                        Some(Rule::Drop) => {
                            global_q -= s.q_bytes();
                            s.q_up.clear();
                            s.q_down.clear();
                            s.q_up_bytes = 0;
                            s.q_down_bytes = 0;
                        }
                        Some(Rule::Cap(c)) => apply_cap(s, *c, now),
                        rule => {
                            global_q -= s.q_bytes();
                            for q in [&mut s.q_up, &mut s.q_down] {
                                for held in q.drain(..) {
                                    if matches!(rule, Some(Rule::Boost)) {
                                        let mut v = held.data;
                                        if let Some(info) = pkt::parse(&v) {
                                            mark_boost(&mut v, &info, held.addr[10] & 0x02 != 0);
                                        }
                                        h.send(a, handle, &v, &held.addr);
                                    } else {
                                        h.send(a, handle, &held.data, &held.addr);
                                    }
                                }
                            }
                            s.q_up_bytes = 0;
                            s.q_down_bytes = 0;
                        }
                    }
                }
            }
            // Shapers of apps no longer capped leave the
            // live set (queues flushed or dropped above),
            // but their pacer/lane debt is tombstoned for
            // the churn window: removing and re-adding a
            // rule used to grant a fresh burst and a full
            // priority lane every toggle.
            let mut keep: HashMap<AppKey, AppShape> = HashMap::new();
            for (p, s) in shapes.drain() {
                if s.q_bytes() > 0 || matches!(rules.get(&*p), Some(Rule::Cap(_))) {
                    keep.insert(p, s);
                } else {
                    tombstones.insert(
                        p,
                        ShapeDebt {
                            up: s.up,
                            down: s.down,
                            lanes: s.lanes,
                            cap: s.cap,
                            at: Instant::now(),
                        },
                    );
                }
            }
            shapes = keep;
            prune_debt(&mut tombstones);
        }
        // The socket table: a pointer swap when it changed.
        // The version check is atomic, so the common packet
        // pays no lock for a table that changes every 2 s.
        if shared.ports_version.load(Ordering::Acquire) != ports_ver {
            let p = lock(&shared.ports);
            ports_ver = p.0;
            ports_cache = p.1.clone();
        }
        // The flow table: a snapshot when it changed, at
        // most every 50 ms — never a lock per packet. The
        // snapshot is a pointer clone now, so an
        // unknown-port packet may pull it forward to a
        // 5 ms floor: a new flow's claim usually lands
        // within that window, and waiting the full 50 ms
        // let its first burst (a whole short flow, at
        // LAN speed) pass unshaped. The floor bounds the
        // lock to 200/s worst case, only while unknown
        // packets and flow changes both keep arriving.
        if shared.flows_version.load(Ordering::Acquire) != flows_ver
            && (flows_at.elapsed() >= Duration::from_millis(50)
                || (flows_force && flows_at.elapsed() >= Duration::from_millis(5)))
        {
            flows_cache = lock(&shared.flows).clone();
            flows_ver = shared.flows_version.load(Ordering::Acquire);
            flows_at = Instant::now();
            flows_force = false;
        }

        // Flush due packets first.
        let now = now_ns();
        let mut next_due = u64::MAX;
        {
            let mut h = lock(&health);
            for s in shapes.values_mut() {
                for (dir, q) in [&mut s.q_up, &mut s.q_down].into_iter().enumerate() {
                    let mut removed = 0usize;
                    while let Some(front) = q.front() {
                        if front.due <= now {
                            let held = q.pop_front().unwrap();
                            removed += held.data.len();
                            global_q -= held.data.len();
                            h.send(a, handle, &held.data, &held.addr);
                        } else {
                            next_due = next_due.min(front.due);
                            break;
                        }
                    }
                    // Over-age packets are dropped, not sent late:
                    // a TCP segment two seconds stale costs its
                    // connection more than a clean retransmit.
                    while let Some(front) = q.front() {
                        if now.saturating_sub(front.queued) > MAX_WAIT_NS {
                            let held = q.pop_front().unwrap();
                            removed += held.data.len();
                            global_q -= held.data.len();
                        } else {
                            break;
                        }
                    }
                    if dir == 0 {
                        s.q_up_bytes -= removed;
                    } else {
                        s.q_down_bytes -= removed;
                    }
                }
            }
            if h.broken() {
                break 'session Some("Rate controls are off: packets could not be handed back to Windows, so the capture was closed and your connection was left untouched.".into());
            }
        }
        let wait = if next_due == u64::MAX {
            Duration::from_millis(5)
        } else {
            Duration::from_nanos(next_due.saturating_sub(now_ns()))
                .clamp(Duration::from_millis(0), Duration::from_millis(50))
        };
        match rx.recv_timeout(wait) {
            Ok(p) => {
                let mut h = lock(&health);
                let unknown = handle_pkt(
                    a,
                    handle,
                    &p.data,
                    &p.addr,
                    &rules,
                    &mut shapes,
                    &mut tombstones,
                    &ports_cache,
                    &flows_cache,
                    &mut h,
                    &mut global_q,
                    shared,
                );
                if unknown {
                    flows_force = true;
                    shared.request_ports_refresh();
                }
                if h.broken() {
                    break 'session Some("Rate controls are off: packets could not be handed back to Windows, so the capture was closed and your connection was left untouched.".into());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                break 'session Some("Rate controls are off: the packet reader stopped, so the capture was closed and your connection was left untouched.".into());
            }
        }
        }
    })) {
        Ok(r) => r,
        Err(_) => Some("The traffic engine hit a fault and restarted. Rules were paused for a moment; your connection stayed up.".into()),
    };
    // Stop the reader (a shutdown unblocks its receive), then
    // flush everything still held before the handle closes.
    reader_stop.store(true, Ordering::Relaxed);
    unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
    let _ = reader.join();
    {
        let mut h = lock(&health);
        for (p, s) in shapes.iter_mut() {
            // Fail open for everyone except a blocked app: its
            // held packets were delayed by Airo, and sending
            // them now would deliver traffic the Block exists
            // to stop (the filters only refuse new flows).
            if held_step(matches!(rules.get(&**p), Some(Rule::Drop))) == HeldStep::DropBlocked {
                continue;
            }
            for q in [&mut s.q_up, &mut s.q_down] {
                for held in q.drain(..) {
                    h.send(a, handle, &held.data, &held.addr);
                }
            }
        }
        // Packets the reader had already forwarded into the
        // channel are user-space too: closing the capture
        // would not free them, so they go back as well
        // (unshaped; the session is over either way).
        while let Ok(p) = rx.try_recv() {
            // Same Block exception as the held queues above:
            // a blocked app's packet that reached the channel
            // is not handed back into its authorized flow.
            if flush_decision(&p.data, &p.addr, &ports_cache, &flows_cache, &rules, shared)
                == HeldStep::Send
            {
                h.send(a, handle, &p.data, &p.addr);
            }
        }
    }
    // Hand the debt tombstones back for the next session:
    // live shapes join them (queues are flushed or
    // dropped above), so a rule toggled across a session
    // boundary still resumes its debt.
    for (p, s) in shapes.drain() {
        tombstones.insert(
            p,
            ShapeDebt {
                up: s.up,
                down: s.down,
                lanes: s.lanes,
                cap: s.cap,
                at: Instant::now(),
            },
        );
    }
    prune_debt(&mut tombstones);
    *lock(&shared.debt) = tombstones;
    result
}

/// DSCP EF is an outbound marking: inbound packets have
/// already crossed the network, and rewriting their
/// traffic class on the way into the stack only lies to
/// local QoS. Boost still passes inbound unshaped.
fn mark_boost(data: &mut [u8], info: &pkt::Pkt, outbound: bool) {
    if outbound {
        pkt::mark_ef(data, info);
    }
}

/// Parse a packet and name its owner. Flow claims are
/// exact per endpoint but keyed by local address:port
/// only, so a pre-existing flow sharing that port (its
/// establish predates the handle) would inherit the
/// claimer's rule; the socket table sees both sockets,
/// so its Shared poison — and any outright disagreement
/// between the tables — attributes to neither (see
/// combine_owner). None only when the packet does not
/// parse. The last flag is "no table claimed this port
/// at all", which asks for an immediate rescan; a
/// decided shared/unresolved answer does not.
fn packet_owner(
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    ports: &HashMap<SockKey, Option<AppKey>>,
    flows: &HashMap<SockKey, Option<AppKey>>,
    shared: &EngineShared,
) -> Option<(pkt::Pkt, bool, Option<AppKey>, bool)> {
    let mut info = pkt::parse(data)?;
    // Fragments: the first seeds its ports, later ones (no
    // ports of their own) borrow the seed, so the whole
    // datagram attributes to one app. Without this a capped
    // or blocked app split its traffic into fragments and
    // everything past the first rode unshaped, uncharged
    // and unblocked. A seed miss stays fail-open. A first
    // fragment too small to name its ports seeds the
    // (0, 0) poison instead: it and every later fragment
    // of the datagram drop, because passing them would
    // let a crafted tiny first fragment carry a whole
    // datagram past every rule, and no owner can be named
    // to charge or block instead.
    if info.fragmented {
        let mut frags = lock(&shared.frags);
        if info.has_ports {
            frags.seed(info.frag_key(), info.sport, info.dport, now_ns());
        } else if info.first_fragment {
            frags.seed(info.frag_key(), 0, 0, now_ns());
            info.frag_poisoned = true;
        } else if let Some((sport, dport)) = frags.lookup(&info.frag_key(), now_ns()) {
            if sport == 0 && dport == 0 {
                info.frag_poisoned = true;
            } else {
                info.sport = sport;
                info.dport = dport;
            }
        }
    }
    let outbound = addr[10] & 0x02 != 0;
    let (local_raw, lport) = if outbound {
        (info.src, info.sport)
    } else {
        (info.dst, info.dport)
    };
    let (v6, local) = pkt::unmapped(info.v6, local_raw);
    let key: SockKey = (info.proto, v6, local, lport);
    let decide = |m: &HashMap<SockKey, Option<AppKey>>, k: &SockKey| match attrib::port_owner(m, k)
    {
        PortOwner::Absent => None,
        PortOwner::App(a) => Some(Some(a.clone())),
        PortOwner::Shared => Some(None),
    };
    let flow = decide(flows, &key);
    let port = decide(ports, &key)
        .or_else(|| decide(ports, &(info.proto, v6, [0u8; 16], lport)))
        .or_else(|| {
            if v6 {
                None
            } else {
                decide(ports, &(info.proto, true, [0u8; 16], lport))
            }
        });
    let unknown = flow.is_none() && port.is_none() && lport != 0;
    let path = combine_owner(flow, port).flatten();
    Some((info, outbound, path, unknown))
}

/// Merge the flow claim and the socket-table claim for
/// one local address:port. Shared/unresolved in either
/// table attributes to neither, and two different named
/// owners do too: the flow key cannot tell their packets
/// apart, and shaping one app's traffic by another's
/// Limit, Boost or Block is worse than passing both
/// unshaped until a rescan sorts the port out. Agreement
/// and single-table claims attribute as before.
fn combine_owner(
    flow: Option<Option<AppKey>>,
    port: Option<Option<AppKey>>,
) -> Option<Option<AppKey>> {
    match (flow, port) {
        (Some(None), _) | (_, Some(None)) => Some(None),
        (Some(Some(f)), Some(Some(p))) if f != p => Some(None),
        (Some(f), _) => Some(f),
        (None, p) => p,
    }
}

/// Move a shaper to a new cap: pacers and lanes rescale
/// their byte debt, and held packets' remaining waits are
/// the same debt re-expressed at the new rate, or a raised
/// limit still releases its queue at the old pace (and a
/// lowered one too fast). No-op at the same cap.
fn apply_cap(s: &mut AppShape, cap: u64, now: u64) {
    if s.cap == cap {
        return;
    }
    let old = s.cap;
    s.cap = cap;
    s.up.set_rate(cap, now);
    s.down.set_rate(cap, now);
    s.lanes.set_cap(cap, now);
    for q in [&mut s.q_up, &mut s.q_down] {
        for h in q.iter_mut() {
            h.due = rescaled_due(now, h.due, old, cap);
        }
    }
}

/// A shape for a newly capped app: its tombstoned debt
/// revived when the removal was inside the churn window
/// (apply_cap then rescales it to the new rate), a fresh
/// shape otherwise.
fn revive_shape(tombstones: &mut HashMap<AppKey, ShapeDebt>, path: &AppKey, cap: u64) -> AppShape {
    match tombstones.remove(path) {
        Some(d) if d.at.elapsed() < DEBT_WINDOW => AppShape {
            up: d.up,
            down: d.down,
            q_up: VecDeque::new(),
            q_down: VecDeque::new(),
            q_up_bytes: 0,
            q_down_bytes: 0,
            cap: d.cap,
            lanes: d.lanes,
        },
        _ => AppShape::new(cap),
    }
}

/// True when no table claimed the packet's port at all:
/// the caller pulls attribution refresh forward.
#[allow(clippy::too_many_arguments)]
fn handle_pkt(
    a: Api,
    handle: isize,
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    rules: &HashMap<String, Rule>,
    shapes: &mut HashMap<AppKey, AppShape>,
    tombstones: &mut HashMap<AppKey, ShapeDebt>,
    ports: &HashMap<SockKey, Option<AppKey>>,
    flows: &HashMap<SockKey, Option<AppKey>>,
    health: &mut SendHealth,
    global_q: &mut usize,
    shared: &EngineShared,
) -> bool {
    let Some((info, outbound, path, unknown)) = packet_owner(data, addr, ports, flows, shared)
    else {
        health.send(a, handle, data, addr);
        return false;
    };
    if info.frag_poisoned {
        // Tiny first fragment with no readable ports, or
        // its later fragment: dropped, never handed back.
        return false;
    }
    let Some(path) = path else {
        health.send(a, handle, data, addr);
        return unknown;
    };
    let cap = match rules.get(&*path) {
        Some(Rule::Drop) => return false,
        Some(Rule::Boost) => {
            let mut v = data.to_vec();
            mark_boost(&mut v, &info, outbound);
            health.send(a, handle, &v, addr);
            return false;
        }
        Some(Rule::Cap(c)) => *c,
        None => {
            health.send(a, handle, data, addr);
            return false;
        }
    };
    if !shapes.contains_key(&*path) {
        let shape = revive_shape(tombstones, &path, cap);
        shapes.insert(path.clone(), shape);
    }
    let s = shapes.get_mut(&*path).expect("just ensured present");
    apply_cap(s, cap, now_ns());
    // Control packets (TCP handshakes, bare ACKs, teardown)
    // and fragments whose seed was missed are charged and
    // paced like data, never dropped for a full queue: they
    // used to leave uncharged at once, so a SYN/RST/FIN or
    // bare-ACK flood from a capped app ignored its limit
    // entirely. The priority lane below still lets ordinary
    // handshakes and ACKs through at once on lane credit;
    // only a flood that exhausts the lane waits.
    let control = info.proto == 6 && (info.tcp_flags & 0x07 != 0 || info.payload == 0);
    let never_drop = control || !info.has_ports;
    let now = now_ns();
    let wire = wire_len(data.len() as u64);
    let (pacer, q, q_bytes) = if outbound {
        (&mut s.up, &mut s.q_up, &mut s.q_up_bytes)
    } else {
        (&mut s.down, &mut s.q_down, &mut s.q_down_bytes)
    };
    // Priority lane: small packets and DNS skip the queue on a
    // per-second credit, one bucket per direction like the cap
    // itself. They are still charged to the pacer, so
    // the cap holds: before, they bypassed it entirely and an app
    // made of small packets (a game, a call) ignored a low limit.
    let remote_port = if outbound { info.dport } else { info.sport };
    let small = data.len() <= 128 || remote_port == 53;
    if small && s.lanes.try_take(outbound, now, wire) {
        let _ = pacer.delay(now, wire);
        health.send(a, handle, data, addr);
        return false;
    }
    if pacer.wait(now) == 0 {
        let _ = pacer.delay(now, wire);
        health.send(a, handle, data, addr);
        return false;
    }
    // A full debt admits no more data queue: past the cap
    // every held packet would share one due instant and
    // flush as a burst of seconds of budget. Refuse the
    // newcomer uncharged (its retransmit paces normally)
    // rather than head-dropping the oldest for it. One
    // packet may still queue on an empty queue, so debt the
    // priority lane ran up alone never drops data outright.
    // Control packets are the exception: they queue at
    // their due time like everything else instead of being
    // refused — and instead of the old debt-full bypass,
    // which sent them at once charged against a debt that
    // was already capped, so a sustained SYN/ACK flood from
    // a capped app left unthrottled for as long as it kept
    // the debt full. Queued, the flood is bounded by the
    // queue room below (head drop keeps the newest) and
    // released at its due times; only a queue with no room
    // at all still sends control at once, fail-open.
    if !pacer.admits(now) && !q.is_empty() && !never_drop {
        return false;
    }
    // Make room by dropping the oldest held packets of this
    // direction (head drop keeps the newest data flowing).
    // Room is per direction, like the cap: a full download
    // queue must not refuse uploads it cannot free room for.
    while !queue_fits(*q_bytes, data.len(), s.cap) || *global_q + data.len() > GLOBAL_Q_MAX {
        match q.pop_front() {
            Some(h) => {
                *q_bytes -= h.data.len();
                *global_q -= h.data.len();
            }
            None => break,
        }
    }
    if !queue_fits(*q_bytes, data.len(), s.cap) || *global_q + data.len() > GLOBAL_Q_MAX {
        if never_drop {
            // No room to delay it in: send it charged
            // instead of dropping a handshake or teardown.
            let _ = pacer.delay(now, wire);
            health.send(a, handle, data, addr);
        }
        return false; // still no room: drop data, uncharged
    }
    // Charge only on admit: a dropped packet must not push
    // the pacer clock for the packets behind it.
    let delay = pacer.delay(now, wire);
    *q_bytes += data.len();
    *global_q += data.len();
    q.push_back(Held {
        data: data.to_vec(),
        addr: *addr,
        due: now + delay,
        queued: now,
    });
    false
}

const FLOW_CLAIMS_MAX: usize = 16384;

fn apply_flow_updates(
    f: &mut HashMap<SockKey, Option<AppKey>>,
    updates: Vec<(SockKey, Option<Option<AppKey>>)>,
) {
    for (k, owner) in updates {
        match owner {
            Some(o) => {
                f.insert(k, o);
            }
            None => {
                f.remove(&k);
            }
        }
    }
}

/// Evict oldest flow claims until at most `target` keys
/// remain. Endpoints touching a shared/unresolved key
/// (a None in the lookup table) are skipped and kept:
/// their poison is what stops a shared port attributing
/// to one of its apps, and evicting it would reopen
/// exactly that hole. Skipped entries keep their order
/// at the front for the next eviction. Stale queue
/// entries (endpoint deleted, generation moved on) are
/// dropped without touching claims.
fn evict_flow_claims(
    claims: &mut attrib::FlowClaims<SockKey, AppKey>,
    order: &mut VecDeque<(u64, u64, Vec<SockKey>)>,
    live_gen: &mut HashMap<u64, u64>,
    f: &mut HashMap<SockKey, Option<AppKey>>,
    target: usize,
) {
    let shared_keys: HashSet<SockKey> = f
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| *k)
        .collect();
    let mut skipped: Vec<(u64, u64, Vec<SockKey>)> = Vec::new();
    while claims.len() > target {
        let Some((endpoint, gen, keys)) = order.pop_front() else {
            break;
        };
        if live_gen.get(&endpoint) != Some(&gen) {
            continue;
        }
        if keys.iter().any(|k| shared_keys.contains(k)) {
            skipped.push((endpoint, gen, keys));
            // Every remaining live entry is poison-keeping:
            // stop rather than spin; the bound yields to
            // the poison until those flows end.
            if skipped.len() > order.len() {
                break;
            }
            continue;
        }
        live_gen.remove(&endpoint);
        let updates = claims.delete(endpoint);
        apply_flow_updates(f, updates);
    }
    for entry in skipped.into_iter().rev() {
        order.push_front(entry);
    }
}

/// Own the flow handle for one session: open it, run the
/// flow loop on it, and when either fails while the session
/// still wants attribution, wait the restart backoff and
/// open again. Socket-table attribution covers the gaps, so
/// a flow handle that never opens costs exactness, never
/// connectivity. `live` mirrors the open handle so the
/// session end can shut it down under the loop's receive.
fn flow_supervisor(
    a: Api,
    shared: Arc<EngineShared>,
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<LiveFlowSlot>>,
) {
    let mut backoff = RestartBackoff::new();
    while !stop.load(Ordering::Relaxed) {
        let handle = unsafe {
            (a.open)(
                c"true".as_ptr() as *const u8,
                LAYER_FLOW,
                0,
                FLAG_SNIFF | FLAG_RECV_ONLY,
            )
        };
        let ran = if handle != -1 && handle != 0 {
            let gen = lock(&live).publish(handle);
            if stop.load(Ordering::Relaxed) {
                // The session ended while the open was in
                // flight; nobody will shut this handle down
                // for us, so close it here. Clear and close
                // under the slot lock: the session end
                // shuts down under the same lock, so it can
                // never shut a closed, reused value.
                let mut slot = lock(&live);
                if slot.clear(gen) {
                    unsafe { (a.close)(handle) };
                }
                return;
            }
            let started = Instant::now();
            // A panic in the loop must not leak the handle
            // or its claims: catch, clear, close, and let
            // the supervisor reopen like any other death.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                flow_loop(a, handle, shared.clone(), stop.clone())
            }));
            shared.clear_flows();
            {
                let mut slot = lock(&live);
                if slot.clear(gen) {
                    unsafe { (a.close)(handle) };
                }
            }
            started.elapsed().as_secs()
        } else {
            0
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Sleep the backoff in short slices so the session
        // end never waits on a retry.
        let mut left = backoff.wait_after(ran) * 10;
        while left > 0 && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            left -= 1;
        }
    }
}

/// Flow events give exact per-process attribution. The driver
/// reports every flow in 16-byte form; v4 rides appear mapped.
fn flow_loop(a: Api, handle: isize, shared: Arc<EngineShared>, stop: Arc<AtomicBool>) {
    let mut cache = super::proc::ProcCache::default();
    let mut claims = attrib::FlowClaims::<SockKey, AppKey>::default();
    let mut interned: HashMap<String, AppKey> = HashMap::new();
    // Establish order for bounded eviction (see
    // evict_flow_claims): (endpoint, generation, keys).
    // The generation tells a live claim from a stale
    // queue entry whose endpoint already deleted (and
    // may have been reused since).
    let mut order: VecDeque<(u64, u64, Vec<SockKey>)> = VecDeque::new();
    let mut live_gen: HashMap<u64, u64> = HashMap::new();
    let mut next_gen = 0u64;
    let mut seen = 0u64;
    let mut addr = [0u8; ADDR_LEN];
    while !stop.load(Ordering::Relaxed) {
        let mut len = 0u32;
        let ok = unsafe { (a.recv)(handle, std::ptr::null_mut(), 0, &mut len, addr.as_mut_ptr()) };
        if ok == 0 {
            // Asked to stop, or the handle died under us
            // (shutdown is one-way and a closed handle never
            // revives): either way this session's flow events
            // are over. Retrying a dead handle every 50 ms
            // kept its claims frozen in the table, attributing
            // reused ports to apps whose flows had ended.
            break;
        }
        let event = addr[9];
        let proto = addr[72];
        if proto != 6 && proto != 17 {
            continue;
        }
        let raw: [u8; 16] = addr[36..52].try_into().unwrap();
        let lport = u16::from_le_bytes([addr[68], addr[69]]);
        // The driver stores flow addresses as four host-order
        // words, least significant first: in memory that is the
        // network-order address reversed byte for byte. Packet
        // headers are network order, so keys are built in
        // network order (the raw form is kept too, harmlessly).
        let mut net = raw;
        net.reverse();
        let mut keys: Vec<SockKey> = Vec::with_capacity(4);
        for local in [net, raw] {
            keys.push((proto, true, local, lport));
            if local[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] {
                let mut l4 = [0u8; 16];
                l4[..4].copy_from_slice(&local[12..16]);
                keys.push((proto, false, l4, lport));
            }
        }
        if event == 1 {
            // Resolve the process BEFORE taking the lock: a
            // process snapshot under the flows lock used to
            // stall every packet lookup behind it.
            let pid = u32::from_le_bytes(addr[32..36].try_into().unwrap());
            let id = cache.get(pid);
            {
                // Claims are counted per endpoint: many flows
                // share one local port (accepted connections,
                // SO_REUSEADDR), so one flow ending must not
                // delete the claim the rest still hold, and a
                // port two apps share attributes to neither
                // until one of them actually leaves. A flow
                // whose process cannot be identified claims
                // its keys as unresolved instead of leaving
                // them absent, which lookup would fall through
                // to another app's wildcard socket claim.
                let endpoint = u64::from_le_bytes(addr[16..24].try_into().unwrap());
                if let std::collections::hash_map::Entry::Vacant(slot) = live_gen.entry(endpoint) {
                    next_gen += 1;
                    slot.insert(next_gen);
                    order.push_back((endpoint, next_gen, keys.clone()));
                }
                let updates = match id {
                    Some(id) => {
                        let app = interned
                            .entry(id.path.clone())
                            .or_insert_with(|| Arc::from(id.path.as_str()))
                            .clone();
                        claims.establish(endpoint, keys, app)
                    }
                    None => claims.establish_unresolved(endpoint, keys),
                };
                if !updates.is_empty() || claims.len() > FLOW_CLAIMS_MAX {
                    let mut f = lock(&shared.flows);
                    apply_flow_updates(Arc::make_mut(&mut f), updates);
                    if claims.len() > FLOW_CLAIMS_MAX {
                        // Evict the oldest half instead of
                        // clearing all: a clear dropped every
                        // claim and every shared-port poison
                        // at once, so attribution fell back
                        // to the socket table for the whole
                        // machine until flows re-established
                        // (which pre-existing flows never do).
                        evict_flow_claims(
                            &mut claims,
                            &mut order,
                            &mut live_gen,
                            Arc::make_mut(&mut f),
                            FLOW_CLAIMS_MAX / 2,
                        );
                        interned.clear();
                    }
                    drop(f);
                    shared.flows_version.fetch_add(1, Ordering::Release);
                }
            }
            // The pid cache only grows; start it afresh now and
            // then so exited processes do not accumulate.
            seen += 1;
            if seen.is_multiple_of(20_000) {
                cache = super::proc::ProcCache::default();
            }
        } else if event == 2 {
            // Only this endpoint's claim ends. A flow that
            // predates the handle was never claimed here, and
            // its delete must not remove another app's claim.
            let endpoint = u64::from_le_bytes(addr[16..24].try_into().unwrap());
            live_gen.remove(&endpoint);
            let updates = claims.delete(endpoint);
            if !updates.is_empty() {
                let mut f = lock(&shared.flows);
                apply_flow_updates(Arc::make_mut(&mut f), updates);
                drop(f);
                shared.flows_version.fetch_add(1, Ordering::Release);
            }
        }
    }
    // However this loop ended, its claims end with it: no
    // later handle will ever report these flows deleting.
    shared.clear_flows();
}

#[cfg(test)]
mod tests {
    //! The shaping core driven through a fake driver: proof
    //! that bystanders pass untouched, capped traffic is paced
    //! (not lost), and boosted traffic leaves marked. Run under
    //! the Windows target (Wine is enough — no real driver is
    //! loaded; every driver call lands in the fakes below).
    use super::*;
    use std::sync::mpsc::{channel, Receiver, Sender};

    type ScriptRx = Receiver<(Vec<u8>, [u8; ADDR_LEN])>;
    type ScriptTx = Sender<(Vec<u8>, [u8; ADDR_LEN])>;

    static SCRIPT: Mutex<Option<ScriptRx>> = Mutex::new(None);
    static SENT: Mutex<Vec<(Instant, Vec<u8>)>> = Mutex::new(Vec::new());
    static FAKE_STOP: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn fake_open(_f: *const u8, _l: i32, _p: i16, _fl: u64) -> isize {
        7
    }
    unsafe extern "system" fn fake_recv(
        _h: isize,
        buf: *mut u8,
        buflen: u32,
        len: *mut u32,
        addrp: *mut u8,
    ) -> i32 {
        let rx = lock(&SCRIPT);
        let Some(rx) = rx.as_ref() else { return 0 };
        loop {
            if FAKE_STOP.load(Ordering::Relaxed) {
                return 0;
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok((data, addr)) => {
                    assert!(data.len() <= buflen as usize);
                    unsafe {
                        std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
                        std::ptr::copy_nonoverlapping(addr.as_ptr(), addrp, ADDR_LEN);
                        *len = data.len() as u32;
                    }
                    return 1;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return 0,
            }
        }
    }
    unsafe extern "system" fn fake_send(
        _h: isize,
        data: *const u8,
        len: u32,
        sent: *mut u32,
        _a: *const u8,
    ) -> i32 {
        let v = unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec();
        lock(&SENT).push((Instant::now(), v));
        unsafe { *sent = len };
        1
    }
    unsafe extern "system" fn fake_close(_h: isize) -> i32 {
        1
    }
    unsafe extern "system" fn fake_shutdown(_h: isize, _w: i32) -> i32 {
        // The real shutdown unblocks a pending receive; the
        // fake does it with the stop flag.
        FAKE_STOP.store(true, Ordering::Relaxed);
        1
    }

    fn fake_api() -> Api {
        Api {
            open: fake_open,
            recv: fake_recv,
            send: fake_send,
            close: fake_close,
            shutdown: fake_shutdown,
            set_param: None,
        }
    }

    fn tcp_packet(sport: u16, payload: usize) -> (Vec<u8>, [u8; ADDR_LEN]) {
        let total = 40 + payload;
        let mut p = vec![0u8; total];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 0, 0, 2]);
        p[16..20].copy_from_slice(&[93, 184, 216, 34]);
        p[20..22].copy_from_slice(&sport.to_be_bytes());
        p[22..24].copy_from_slice(&443u16.to_be_bytes());
        p[32] = 0x50;
        p[33] = 0x10; // ACK with payload: data, not control
        let mut addr = [0u8; ADDR_LEN];
        addr[10] = 0x02; // outbound
        (p, addr)
    }

    fn sport_of(p: &[u8]) -> u16 {
        u16::from_be_bytes([p[20], p[21]])
    }

    #[test]
    fn open_failure_drops_api_exactly() {
        // Driver file missing: re-extract at once.
        assert!(drop_api_after_open_failure(2, 1));
        // Other errors: two opens keep the loaded DLL, the
        // third re-extracts.
        assert!(!drop_api_after_open_failure(5, 1));
        assert!(!drop_api_after_open_failure(5, 2));
        assert!(drop_api_after_open_failure(5, 3));
        assert!(drop_api_after_open_failure(1275, 4));
    }

    fn rollback_with_blocked() -> (Rollback, Arc<EngineShared>, [u8; ADDR_LEN]) {
        let shared = EngineShared::new();
        let blocked: AppKey = Arc::from("c:\\blocked.exe");
        let plain: AppKey = Arc::from("c:\\plain.exe");
        let mut local = [0u8; 16];
        local[..4].copy_from_slice(&[10, 0, 0, 2]);
        let mut ports: HashMap<SockKey, Option<AppKey>> = HashMap::new();
        ports.insert((6, false, local, 5001), Some(blocked));
        ports.insert((6, false, local, 5003), Some(plain));
        let mut rules = HashMap::new();
        rules.insert("c:\\blocked.exe".to_string(), Rule::Drop);
        let snap = Rollback {
            rules,
            ports: Arc::new(ports),
            flows: Arc::new(HashMap::new()),
        };
        let mut addr = [0u8; ADDR_LEN];
        addr[10] = 0x02; // outbound
        (snap, shared, addr)
    }

    #[test]
    fn hand_back_refuses_only_proven_blocked() {
        let (snap, shared, addr) = rollback_with_blocked();
        // Blocked app's packet: refused (the overflow path
        // runs this same step).
        let (pkt, _) = tcp_packet(5001, 100);
        assert_eq!(
            hand_back_step(&pkt, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        // Bystander and unknown ports: handed back.
        let (pkt, _) = tcp_packet(5003, 100);
        assert_eq!(hand_back_step(&pkt, &addr, &snap, &shared), HeldStep::Send);
        let (pkt, _) = tcp_packet(5999, 100);
        assert_eq!(hand_back_step(&pkt, &addr, &snap, &shared), HeldStep::Send);
        // Unparseable: handed back, fail-open.
        assert_eq!(
            hand_back_step(&[0u8; 4], &addr, &snap, &shared),
            HeldStep::Send
        );
    }

    #[test]
    fn later_fragment_attributes_from_first_fragment_seed() {
        let (snap, shared, addr) = rollback_with_blocked();
        // First fragment of a blocked app's datagram: ports
        // present, seed recorded.
        let (mut first, _) = tcp_packet(5001, 100);
        first[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        first[6] = 0x20; // More-Fragments, offset zero
        let (_, _, path, _) =
            packet_owner(&first, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert_eq!(path.as_deref(), Some("c:\\blocked.exe"));
        assert_eq!(lock(&shared.frags).len(), 1);
        // Later fragment: no ports in the packet, but the
        // seed attributes it to the same blocked app, so the
        // hand-back refuses it too.
        let (mut later, _) = tcp_packet(0, 100);
        later[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        later[6] = 0x00;
        later[7] = 0xB9; // offset 185 units
        let (info, _, path, _) =
            packet_owner(&later, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert!(!info.has_ports);
        assert_eq!((info.sport, info.dport), (5001, 443));
        assert_eq!(path.as_deref(), Some("c:\\blocked.exe"));
        assert_eq!(
            hand_back_step(&later, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        // A later fragment nobody seeded attributes to
        // nobody and is handed back (fail-open).
        let (mut orphan, _) = tcp_packet(0, 100);
        orphan[4..6].copy_from_slice(&0x9999u16.to_be_bytes());
        orphan[7] = 0xB9;
        let (_, _, path, _) =
            packet_owner(&orphan, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert_eq!(path, None);
        assert_eq!(
            hand_back_step(&orphan, &addr, &snap, &shared),
            HeldStep::Send
        );
    }

    #[test]
    fn control_flood_is_paced_and_a_lone_syn_is_immediate() {
        // One capped app at 1 KB/s, driven straight through
        // handle_pkt with the fake driver. The pacer epoch
        // must be older than the burst window (250 ms at this
        // cap) for the counts below to be the steady-state
        // ones, whatever order the tests ran in.
        let _ = now_ns();
        std::thread::sleep(Duration::from_millis(300));
        let setup = || {
            let shared = EngineShared::new();
            let path: AppKey = Arc::from("c:\\flood.exe");
            let mut local = [0u8; 16];
            local[..4].copy_from_slice(&[10, 0, 0, 2]);
            let mut ports: HashMap<SockKey, Option<AppKey>> = HashMap::new();
            ports.insert((6, false, local, 5991), Some(path));
            let mut rules = HashMap::new();
            rules.insert("c:\\flood.exe".to_string(), Rule::Cap(1_000));
            (
                shared,
                ports,
                rules,
                HashMap::<AppKey, AppShape>::new(),
                SendHealth::default(),
                0usize,
            )
        };
        // 100-byte SYN (options-sized): wire charge is the
        // full 100, which keeps the burst-credit margin at
        // 50 ms instead of a scheduling hiccup's width.
        let syn = || {
            let (mut p, addr) = tcp_packet(5991, 60);
            p[33] = 0x02; // SYN: control whatever it carries
            (p, addr)
        };
        // A single SYN under no load leaves at once.
        {
            let (shared, ports, rules, mut shapes, mut health, mut global_q) = setup();
            let flows = HashMap::new();
            let (pkt, addr) = syn();
            handle_pkt(
                fake_api(),
                7,
                &pkt,
                &addr,
                &rules,
                &mut shapes,
                &mut HashMap::new(),
                &ports,
                &flows,
                &mut health,
                &mut global_q,
                &shared,
            );
            assert_eq!(health.sent, 1);
            assert_eq!(global_q, 0);
            assert!(shapes.values().all(|s| s.q_bytes() == 0));
        }
        // A sustained flood at the same cap: the priority
        // lane holds 250 B (two 100 B wire charges), one
        // more SYN leaves on burst credit, and every later
        // SYN queues at its due time — including past a full
        // pacer debt, where the old bypass sent each one at
        // once. The queue room (64 KB floor, 100 B packets)
        // holds exactly 655; head drop keeps the newest.
        let (shared, ports, rules, mut shapes, mut health, mut global_q) = setup();
        let flows = HashMap::new();
        let (pkt, addr) = syn();
        for _ in 0..5_000 {
            handle_pkt(
                fake_api(),
                7,
                &pkt,
                &addr,
                &rules,
                &mut shapes,
                &mut HashMap::new(),
                &ports,
                &flows,
                &mut health,
                &mut global_q,
                &shared,
            );
        }
        assert_eq!(health.sent, 3, "flood must not leave unthrottled");
        let shape = shapes.values().next().unwrap();
        assert_eq!(shape.q_up.len(), 655);
        assert_eq!(shape.q_up_bytes, 655 * 100);
        assert_eq!(global_q, 655 * 100);
        // Queued at due times inside the debt cap, and the
        // debt-full tail really waited the full debt instead
        // of leaving at once.
        let waits: Vec<u64> = shape.q_up.iter().map(|h| h.due - h.queued).collect();
        assert!(waits.iter().all(|&w| w <= 1_500_000_000));
        assert!(waits.iter().max().unwrap() > &1_400_000_000);
        // Data at a full debt never leaves at once either:
        // refused uncharged, or queued behind the control
        // packets if the debt has decayed a hair under the
        // cap by the time it arrives (head drop then frees
        // its room from the oldest held packets).
        let (data, addr) = tcp_packet(5991, 1460);
        handle_pkt(
            fake_api(),
            7,
            &data,
            &addr,
            &rules,
            &mut shapes,
            &mut HashMap::new(),
            &ports,
            &flows,
            &mut health,
            &mut global_q,
            &shared,
        );
        assert_eq!(health.sent, 3);
        assert!(matches!(
            shapes.values().next().unwrap().q_up.len(),
            641 | 655
        ));
        // No room at all (global queue full, this queue
        // empty, lane spent, debt owed): control still sends
        // at once, fail-open — never dropped.
        {
            let shape = shapes.values_mut().next().unwrap();
            shape.q_up.clear();
            shape.q_up_bytes = 0;
        }
        global_q = GLOBAL_Q_MAX;
        let (pkt, addr) = syn();
        handle_pkt(
            fake_api(),
            7,
            &pkt,
            &addr,
            &rules,
            &mut shapes,
            &mut HashMap::new(),
            &ports,
            &flows,
            &mut health,
            &mut global_q,
            &shared,
        );
        assert_eq!(health.sent, 4);
    }

    #[test]
    fn capture_guard_closes_exactly_once_on_drop_and_explicitly() {
        use std::sync::atomic::AtomicUsize;
        static SHUTDOWNS: AtomicUsize = AtomicUsize::new(0);
        static CLOSES: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn counting_shutdown(_h: isize, _w: i32) -> i32 {
            SHUTDOWNS.fetch_add(1, Ordering::Relaxed);
            1
        }
        unsafe extern "system" fn counting_close(_h: isize) -> i32 {
            CLOSES.fetch_add(1, Ordering::Relaxed);
            1
        }
        let mut api = fake_api();
        api.shutdown = counting_shutdown;
        api.close = counting_close;
        // Unwind path: drop alone shuts down and closes,
        // and clears the live flag.
        let shared = EngineShared::new();
        {
            let _guard = CaptureGuard::new(api, 42, shared.clone());
            assert!(shared.session_live.load(Ordering::Relaxed));
        }
        assert_eq!(SHUTDOWNS.load(Ordering::Relaxed), 1);
        assert_eq!(CLOSES.load(Ordering::Relaxed), 1);
        assert!(!shared.session_live.load(Ordering::Relaxed));
        // Normal path: explicit close, drop is a no-op.
        {
            let mut guard = CaptureGuard::new(api, 43, shared.clone());
            guard.shutdown_both();
            guard.close_now();
            guard.close_now();
        }
        assert_eq!(SHUTDOWNS.load(Ordering::Relaxed), 2);
        assert_eq!(CLOSES.load(Ordering::Relaxed), 2);
        // Panic path: the guard still closes.
        let shared2 = shared.clone();
        let r = std::panic::catch_unwind(move || {
            let _guard = CaptureGuard::new(api, 44, shared2);
            panic!("session fault outside the shaper");
        });
        assert!(r.is_err());
        assert_eq!(CLOSES.load(Ordering::Relaxed), 3);
        assert!(!shared.session_live.load(Ordering::Relaxed));
    }

    #[test]
    fn live_flow_slot_only_its_generation_clears_it() {
        let mut slot = LiveFlowSlot::default();
        assert_eq!(slot.target(), None);
        let g1 = slot.publish(10);
        assert_eq!(slot.target(), Some((g1, 10)));
        // A stale generation cannot clear the live handle.
        assert!(!slot.clear(g1 + 99));
        assert_eq!(slot.target(), Some((g1, 10)));
        assert!(slot.clear(g1));
        assert_eq!(slot.target(), None);
        // The next handle is a new generation, even if the
        // driver reused the same value.
        let g2 = slot.publish(10);
        assert!(g2 > g1);
        assert!(!slot.clear(g1));
        assert_eq!(slot.target(), Some((g2, 10)));
    }

    #[test]
    fn tiny_first_fragment_is_attributed_and_portless_one_poisons() {
        let (snap, shared, addr) = rollback_with_blocked();
        // 8-byte first fragment from the blocked app:
        // ports readable, owner named, hand-back refuses,
        // and the seed attributes the later fragment.
        let (mut first, _) = tcp_packet(5001, 0);
        first.truncate(20 + 8);
        first[2..4].copy_from_slice(&28u16.to_be_bytes());
        first[4..6].copy_from_slice(&0x2222u16.to_be_bytes());
        first[6] = 0x20;
        let (info, _, path, _) =
            packet_owner(&first, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert!(info.has_ports && !info.frag_poisoned);
        assert_eq!(path.as_deref(), Some("c:\\blocked.exe"));
        assert_eq!(
            hand_back_step(&first, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        let (mut later, _) = tcp_packet(0, 100);
        later[4..6].copy_from_slice(&0x2222u16.to_be_bytes());
        later[7] = 0xB9;
        assert_eq!(
            hand_back_step(&later, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        // Portless tiny first fragment: nobody can be
        // named, so it drops and poisons its datagram.
        let (mut tiny, _) = tcp_packet(5001, 0);
        tiny.truncate(20 + 2);
        tiny[2..4].copy_from_slice(&22u16.to_be_bytes());
        tiny[4..6].copy_from_slice(&0x3333u16.to_be_bytes());
        tiny[6] = 0x20;
        let (info, _, path, _) =
            packet_owner(&tiny, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert!(info.frag_poisoned);
        assert_eq!(path, None);
        assert_eq!(
            hand_back_step(&tiny, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        let (mut later, _) = tcp_packet(0, 100);
        later[4..6].copy_from_slice(&0x3333u16.to_be_bytes());
        later[7] = 0xB9;
        assert_eq!(
            hand_back_step(&later, &addr, &snap, &shared),
            HeldStep::DropBlocked
        );
        // Non-fragment unparseable still passes fail-open.
        assert_eq!(
            hand_back_step(&[0u8; 4], &addr, &snap, &shared),
            HeldStep::Send
        );
    }

    #[test]
    fn shared_socket_poison_and_table_disagreement_attribute_to_neither() {
        let a: AppKey = Arc::from("c:\\a.exe");
        let b: AppKey = Arc::from("c:\\b.exe");
        // Agreement attributes; single-table claims do.
        assert_eq!(
            combine_owner(Some(Some(a.clone())), Some(Some(a.clone()))),
            Some(Some(a.clone()))
        );
        assert_eq!(
            combine_owner(Some(Some(a.clone())), None),
            Some(Some(a.clone()))
        );
        assert_eq!(
            combine_owner(None, Some(Some(b.clone()))),
            Some(Some(b.clone()))
        );
        assert_eq!(combine_owner(None, None), None);
        // Socket-table Shared poison beats a flow claim:
        // the pre-existing shared-port flow must not take
        // the claimer's rule.
        assert_eq!(combine_owner(Some(Some(a.clone())), Some(None)), Some(None));
        assert_eq!(combine_owner(Some(None), Some(Some(a.clone()))), Some(None));
        // Outright disagreement attributes to neither.
        assert_eq!(combine_owner(Some(Some(a)), Some(Some(b))), Some(None));
    }

    #[test]
    fn publish_block_is_immediate_and_stale_tick_cannot_undo_it() {
        let shared = EngineShared::new();
        shared.publish(Policy {
            caps: vec![("c:\\cap.exe".to_string(), 1000)],
            boosted: vec![],
            blocked: vec![],
            any: true,
        });
        let seen = shared.block_version();
        shared.publish_block("c:\\bad.exe", true);
        // Caps survive, block lands at once.
        let pol = lock(&shared.policy).clone();
        assert_eq!(pol.blocked, vec!["c:\\bad.exe".to_string()]);
        assert_eq!(pol.caps.len(), 1);
        assert!(pol.any);
        // A tick that read rules before the block cannot
        // publish its stale policy over it.
        let stale = Policy {
            caps: vec![("c:\\cap.exe".to_string(), 2000)],
            boosted: vec![],
            blocked: vec![],
            any: true,
        };
        assert!(!shared.publish_if_block_version(stale, seen));
        assert_eq!(lock(&shared.policy).blocked.len(), 1);
        // A fresh tick publishes normally; unblock too.
        let fresh_seen = shared.block_version();
        let fresh = Policy {
            caps: vec![("c:\\cap.exe".to_string(), 2000)],
            boosted: vec![],
            blocked: vec!["c:\\bad.exe".to_string()],
            any: true,
        };
        assert!(shared.publish_if_block_version(fresh, fresh_seen));
        shared.publish_block("c:\\bad.exe", false);
        assert!(lock(&shared.policy).blocked.is_empty());
        // Block alone never opens the capture.
        let shared = EngineShared::new();
        shared.publish_block("c:\\bad.exe", true);
        assert!(!lock(&shared.policy).any);
    }

    #[test]
    fn refresh_ask_is_rate_limited_exactly() {
        assert!(refresh_due(0, 1));
        assert!(!refresh_due(1_000_000_000, 1_099_999_999));
        assert!(refresh_due(1_000_000_000, 1_100_000_000));
    }

    #[test]
    fn stop_and_wait_is_bounded_and_true_when_idle() {
        let shared = EngineShared::new();
        assert!(shared.stop_and_wait(Duration::from_millis(50)));
        assert!(shared.stop.load(Ordering::Relaxed));
        // A live session that never closes: bounded false.
        shared.session_live.store(true, Ordering::Relaxed);
        let t0 = Instant::now();
        assert!(!shared.stop_and_wait(Duration::from_millis(60)));
        assert!(t0.elapsed() < Duration::from_secs(2));
        shared.session_live.store(false, Ordering::Relaxed);
        assert!(shared.stop_and_wait(Duration::from_millis(50)));
    }

    #[test]
    fn send_breakers_are_per_thread_exactly() {
        unsafe extern "system" fn failing_send(
            _h: isize,
            _d: *const u8,
            _l: u32,
            sent: *mut u32,
            _a: *const u8,
        ) -> i32 {
            unsafe { *sent = 0 };
            0
        }
        let mut api = fake_api();
        api.send = failing_send;
        let addr = [0u8; ADDR_LEN];
        let mut scheduler = SendHealth::default();
        let mut reader = SendHealth::default();
        for _ in 0..SEND_FAIL_LIMIT - 1 {
            assert!(!scheduler.send(api, 7, b"x", &addr));
        }
        assert!(!scheduler.broken());
        // Reader successes no longer reset the scheduler.
        unsafe extern "system" fn ok_send(
            _h: isize,
            _d: *const u8,
            l: u32,
            sent: *mut u32,
            _a: *const u8,
        ) -> i32 {
            unsafe { *sent = l };
            1
        }
        let mut ok_api = fake_api();
        ok_api.send = ok_send;
        assert!(reader.send(ok_api, 7, b"x", &addr));
        assert_eq!(scheduler.consecutive_failures, SEND_FAIL_LIMIT - 1);
        assert!(!scheduler.send(api, 7, b"x", &addr));
        assert!(scheduler.broken());
        assert!(!reader.broken());
    }

    #[test]
    fn eviction_keeps_newest_half_and_shared_poison() {
        let mut claims = attrib::FlowClaims::<SockKey, AppKey>::default();
        let mut f: HashMap<SockKey, Option<AppKey>> = HashMap::new();
        let mut order: VecDeque<(u64, u64, Vec<SockKey>)> = VecDeque::new();
        let mut live_gen: HashMap<u64, u64> = HashMap::new();
        let key = |port: u16| (17u8, false, [0u8; 16], port);
        // Endpoint 0 is the oldest and shared (two apps):
        // its poison must survive eviction.
        for (ep, port, app) in [(0u64, 1000u16, "c:\\a.exe"), (1, 1000, "c:\\b.exe")] {
            let app: AppKey = Arc::from(app);
            let updates = claims.establish(ep, vec![key(port)], app);
            apply_flow_updates(&mut f, updates);
            live_gen.insert(ep, ep + 1);
            order.push_back((ep, ep + 1, vec![key(port)]));
        }
        assert_eq!(f.get(&key(1000)), Some(&None));
        for ep in 2..12u64 {
            let port = 1000 + ep as u16;
            let app: AppKey = Arc::from("c:\\a.exe");
            let updates = claims.establish(ep, vec![key(port)], app);
            apply_flow_updates(&mut f, updates);
            live_gen.insert(ep, ep + 1);
            order.push_back((ep, ep + 1, vec![key(port)]));
        }
        assert_eq!(claims.len(), 11);
        evict_flow_claims(&mut claims, &mut order, &mut live_gen, &mut f, 5);
        assert!(claims.len() <= 5, "len {}", claims.len());
        // Shared poison kept, newest claims kept, oldest
        // unshared evicted.
        assert_eq!(f.get(&key(1000)), Some(&None));
        assert!(f.contains_key(&key(1011)));
        assert!(!f.contains_key(&key(1002)));
    }

    #[test]
    fn revived_shape_keeps_debt_and_expired_starts_fresh() {
        let path: AppKey = Arc::from("c:\\cap.exe");
        let mut tombstones: HashMap<AppKey, ShapeDebt> = HashMap::new();
        let mut shape = AppShape::new(10_000);
        let now = now_ns();
        shape.up.delay(now, 16_200);
        assert!(shape.up.wait(now) > 0);
        tombstones.insert(
            path.clone(),
            ShapeDebt {
                up: shape.up.clone(),
                down: shape.down.clone(),
                lanes: shape.lanes.clone(),
                cap: 10_000,
                at: Instant::now(),
            },
        );
        let revived = revive_shape(&mut tombstones, &path, 10_000);
        assert_eq!(revived.up.wait(now), shape.up.wait(now));
        assert!(tombstones.is_empty());
        // Expired tombstone: fresh shape, no debt.
        tombstones.insert(
            path.clone(),
            ShapeDebt {
                up: shape.up.clone(),
                down: shape.down.clone(),
                lanes: shape.lanes.clone(),
                cap: 10_000,
                at: Instant::now() - DEBT_WINDOW - Duration::from_secs(1),
            },
        );
        let fresh = revive_shape(&mut tombstones, &path, 10_000);
        assert_eq!(fresh.up.wait(now_ns()), 0);
    }

    #[test]
    fn boost_marking_is_outbound_only() {
        let (mut pkt, _) = tcp_packet(5002, 10);
        let info = pkt::parse(&pkt).unwrap();
        mark_boost(&mut pkt, &info, false);
        assert_ne!(pkt[1] >> 2, 46, "inbound must not be marked");
        mark_boost(&mut pkt, &info, true);
        assert_eq!(pkt[1] >> 2, 46, "outbound is marked EF");
    }

    #[test]
    fn shaper_paces_caps_passes_bystanders_marks_boost() {
        let (script_tx, script_rx): (ScriptTx, ScriptRx) = channel();
        *lock(&SCRIPT) = Some(script_rx);
        lock(&SENT).clear();
        FAKE_STOP.store(false, Ordering::Relaxed);

        let shared = EngineShared::new();
        let capped: AppKey = Arc::from("c:\\capped.exe");
        let boosted: AppKey = Arc::from("c:\\boosted.exe");
        let bystander: AppKey = Arc::from("c:\\plain.exe");
        let mut ports: HashMap<SockKey, Option<AppKey>> = HashMap::new();
        let mut local = [0u8; 16];
        local[..4].copy_from_slice(&[10, 0, 0, 2]);
        ports.insert((6, false, local, 5001), Some(capped.clone()));
        ports.insert((6, false, local, 5002), Some(boosted.clone()));
        ports.insert((6, false, local, 5003), Some(bystander.clone()));
        shared.publish_ports(Arc::new(ports));
        let policy = Policy {
            caps: vec![("c:\\capped.exe".to_string(), 100_000)],
            boosted: vec!["c:\\boosted.exe".to_string()],
            blocked: vec![],
            any: true,
        };
        shared.publish(policy.clone());

        let sh = shared.clone();
        let pol2 = policy.clone();
        let (done_tx, done_rx) = channel();
        let th = std::thread::spawn(move || {
            let r = shaper(fake_api(), 7, &sh, &pol2);
            let _ = done_tx.send(r);
        });

        // Interleave: 30 bystander, 40 capped (1500 B each),
        // 20 boosted.
        for i in 0..40 {
            script_tx.send(tcp_packet(5001, 1460)).unwrap();
            if i < 30 {
                script_tx.send(tcp_packet(5003, 1460)).unwrap();
            }
            if i < 20 {
                script_tx.send(tcp_packet(5002, 1460)).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
        shared.publish(Policy::default());
        let res = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("shaper must finish");
        assert!(res.is_none(), "shaper error: {res:?}");
        FAKE_STOP.store(true, Ordering::Relaxed);
        let _ = th.join();

        let sent = lock(&SENT);
        let by: Vec<_> = sent.iter().filter(|(_, p)| sport_of(p) == 5003).collect();
        let cap: Vec<_> = sent.iter().filter(|(_, p)| sport_of(p) == 5001).collect();
        let boo: Vec<_> = sent.iter().filter(|(_, p)| sport_of(p) == 5002).collect();
        assert_eq!(by.len(), 30, "every bystander packet must pass");
        assert_eq!(cap.len(), 40, "no capped packet may be lost at this volume");
        assert_eq!(boo.len(), 20, "every boosted packet must pass");
        // Boosted packets leave with DSCP EF set.
        assert!(
            boo.iter().all(|(_, p)| p[1] >> 2 == 46),
            "boost must mark EF"
        );
        // Capped pacing: 40 x ~1544 wire bytes at 100 KB/s —
        // the tail must be spread over hundreds of ms, and the
        // bystanders must not be stuck behind them.
        let first_cap = cap.first().unwrap().0;
        let last_cap = cap.last().unwrap().0;
        assert!(
            last_cap.duration_since(first_cap) >= Duration::from_millis(300),
            "cap must pace, spread was {:?}",
            last_cap.duration_since(first_cap)
        );
        let last_by = by.last().unwrap().0;
        assert!(
            last_by.duration_since(first_cap) < Duration::from_millis(300),
            "bystanders must not wait on the capped queue"
        );
    }
}
