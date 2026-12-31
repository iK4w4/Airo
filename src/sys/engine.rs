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
    due_step, flush_step, held_step, reader_step, restart_wait, DueStep, HeldStep, ReaderStep,
    RestartBackoff,
};
use crate::core::shape::{
    queue_fits, rescaled_due, wire_len, Lanes, Pacer, LANE_BURST_NS, MAX_WAIT_NS,
};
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
    /// Session generation for flow attribution. A flow
    /// thread whose join timed out (wedged in the driver)
    /// can outlive its session; its updates and its
    /// rollback must not land in the next session's table.
    /// Bumped under the flows lock at session start, and
    /// every flow write checks it under the same lock.
    pub flow_epoch: AtomicU64,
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
            flow_epoch: AtomicU64::new(0),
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
            // Inside the policy lock: publish_if_block_version
            // checks the version under the same lock, so the
            // edit and its version move as one. Bumped after
            // the drop, a sampler tick could slip in between,
            // see the old version, and publish its stale
            // policy over the block just applied.
            self.block_version.fetch_add(1, Ordering::Release);
        }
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
        self.stop.store(true, Ordering::Release);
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

    /// Start a flow-attribution generation: bump the epoch
    /// and clear the table as one step under the flows
    /// lock, so a detached flow thread from the previous
    /// session either applied before this (and is cleared
    /// here) or applies after (and is refused by epoch).
    fn begin_flow_epoch(&self) -> u64 {
        let mut f = lock(&self.flows);
        let epoch = self.flow_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        if !f.is_empty() {
            *f = Arc::new(HashMap::new());
            drop(f);
            self.flows_version.fetch_add(1, Ordering::Release);
        }
        epoch
    }

    fn flow_epoch_current(&self, epoch: u64) -> bool {
        self.flow_epoch.load(Ordering::Acquire) == epoch
    }

    /// Apply flow updates only if they belong to the live
    /// generation. False means the session was superseded
    /// and the caller must stop, not keep writing.
    fn apply_flow_updates_if_epoch(
        &self,
        epoch: u64,
        updates: Vec<(SockKey, Option<Option<AppKey>>)>,
    ) -> bool {
        if updates.is_empty() {
            return self.flow_epoch_current(epoch);
        }
        let mut f = lock(&self.flows);
        if !self.flow_epoch_current(epoch) {
            return false;
        }
        apply_flow_updates(Arc::make_mut(&mut f), updates);
        drop(f);
        self.flows_version.fetch_add(1, Ordering::Release);
        true
    }

    /// Roll claims back only for the live generation: a
    /// detached previous-session flow thread exiting late
    /// must not clear the current session's table.
    fn clear_flows_if_epoch(&self, epoch: u64) {
        let mut f = lock(&self.flows);
        if self.flow_epoch_current(epoch) && !f.is_empty() {
            *f = Arc::new(HashMap::new());
            drop(f);
            self.flows_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Wait up to `ms`, returning early when stop is set or
    /// the policy version moves past `since_version` (the
    /// version the caller read before deciding to wait).
    /// The condvar alone missed wakeups: a publish or stop
    /// that notified before this wait began was gone, and
    /// the engine slept the whole idle second — or the
    /// whole restart backoff, up to 25 s — over a policy
    /// already sitting there. Short slices re-check the
    /// predicate itself, so the notify is only a latency
    /// shortcut and a missed one costs at most one slice.
    fn wait_wake(&self, ms: u64, since_version: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            if self.stop.load(Ordering::Relaxed)
                || self.policy_version.load(Ordering::Acquire) != since_version
            {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let g = lock(&self.wake_m);
            let _ = self
                .wake
                .wait_timeout(g, left.min(Duration::from_millis(50)));
        }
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
/// Scheduler (or busy-reader) silence after which the
/// watchdog force-ends the session. Must stay below the
/// driver queue time, with margin for the shutdown and
/// drain: at the old 4 s the driver had already dropped
/// queued packets a full queue-time before the watchdog
/// fired. The scheduler heartbeats every loop (50 ms at
/// most) and inside long flushes, so 1.5 s is thirty
/// missed beats, never a busy flush.
const WATCHDOG_NS: u64 = 1_500_000_000;
const _: () = assert!(WATCHDOG_NS < QUEUE_TIME_MS * 1_000_000);
/// Grace between the watchdog's RECV shutdown (new
/// queueing stops, queued packets drain, the scheduler's
/// flush keeps its send side) and its BOTH shutdown
/// (a send wedged in the driver gets its last unblock).
const WATCHDOG_GRACE_NS: u64 = 1_000_000_000;
/// How long session end waits for the reader / flow
/// thread before proceeding to flush and close without
/// it. The joins used to be unbounded, before the flush
/// and the close: one thread wedged in the driver held
/// the capture open and the machine's traffic hostage
/// forever. A thread that outlives the wait is detached
/// and fenced by the capture gate (reader) and the flow
/// epoch (flow), so it cannot touch the next session.
const JOIN_WAIT: Duration = Duration::from_millis(750);

struct Packet {
    data: Vec<u8>,
    addr: [u8; ADDR_LEN],
}

/// One session's capture gate: set dead the moment the
/// handle is closed, checked under the send lock before
/// every send. A reader detached by a timed-out join
/// wakes to a dead gate and never sends (or shuts down)
/// a handle value the next session may have reused.
/// The closer takes the send lock before closing, so no
/// send is in flight across the close — except a send
/// wedged in the driver, where the closer stops waiting
/// (bounded) and closes anyway: that in-flight call
/// already entered the driver on the old handle, and
/// every later send is fenced by the dead flag.
struct CaptureGate {
    dead: AtomicBool,
    send_lock: Mutex<()>,
}

impl CaptureGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dead: AtomicBool::new(false),
            send_lock: Mutex::new(()),
        })
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn mark_dead(&self) {
        self.dead.store(true, Ordering::Release);
    }
}

/// One counter set per sending thread. The scheduler and
/// the reader each own one: reader hand-back successes
/// used to reset the scheduler's consecutive failures, so
/// a scheduler send path failing on every held packet
/// never tripped the breaker while overflow traffic kept
/// succeeding beside it.
struct SendHealth {
    consecutive_failures: u32,
    /// Leaky failure score: +4 per failure, -1 per
    /// success, tripping at 4 * SEND_FAIL_LIMIT. The
    /// consecutive counter alone never tripped on an
    /// intermittent send path (fail, succeed, fail, ...)
    /// losing half the machine's packets forever; the
    /// score trips on any sustained failure rate above
    /// one in five, while a burst that recovers decays.
    score: u32,
    sent: u64,
    failed: u64,
    gate: Arc<CaptureGate>,
}

impl Default for SendHealth {
    fn default() -> Self {
        Self::with_gate(CaptureGate::new())
    }
}

impl SendHealth {
    fn with_gate(gate: Arc<CaptureGate>) -> Self {
        Self {
            consecutive_failures: 0,
            score: 0,
            sent: 0,
            failed: 0,
            gate,
        }
    }

    fn record(&mut self, ok: bool) -> bool {
        if ok {
            self.consecutive_failures = 0;
            self.score = self.score.saturating_sub(1);
            self.sent += 1;
            true
        } else {
            self.consecutive_failures += 1;
            self.score += 4;
            self.failed += 1;
            false
        }
    }

    fn send(&mut self, a: Api, handle: isize, data: &[u8], addr: &[u8; ADDR_LEN]) -> bool {
        // Dead check and send under one lock: the closer
        // marks dead, then takes this lock before closing,
        // so a send either completes on the live handle or
        // never starts. A dead-gate refusal is not a send
        // failure and does not feed the breaker.
        let gate = self.gate.clone();
        let _g = lock(&gate.send_lock);
        if gate.is_dead() {
            return false;
        }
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
        self.record(ok != 0 && sent as usize == data.len())
    }

    fn broken(&self) -> bool {
        self.consecutive_failures >= SEND_FAIL_LIMIT || self.score >= 4 * SEND_FAIL_LIMIT
    }
}

/// Wait, bounded, for a session thread's done signal.
/// False means it is wedged (or gone without signalling)
/// and the caller proceeds without it.
fn wait_done(rx: &Receiver<()>, timeout: Duration) -> bool {
    rx.recv_timeout(timeout).is_ok()
}

/// What the independent watchdog does this tick. It runs
/// on its own thread, so a wedged scheduler is caught
/// even when no packet arrives to wake the reader's old
/// check, and a reader wedged mid-send (busy, no
/// progress) is caught even though its receive is the
/// thing that normally proves it alive. A reader idle in
/// receive is not busy and never trips this.
#[derive(Clone, Copy, PartialEq, Debug)]
enum WatchdogStep {
    None,
    ShutdownRecv,
    ShutdownBoth,
}

fn watchdog_step(
    now: u64,
    scheduler_heartbeat: u64,
    reader_busy: bool,
    reader_progress: u64,
    fired_at: Option<u64>,
    both_done: bool,
) -> WatchdogStep {
    let stale = (scheduler_heartbeat != 0 && now.saturating_sub(scheduler_heartbeat) > WATCHDOG_NS)
        || (reader_busy
            && reader_progress != 0
            && now.saturating_sub(reader_progress) > WATCHDOG_NS);
    if !stale {
        return WatchdogStep::None;
    }
    match fired_at {
        None => WatchdogStep::ShutdownRecv,
        Some(t) if !both_done && now.saturating_sub(t) >= WATCHDOG_GRACE_NS => {
            WatchdogStep::ShutdownBoth
        }
        Some(_) => WatchdogStep::None,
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
    gate: Arc<CaptureGate>,
    flow_stop: Option<Arc<AtomicBool>>,
    flow_live: Option<Arc<Mutex<LiveFlowSlot>>>,
}

impl CaptureGuard {
    fn new(a: Api, handle: isize, shared: Arc<EngineShared>, gate: Arc<CaptureGate>) -> Self {
        shared.session_live.store(true, Ordering::Release);
        Self {
            a,
            handle: Some(handle),
            shared,
            gate,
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
    /// The gate is marked dead first, then the send lock
    /// is taken (bounded: a send wedged in the driver
    /// must not hold the close hostage either), so no
    /// detached thread can send on the closed handle or
    /// on a later session's reuse of its value.
    fn close_now(&mut self) {
        if let Some(h) = self.handle.take() {
            self.gate.mark_dead();
            let deadline = Instant::now() + Duration::from_millis(500);
            let _g = loop {
                match self.gate.send_lock.try_lock() {
                    Ok(g) => break Some(g),
                    Err(std::sync::TryLockError::Poisoned(e)) => break Some(e.into_inner()),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if Instant::now() >= deadline {
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            };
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
        // Read before the policy: any publish after this
        // point moves the version, so the waits below return
        // at once instead of sleeping over a policy that
        // arrived while the load/open was failing (see
        // wait_wake).
        let pol_ver = shared.policy_version.load(Ordering::Acquire);
        let pol = lock(&shared.policy).clone();
        if !pol.any {
            shared.set_state(EngineState::Idle);
            shared.wait_wake(1000, pol_ver);
            continue;
        }
        if api.is_none() {
            match driver::load(&exe_dir, writable) {
                Ok(a) => api = Some(a),
                Err(e) => {
                    shared.set_state(EngineState::Unavailable(e));
                    let (wait, next) = restart_wait(backoff, None);
                    shared.wait_wake(wait * 1000, pol_ver);
                    backoff = next;
                    continue;
                }
            }
        }
        let a = api.unwrap();
        let filter = b"(tcp or udp) and !loopback\0";
        // Final stop check and the live store serialize with
        // stop_and_wait's wake_m notification: either stop
        // lands first and no capture opens, or session_live
        // is set and stop_and_wait polls it through the
        // open-to-guard window. Checking stop only at the
        // loop top let stop_and_wait return true in between,
        // after which a capture opened anyway.
        {
            let _g = lock(&shared.wake_m);
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            shared.session_live.store(true, Ordering::Release);
        }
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
            shared.wait_wake(wait * 1000, pol_ver);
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
        let gate = CaptureGate::new();
        let mut guard = CaptureGuard::new(a, handle, shared.clone(), gate.clone());
        let handle = guard.handle();
        configure(a, handle);
        // New flow generation before the supervisor spawns:
        // a detached flow thread from the last session is
        // fenced from this session's table from here on.
        let flow_epoch = shared.begin_flow_epoch();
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
        let (flow_done_tx, flow_done_rx) = sync_channel::<()>(1);
        let _ft = {
            let fs = shared.clone();
            let stop = flow_stop.clone();
            let live = flow_live.clone();
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    flow_supervisor(a, fs, stop, live, flow_epoch)
                }));
                let _ = flow_done_tx.send(());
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
        let err = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shaper(a, handle, &shared, &pol, &gate))) {
            Ok(e) => e,
            Err(_) => Some("The traffic engine hit a fault and restarted. Rules were paused for a moment; your connection stayed up.".to_string()),
        };
        // The backoff wait below wakes on a publish after
        // the session ended, not on one the session already
        // applied: capture the version here, before cleanup.
        let ended_ver = shared.policy_version.load(Ordering::Acquire);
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
        // Bounded: a flow thread wedged in the driver must
        // not hold the capture close hostage. If it outlives
        // the wait it is detached, fenced by its epoch, and
        // closes its own flow handle when it wakes.
        let _ = wait_done(&flow_done_rx, JOIN_WAIT);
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
            shared.wait_wake(wait * 1000, ended_ver);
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
/// shuts the capture down and the session fails open. The
/// watchdog thread covers the cases this check cannot see
/// (no traffic arriving, this thread itself wedged mid-send);
/// `busy`/`progress` are how it tells a wedged reader from
/// one idle in receive.
#[allow(clippy::too_many_arguments)]
fn reader_loop(
    a: Api,
    handle: isize,
    tx: SyncSender<Packet>,
    stop: Arc<AtomicBool>,
    heartbeat: Arc<AtomicU64>,
    health: Arc<Mutex<SendHealth>>,
    shared: Arc<EngineShared>,
    gate: Arc<CaptureGate>,
    busy: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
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
    let mut snap_cache: Option<RollbackCache> = None;
    loop {
        if gate.is_dead() {
            // Detached past a timed-out join and the handle
            // is closed: never touch it (or its reuse) again.
            return;
        }
        busy.store(false, Ordering::Relaxed);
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
        if gate.is_dead() {
            return;
        }
        busy.store(true, Ordering::Relaxed);
        progress.store(now_ns(), Ordering::Relaxed);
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
            shutdown_recv_if_live(a, handle, &gate);
            {
                let snap = rollback_cached(&mut snap_cache, &shared, true);
                hand_back(
                    a,
                    handle,
                    &health,
                    &buf[..len as usize],
                    &addr,
                    snap,
                    &shared,
                    &gate,
                );
            }
            drain_queue(
                a,
                handle,
                &health,
                &mut buf,
                &mut addr,
                &mut snap_cache,
                &shared,
                &gate,
                &progress,
            );
            // RECV only, even when this thread's sends are
            // broken: SHUTDOWN_BOTH here also killed the
            // scheduler's send side, so its session-end
            // flush of held and channel packets failed on
            // a handle the reader had already shut. The
            // scheduler flushes, then run() shuts both
            // ways and closes.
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
                let snap = rollback_cached(&mut snap_cache, &shared, false);
                hand_back(a, handle, &health, &p.data, &p.addr, snap, &shared, &gate);
                if lock(&health).broken() {
                    // The reader's own send path is broken:
                    // end the session fail-open instead of
                    // dropping every overflow packet quietly.
                    // RECV only: new queueing stops and the
                    // channel closing behind this return ends
                    // the scheduler, whose flush still needs
                    // the send side SHUTDOWN_BOTH would kill.
                    // run() shuts both ways and closes after
                    // that flush, freeing whatever the driver
                    // still queues.
                    shutdown_recv_if_live(a, handle, &gate);
                    return;
                }
            }
            Err(TrySendError::Disconnected(p)) => {
                // The scheduler is gone: hand this packet and
                // the queued rest back instead of dropping
                // them on the way out.
                shutdown_recv_if_live(a, handle, &gate);
                {
                    let snap = rollback_cached(&mut snap_cache, &shared, true);
                    hand_back(a, handle, &health, &p.data, &p.addr, snap, &shared, &gate);
                }
                drain_queue(
                    a,
                    handle,
                    &health,
                    &mut buf,
                    &mut addr,
                    &mut snap_cache,
                    &shared,
                    &gate,
                    &progress,
                );
                // RECV only, as above: the scheduler's
                // flush keeps its send side; run() closes.
                return;
            }
        }
    }
}

/// Shutdown that cannot land on a closed (possibly
/// reused) handle: dead check and shutdown under the
/// send lock the closer takes before closing. The lock is
/// taken with a bound, not waited on forever: a send
/// wedged in the driver holds it, and unblocking that
/// send is the watchdog's whole job — blocking behind it
/// would leave the capture diverting into a dead queue.
/// Past the bound with the gate still live, the shutdown
/// goes directly: the closer marks the gate dead before
/// it closes, so a live gate means the handle is still
/// this session's, and fail-open outranks the remaining
/// sliver of reuse race. A dead gate is never shut down.
fn shutdown_if_live(a: Api, handle: isize, gate: &CaptureGate, how: i32) {
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match gate.send_lock.try_lock() {
            Ok(_g) => {
                if !gate.is_dead() {
                    unsafe { (a.shutdown)(handle, how) };
                }
                return;
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                let _g = e.into_inner();
                if !gate.is_dead() {
                    unsafe { (a.shutdown)(handle, how) };
                }
                return;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if gate.is_dead() {
                    return;
                }
                if Instant::now() >= deadline {
                    if !gate.is_dead() {
                        unsafe { (a.shutdown)(handle, how) };
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn shutdown_recv_if_live(a: Api, handle: isize, gate: &CaptureGate) {
    shutdown_if_live(a, handle, gate, SHUTDOWN_RECV);
}

/// Reinject everything the driver still queues, until the
/// queue is empty (receive fails) or the handle dies. Only
/// called after a RECV shutdown, so no new packets join the
/// queue and the drain always ends. The snapshot is
/// re-checked per packet: a Block (or an attribution
/// claim) landing mid-drain used to leak the rest of the
/// queue under the snapshot taken at drain start.
#[allow(clippy::too_many_arguments)]
fn drain_queue(
    a: Api,
    handle: isize,
    health: &Mutex<SendHealth>,
    buf: &mut [u8],
    addr: &mut [u8; ADDR_LEN],
    snap_cache: &mut Option<RollbackCache>,
    shared: &EngineShared,
    gate: &CaptureGate,
    progress: &AtomicU64,
) {
    loop {
        if gate.is_dead() {
            return;
        }
        progress.store(now_ns(), Ordering::Relaxed);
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
        if ok == 0 || gate.is_dead() {
            return;
        }
        if len == 0 || len as usize > buf.len() {
            continue;
        }
        progress.store(now_ns(), Ordering::Relaxed);
        let snap = rollback_cached(snap_cache, shared, true);
        hand_back(
            a,
            handle,
            health,
            &buf[..len as usize],
            addr,
            snap,
            shared,
            gate,
        );
        if lock(health).broken() {
            // Sends are failing outright: stop draining
            // into a dead path. RECV is already shut, the
            // scheduler flushes what it holds, and run()
            // closing the capture hands whatever the
            // driver still queues back untouched.
            return;
        }
    }
}

/// Rules and attribution as they stand when a session rolls
/// back: the hand-back paths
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

/// (policy, ports, flows versions, taken at, snapshot)
type RollbackCache = (u64, u64, u64, Instant, Rollback);

/// One cached rollback for every hand-back path. Always
/// refreshed on a policy change (a snapshot from before
/// it could hand a newly blocked app its packets back)
/// and at most every 2 s besides, so the overflow path
/// never clones tables per packet. With `any_version`
/// (the session-end drain, bounded by the driver queue)
/// a ports or flows change refreshes too: an attribution
/// claim landing mid-drain names the blocked owner the
/// drain-start snapshot called unknown. Overflow with a
/// Block cached refreshes table changes at a 100 ms
/// cadence instead of the 2 s clock (see
/// core::policy::rollback_snapshot_stale).
fn rollback_cached<'c>(
    cache: &'c mut Option<RollbackCache>,
    shared: &EngineShared,
    any_version: bool,
) -> &'c Rollback {
    let pol = shared.policy_version.load(Ordering::Acquire);
    let ports = shared.ports_version.load(Ordering::Acquire);
    let flows = shared.flows_version.load(Ordering::Acquire);
    let stale = cache.as_ref().is_none_or(|(p, po, f, at, snap)| {
        crate::core::policy::rollback_snapshot_stale(
            *p != pol,
            *po != ports || *f != flows,
            any_version,
            snap.rules.values().any(|r| matches!(r, Rule::Drop)),
            at.elapsed().as_millis().min(u64::MAX as u128) as u64,
        )
    });
    if stale {
        *cache = Some((pol, ports, flows, Instant::now(), rollback_snapshot(shared)));
    }
    &cache.as_ref().unwrap().4
}

/// Rules for the session-end flush: the current policy's
/// rules, with the session's Blocks kept. Either source
/// alone leaks: the session's rules miss a Block that
/// landed after its last policy check (held and channel
/// packets handed back into the new block), and the
/// current policy alone drops the Block whose removal
/// ended the session (packets held under it delivered
/// anyway). A Block in either is a Block for the flush;
/// everyone else is handed back fail-open.
fn flush_rules(session: &HashMap<String, Rule>, current: &Policy) -> HashMap<String, Rule> {
    let mut m = rules_of(current);
    for (p, r) in session {
        if matches!(r, Rule::Drop) {
            m.insert(p.clone(), Rule::Drop);
        }
    }
    m
}

/// The flow table and the version it belongs to, read
/// version-first and retried if it moved (the policy
/// snapshot pattern in shaper): reading the version after
/// the clone let a writer land between the two, pairing
/// the old table with the new version, and the scheduler
/// then kept the stale table until the next flow change
/// happened to bump the version again.
fn flow_snapshot(shared: &EngineShared) -> (u64, Arc<HashMap<SockKey, Option<AppKey>>>) {
    loop {
        let ver = shared.flows_version.load(Ordering::Acquire);
        let flows = lock(&shared.flows).clone();
        if shared.flows_version.load(Ordering::Acquire) == ver {
            return (ver, flows);
        }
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
#[allow(clippy::too_many_arguments)]
fn hand_back(
    a: Api,
    handle: isize,
    health: &Mutex<SendHealth>,
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    snap: &Rollback,
    shared: &EngineShared,
    gate: &CaptureGate,
) {
    // A detached reader past the close hands nothing
    // back: the handle is gone (or reused), and the
    // driver already freed what it still queued.
    if gate.is_dead() {
        return;
    }
    if hand_back_step(data, addr, snap, shared) == HeldStep::Send {
        lock(health).send(a, handle, data, addr);
    }
}

/// Returns Some(error) if the loop died unexpectedly.
fn shaper(
    a: Api,
    handle: isize,
    shared: &Arc<EngineShared>,
    _initial: &Policy,
    gate: &Arc<CaptureGate>,
) -> Option<String> {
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
    // counters (see SendHealth), sharing the capture gate.
    let health = Arc::new(Mutex::new(SendHealth::with_gate(gate.clone())));
    let reader_health = Arc::new(Mutex::new(SendHealth::with_gate(gate.clone())));
    let heartbeat = Arc::new(AtomicU64::new(now_ns()));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_busy = Arc::new(AtomicBool::new(false));
    let reader_progress = Arc::new(AtomicU64::new(0));
    // Set by the watchdog when it force-ends the session;
    // the scheduler breaks on it at its next loop top.
    let wedged = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::new(AtomicBool::new(false));
    let (tx, rx): (SyncSender<Packet>, Receiver<Packet>) = sync_channel(CHANNEL_CAP);
    let (reader_done_tx, reader_done_rx) = sync_channel::<()>(1);
    let _reader = {
        let (stop2, hb2, h2, sh2, g2, b2, p2) = (
            reader_stop.clone(),
            heartbeat.clone(),
            reader_health.clone(),
            shared.clone(),
            gate.clone(),
            reader_busy.clone(),
            reader_progress.clone(),
        );
        std::thread::spawn(move || {
            reader_loop(a, handle, tx, stop2, hb2, h2, sh2, g2, b2, p2);
            let _ = reader_done_tx.send(());
        })
    };
    // The independent watchdog: neither the reader's
    // packet-arrival check nor the scheduler can see every
    // wedge (scheduler dead with no traffic arriving;
    // reader dead mid-send). This thread only ever shuts
    // the capture down — RECV first, BOTH after the grace
    // — which stops new queueing and hands the network
    // back even if both session threads stay wedged; the
    // close itself stays with run()'s guard. It never
    // fires on a live session: the heartbeat moves every
    // loop and inside long flushes, and an idle reader is
    // not busy.
    {
        let (hb2, b2, p2, stop2, w2, done2, g2) = (
            heartbeat.clone(),
            reader_busy.clone(),
            reader_progress.clone(),
            reader_stop.clone(),
            wedged.clone(),
            watchdog_done.clone(),
            gate.clone(),
        );
        std::thread::spawn(move || {
            let mut fired_at: Option<u64> = None;
            let mut both_done = false;
            loop {
                if done2.load(Ordering::Relaxed) || g2.is_dead() {
                    return;
                }
                let now = now_ns();
                match watchdog_step(
                    now,
                    hb2.load(Ordering::Relaxed),
                    b2.load(Ordering::Relaxed),
                    p2.load(Ordering::Relaxed),
                    fired_at,
                    both_done,
                ) {
                    WatchdogStep::None => {}
                    // Through the same send-lock gate as
                    // every other shutdown: a bare dead
                    // check raced the closer — gate live at
                    // the check, handle closed and reused
                    // by the next session before the call,
                    // and the watchdog shut the new
                    // session's capture down.
                    WatchdogStep::ShutdownRecv => {
                        fired_at = Some(now);
                        w2.store(true, Ordering::Relaxed);
                        stop2.store(true, Ordering::Relaxed);
                        shutdown_if_live(a, handle, &g2, SHUTDOWN_RECV);
                    }
                    WatchdogStep::ShutdownBoth => {
                        both_done = true;
                        shutdown_if_live(a, handle, &g2, SHUTDOWN_BOTH);
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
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
        if wedged.load(Ordering::Relaxed) {
            break Some("Rate controls are off: the traffic engine stopped responding, so the capture was shut down and your connection was left untouched.".into());
        }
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
                // Heartbeat inside the flush: a long send
                // batch holding the health lock must not
                // read as a wedged scheduler to the reader
                // or the watchdog (the coupling that made
                // a busy flush force-end its own session).
                let mut beat = 0u32;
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
                                    beat += 1;
                                    if beat.is_multiple_of(256) {
                                        heartbeat.store(now_ns(), Ordering::Relaxed);
                                    }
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
            (flows_ver, flows_cache) = flow_snapshot(shared);
            flows_at = Instant::now();
            flows_force = false;
        }

        // Flush due packets first.
        let now = now_ns();
        let mut next_due = u64::MAX;
        {
            let mut h = lock(&health);
            let mut beat = 0u32;
            for s in shapes.values_mut() {
                for (dir, q) in [&mut s.q_up, &mut s.q_down].into_iter().enumerate() {
                    let mut removed = 0usize;
                    // Stale wins over due (see
                    // core::policy::due_step): after a
                    // scheduler stall the whole queue is
                    // both, and sending it late is the
                    // one outcome the stale bound exists
                    // to prevent.
                    while let Some(front) = q.front() {
                        match due_step(front.due, front.queued, now) {
                            DueStep::Send => {
                                let held = q.pop_front().unwrap();
                                removed += held.data.len();
                                global_q -= held.data.len();
                                beat += 1;
                                if beat.is_multiple_of(256) {
                                    heartbeat.store(now_ns(), Ordering::Relaxed);
                                }
                                h.send(a, handle, &held.data, &held.addr);
                            }
                            DueStep::DropStale => {
                                let held = q.pop_front().unwrap();
                                removed += held.data.len();
                                global_q -= held.data.len();
                            }
                            DueStep::Wait => {
                                next_due = next_due.min(front.due);
                                break;
                            }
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
    // The wait is bounded: a reader wedged in the driver
    // used to hold this flush (and run()'s close) hostage
    // forever. Past the wait it is detached and fenced by
    // the gate; the flush proceeds beside it and the close
    // frees whatever the driver still queues.
    reader_stop.store(true, Ordering::Relaxed);
    shutdown_recv_if_live(a, handle, gate);
    let _ = wait_done(&reader_done_rx, JOIN_WAIT);
    // Flush rules merge the session's Blocks with the
    // current policy's (see flush_rules): a Block that
    // landed after the session's last policy check must
    // drop held and channel packets, not leak them.
    let rules_flush = flush_rules(&rules, &lock(&shared.policy));
    heartbeat.store(now_ns(), Ordering::Relaxed);
    {
        let mut h = lock(&health);
        let mut beat = 0u32;
        for (p, s) in shapes.iter_mut() {
            // Fail open for everyone except a blocked app: its
            // held packets were delayed by Airo, and sending
            // them now would deliver traffic the Block exists
            // to stop (the filters only refuse new flows).
            if held_step(matches!(rules_flush.get(&**p), Some(Rule::Drop))) == HeldStep::DropBlocked
            {
                continue;
            }
            for q in [&mut s.q_up, &mut s.q_down] {
                for held in q.drain(..) {
                    beat += 1;
                    if beat.is_multiple_of(256) {
                        heartbeat.store(now_ns(), Ordering::Relaxed);
                    }
                    h.send(a, handle, &held.data, &held.addr);
                }
            }
        }
        // Packets the reader had already forwarded into the
        // channel are user-space too: closing the capture
        // would not free them, so they go back as well
        // (unshaped; the session is over either way).
        // Attribution is re-read fresh for this flush: the
        // caches are up to a throttle window (flows) or a
        // sampler tick (ports) behind, and a blocked app
        // whose claim landed in that window would be handed
        // its channel packets back as an unknown. The rules
        // are the merged flush rules above, Block exception
        // included from both the session and the policy
        // as it stands now.
        // Re-merge before the channel drain: a Block that
        // landed during the held flush above drops channel
        // packets too.
        let rules_flush = flush_rules(&rules_flush, &lock(&shared.policy));
        let ports_now = lock(&shared.ports).1.clone();
        let (_, flows_now) = flow_snapshot(shared);
        while let Ok(p) = rx.try_recv() {
            beat += 1;
            if beat.is_multiple_of(256) {
                heartbeat.store(now_ns(), Ordering::Relaxed);
            }
            // Same Block exception as the held queues above:
            // a blocked app's packet that reached the channel
            // is not handed back into its authorized flow.
            if flush_decision(
                &p.data,
                &p.addr,
                &ports_now,
                &flows_now,
                &rules_flush,
                shared,
            ) == HeldStep::Send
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
    // The watchdog stays armed through the flush above (a
    // wedged flush send is exactly its BOTH case) and
    // stands down only now; run()'s close marks the gate
    // dead, which also ends it if this never runs.
    watchdog_done.store(true, Ordering::Relaxed);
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
    // DNS rides the lane at any ordinary answer size, but
    // not at jumbo size: one 64 KB packet to port 53 took
    // the lane's full-bucket oversize allowance and left
    // the bucket tens of seconds in debt at a small cap
    // (every later game/DNS packet queued behind bulk),
    // while the pacer's capped clock forgave most of its
    // cost. Past 4 KB it queues paced like other data.
    let small = data.len() <= 128 || (remote_port == 53 && data.len() <= 4096);
    if small && s.lanes.try_take(outbound, now, wire) {
        // Charged as an immediate send, not through delay():
        // past a full bulk debt delay()'s cap forgave the
        // whole lane burst and the cap leaked by the lane
        // rate (see Pacer::charge_immediate).
        pacer.charge_immediate(now, wire);
        health.send(a, handle, data, addr);
        return false;
    }
    if pacer.wait(now) == 0 {
        let _ = pacer.delay(now, wire);
        health.send(a, handle, data, addr);
        return false;
    }
    // A full debt admits no more queue, control and
    // fragments included: past the cap every held packet
    // would share one due instant and flush as a burst of
    // seconds of budget. Refuse the newcomer uncharged
    // (its retransmit paces normally) rather than
    // head-dropping the oldest for it. One packet may
    // still queue on an empty queue, so debt the priority
    // lane ran up alone never drops a packet outright.
    // Control packets used to be exempt and queue to the
    // room bound instead — but the room floor is 64 KB at
    // any cap, so at a 1 KB/s cap a SYN flood queued
    // 65 KB all due inside the 1.5 s debt cap and flushed
    // as a minute of budget, repeatably; seeded later
    // fragments (has_ports stays false) did the same with
    // real data. The queue room bounds memory, not rate;
    // admits is the rate bound, and it binds everyone.
    if !pacer.admits(now) && (!q.is_empty() || pacer.wait(now) > MAX_WAIT_NS + LANE_BURST_NS) {
        // The empty-queue exception is for lane debt alone
        // (bounded by the lane burst past the tolerance): a
        // whole-cost debt far past it would queue one packet
        // per stale-drop cycle, each charging more debt,
        // and park the app long after the flood stopped.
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
        if never_drop && pacer.admits_immediate(now, wire) {
            // No room to delay it in: send it charged
            // instead of dropping a handshake or teardown.
            // Immediate charge, like the lane: delay()'s
            // debt cap would forgive it past a full debt.
            // Only while the whole cost fits the clock's
            // headroom, though: with the global queue full
            // and this queue empty, an ungated send left
            // every control packet at once against a capped
            // clock — an unthrottled flood for as long as
            // other apps held the global room — and gating
            // on the wait alone still let a large fragment
            // repeat at a multiple of the cap, because the
            // capped clock absorbed only the excess past
            // the tolerance (see Pacer::admits_immediate).
            // Past the headroom it drops like data; the
            // retransmit paces normally.
            pacer.charge_immediate(now, wire);
            health.send(a, handle, data, addr);
        }
        return false; // still no room: drop, uncharged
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
/// Live endpoints are capped separately from claimed keys:
/// many endpoints share one key (accepted connections on a
/// listening port), so the key bound alone left the
/// endpoint, generation and order tables growing without
/// limit on a busy listener. At the cap the oldest
/// evictable claims make room; when every live claim is
/// poison-keeping and none can move, a new endpoint is
/// refused (unclaimed, socket-table attribution) rather
/// than letting the tables grow.
const FLOW_ENDPOINTS_MAX: usize = 16384;
/// How far the claim tables must move (either way) before
/// a poison-blocked eviction is retried. The eviction
/// walk and its shared-key scan run under the flows lock;
/// retrying on every establish while poison held the
/// tables over the bound rescanned both per flow event.
const FLOW_EVICT_RETRY_DELTA: usize = 512;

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

/// Keep the establish-order queue near the live set, the
/// FragCache pattern: a deleted endpoint's entry stays
/// queued as stale, so short-flow churn grew the queue
/// for the whole session while the claims stayed small.
/// Rebuilt from the live entries once it outgrows twice
/// the live set (plus slack, so a small live set does not
/// compact constantly); amortised O(1) per establish.
fn compact_flow_order(
    order: &mut VecDeque<(u64, u64, Vec<SockKey>)>,
    live_gen: &HashMap<u64, u64>,
) {
    if order.len() > live_gen.len() * 2 + 1024 {
        order.retain(|(endpoint, gen, _)| live_gen.get(endpoint) == Some(gen));
    }
}

/// Whether an eviction may run: always, unless the last
/// one was poison-blocked at `blocked_at` (keys + live
/// endpoints then) and the tables have not moved
/// FLOW_EVICT_RETRY_DELTA since. Churn at a constant size
/// never retries; real growth (new evictable claims may
/// have arrived) or real shrinkage (poison may have
/// ended) retries once per delta, not per event.
fn flow_eviction_due(blocked_at: Option<usize>, size: usize) -> bool {
    blocked_at.is_none_or(|at| size.abs_diff(at) >= FLOW_EVICT_RETRY_DELTA)
}

/// The endpoint hard cap: a new endpoint is admitted only
/// below it (after eviction had its chance to make room);
/// an endpoint already live always re-establishes.
fn flow_endpoint_admitted(is_new: bool, live_endpoints: usize) -> bool {
    !is_new || live_endpoints < FLOW_ENDPOINTS_MAX
}

/// Evict oldest flow claims until at most `target_keys`
/// keys and `target_endpoints` live endpoints remain.
/// Endpoints touching a shared/unresolved key (a None in
/// the lookup table) are skipped and kept: their poison
/// is what stops a shared port attributing to one of its
/// apps, and evicting it would reopen exactly that hole.
/// Skipped entries keep their order at the front for the
/// next eviction. Stale queue entries (endpoint deleted,
/// generation moved on) are dropped without touching
/// claims. Each queued entry is examined at most once
/// per call — the old walk stopped after skipping half
/// the queue, never reaching evictable claims queued
/// behind poison. Returns whether both targets were
/// reached; false is poison-blocked (or the queue ran
/// out), and the caller gates the retry.
fn evict_flow_claims(
    claims: &mut attrib::FlowClaims<SockKey, AppKey>,
    order: &mut VecDeque<(u64, u64, Vec<SockKey>)>,
    live_gen: &mut HashMap<u64, u64>,
    f: &mut HashMap<SockKey, Option<AppKey>>,
    target_keys: usize,
    target_endpoints: usize,
) -> bool {
    let shared_keys: HashSet<SockKey> = f
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| *k)
        .collect();
    let mut skipped: Vec<(u64, u64, Vec<SockKey>)> = Vec::new();
    // Examine each entry present at entry at most once:
    // skipped poison goes back on the front afterwards,
    // so the walk always ends and never rescans it.
    let mut remaining = order.len();
    while remaining > 0 && (claims.len() > target_keys || live_gen.len() > target_endpoints) {
        remaining -= 1;
        let Some((endpoint, gen, keys)) = order.pop_front() else {
            break;
        };
        if live_gen.get(&endpoint) != Some(&gen) {
            continue;
        }
        if keys.iter().any(|k| shared_keys.contains(k)) {
            skipped.push((endpoint, gen, keys));
            continue;
        }
        live_gen.remove(&endpoint);
        let updates = claims.delete(endpoint);
        apply_flow_updates(f, updates);
    }
    for entry in skipped.into_iter().rev() {
        order.push_front(entry);
    }
    claims.len() <= target_keys && live_gen.len() <= target_endpoints
}

/// One gated eviction pass toward half both bounds (the
/// oldest half goes instead of clearing all: a clear
/// dropped every claim and every shared-port poison at
/// once, so attribution fell back to the socket table for
/// the whole machine until flows re-established, which
/// pre-existing flows never do). Poison-blocked passes
/// arm the retry gate instead of rescanning per event.
#[allow(clippy::too_many_arguments)]
fn evict_flow_over_cap(
    shared: &EngineShared,
    epoch: u64,
    claims: &mut attrib::FlowClaims<SockKey, AppKey>,
    order: &mut VecDeque<(u64, u64, Vec<SockKey>)>,
    live_gen: &mut HashMap<u64, u64>,
    interned: &mut HashMap<String, AppKey>,
    blocked_at: &mut Option<usize>,
) {
    if !flow_eviction_due(*blocked_at, claims.len() + live_gen.len()) {
        return;
    }
    let before = live_gen.len();
    let reached = {
        let mut f = lock(&shared.flows);
        if !shared.flow_epoch_current(epoch) {
            // Superseded session: its table is not ours
            // to evict from.
            return;
        }
        evict_flow_claims(
            claims,
            order,
            live_gen,
            Arc::make_mut(&mut f),
            FLOW_CLAIMS_MAX / 2,
            FLOW_ENDPOINTS_MAX / 2,
        )
    };
    if live_gen.len() != before {
        interned.clear();
        shared.flows_version.fetch_add(1, Ordering::Release);
    }
    *blocked_at = if reached {
        None
    } else {
        Some(claims.len() + live_gen.len())
    };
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
    epoch: u64,
) {
    let mut backoff = RestartBackoff::new();
    while !stop.load(Ordering::Relaxed) && shared.flow_epoch_current(epoch) {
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
            if stop.load(Ordering::Relaxed) || !shared.flow_epoch_current(epoch) {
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
                flow_loop(a, handle, shared.clone(), stop.clone(), epoch)
            }));
            shared.clear_flows_if_epoch(epoch);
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
        if stop.load(Ordering::Relaxed) || !shared.flow_epoch_current(epoch) {
            return;
        }
        // Sleep the backoff in short slices so the session
        // end never waits on a retry.
        let mut left = backoff.wait_after(ran) * 10;
        while left > 0 && !stop.load(Ordering::Relaxed) && shared.flow_epoch_current(epoch) {
            std::thread::sleep(Duration::from_millis(100));
            left -= 1;
        }
    }
}

/// Flow events give exact per-process attribution. The driver
/// reports every flow in 16-byte form; v4 rides appear mapped.
fn flow_loop(a: Api, handle: isize, shared: Arc<EngineShared>, stop: Arc<AtomicBool>, epoch: u64) {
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
    // Size at the last poison-blocked eviction, gating
    // the retry (see flow_eviction_due).
    let mut evict_blocked_at: Option<usize> = None;
    let mut next_gen = 0u64;
    let mut seen = 0u64;
    let mut addr = [0u8; ADDR_LEN];
    while !stop.load(Ordering::Relaxed) && shared.flow_epoch_current(epoch) {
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
                let is_new = !live_gen.contains_key(&endpoint);
                if is_new && live_gen.len() >= FLOW_ENDPOINTS_MAX {
                    // Make room before admitting: evict the
                    // oldest evictable half, gated so a
                    // poison-held table is not rescanned on
                    // every establish.
                    evict_flow_over_cap(
                        &shared,
                        epoch,
                        &mut claims,
                        &mut order,
                        &mut live_gen,
                        &mut interned,
                        &mut evict_blocked_at,
                    );
                }
                if !flow_endpoint_admitted(is_new, live_gen.len()) {
                    // Still full: every live claim is
                    // poison-keeping. Refuse this endpoint
                    // (unclaimed; the socket table still
                    // attributes it, fail-open) instead of
                    // growing past the hard cap. Its delete
                    // later is a no-op, as for a flow that
                    // predates the handle.
                } else {
                    if is_new {
                        next_gen += 1;
                        live_gen.insert(endpoint, next_gen);
                        order.push_back((endpoint, next_gen, keys.clone()));
                        compact_flow_order(&mut order, &live_gen);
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
                    if !shared.apply_flow_updates_if_epoch(epoch, updates) {
                        break;
                    }
                    if claims.len() > FLOW_CLAIMS_MAX || live_gen.len() > FLOW_ENDPOINTS_MAX {
                        evict_flow_over_cap(
                            &shared,
                            epoch,
                            &mut claims,
                            &mut order,
                            &mut live_gen,
                            &mut interned,
                            &mut evict_blocked_at,
                        );
                    }
                }
            }
            // The pid cache only grows; start it afresh now and
            // then so exited processes do not accumulate. The
            // interned path table grows the same way and was
            // only cleared by an over-cap eviction: short
            // flows that delete normally never evict, so every
            // distinct exe path of the session accumulated
            // for the session's whole life. Live claims hold
            // their own Arc clones, so clearing is safe; a
            // path seen again simply re-interns.
            seen += 1;
            if seen.is_multiple_of(20_000) {
                cache = super::proc::ProcCache::default();
                interned.clear();
            }
        } else if event == 2 {
            // Only this endpoint's claim ends. A flow that
            // predates the handle was never claimed here, and
            // its delete must not remove another app's claim.
            let endpoint = u64::from_le_bytes(addr[16..24].try_into().unwrap());
            live_gen.remove(&endpoint);
            let updates = claims.delete(endpoint);
            if !shared.apply_flow_updates_if_epoch(epoch, updates) {
                break;
            }
        }
    }
    // However this loop ended, its claims end with it: no
    // later handle will ever report these flows deleting.
    // Epoch-fenced: a detached loop exiting into the next
    // session must not clear that session's claims.
    shared.clear_flows_if_epoch(epoch);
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
    // Reader-breaker test: packets left to hand out, and
    // every shutdown mode the reader asks for.
    static READER_LEFT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static READER_SHUTDOWNS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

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
    fn reader_send_breaker_shuts_recv_only() {
        unsafe extern "system" fn reader_recv(
            _h: isize,
            buf: *mut u8,
            _buflen: u32,
            len: *mut u32,
            addrp: *mut u8,
        ) -> i32 {
            if READER_LEFT.load(Ordering::Relaxed) == 0 {
                return 0;
            }
            READER_LEFT.fetch_sub(1, Ordering::Relaxed);
            let (data, addr) = tcp_packet(5999, 100);
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
                std::ptr::copy_nonoverlapping(addr.as_ptr(), addrp, ADDR_LEN);
                *len = data.len() as u32;
            }
            1
        }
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
        unsafe extern "system" fn recording_shutdown(_h: isize, how: i32) -> i32 {
            lock(&READER_SHUTDOWNS).push(how);
            1
        }
        let mut api = fake_api();
        api.recv = reader_recv;
        api.send = failing_send;
        api.shutdown = recording_shutdown;
        let run_reader = |tx: SyncSender<Packet>, stop: bool, left: usize| {
            READER_LEFT.store(left, Ordering::Relaxed);
            lock(&READER_SHUTDOWNS).clear();
            let gate = CaptureGate::new();
            let health = Arc::new(Mutex::new(SendHealth::with_gate(gate.clone())));
            reader_loop(
                api,
                7,
                tx,
                Arc::new(AtomicBool::new(stop)),
                Arc::new(AtomicU64::new(0)),
                health.clone(),
                EngineShared::new(),
                gate,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicU64::new(0)),
            );
            (lock(&READER_SHUTDOWNS).clone(), health)
        };
        // Overflow with a broken send path: RECV only, so
        // the scheduler's flush keeps its send side. (The
        // rendezvous channel is always full here.)
        let (tx, _rx) = sync_channel::<Packet>(0);
        let (modes, health) = run_reader(tx, false, 100);
        assert_eq!(modes, vec![SHUTDOWN_RECV]);
        assert!(lock(&health).broken());
        assert_eq!(lock(&health).failed, u64::from(SEND_FAIL_LIMIT));
        // Scheduler gone (channel disconnected): RECV only.
        let (tx, rx) = sync_channel::<Packet>(1);
        drop(rx);
        let (modes, _health) = run_reader(tx, false, 1);
        assert_eq!(modes, vec![SHUTDOWN_RECV]);
        // Session ending (hand-back and drain): RECV only,
        // even though the hand-back send failed.
        let (tx, _rx) = sync_channel::<Packet>(1);
        let (modes, _health) = run_reader(tx, true, 1);
        assert_eq!(modes, vec![SHUTDOWN_RECV]);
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
        // more SYN leaves on burst credit, and later SYNs
        // queue only while the pacer debt admits them —
        // about fifteen 100 ms dues inside the 1.5 s cap.
        // Control used to queue to the 64 KB room floor
        // instead: 655 SYNs all due inside the cap,
        // flushing as a minute of budget at 1 KB/s.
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
        // The admits bound, not the room bound: a handful
        // of packets (exact count rides on real elapsed
        // time during the loop), nowhere near the 655 the
        // room floor used to hold.
        assert!((5..=30).contains(&shape.q_up.len()), "{}", shape.q_up.len());
        assert_eq!(shape.q_up_bytes, shape.q_up.len() * 100);
        assert_eq!(global_q, shape.q_up_bytes);
        let queued_len = shape.q_up.len();
        // Queued at due times inside the debt cap, spaced
        // by the packet cost, never one shared instant.
        let waits: Vec<u64> = shape.q_up.iter().map(|h| h.due - h.queued).collect();
        assert!(waits.iter().all(|&w| w <= 1_500_000_000));
        assert!(waits.windows(2).all(|w| w[1] > w[0]));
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
        let len_after_data = shapes.values().next().unwrap().q_up.len();
        assert!(len_after_data == queued_len || len_after_data == queued_len + 1);
        // No room at all (global queue full, this queue
        // empty, lane spent) with the debt still full:
        // control drops like data. Ungated, this send left
        // every SYN at once against a capped clock for as
        // long as other apps held the global room.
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
        assert_eq!(health.sent, 3, "full debt + no room must not send");
        // The same no-room control with a debt that admits
        // (750 ms owed) still sends at once, charged: a
        // lone handshake is never dropped for other apps'
        // queue room.
        {
            let shape = shapes.values_mut().next().unwrap();
            shape.up = Pacer::new(1_000);
            shape.up.delay(now_ns(), 1_000);
        }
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
        let gate = CaptureGate::new();
        {
            let _guard = CaptureGuard::new(api, 42, shared.clone(), gate.clone());
            assert!(shared.session_live.load(Ordering::Relaxed));
            assert!(!gate.is_dead());
        }
        // Close marked the gate dead: a detached thread
        // waking now cannot send on the closed handle.
        assert!(gate.is_dead());
        assert_eq!(SHUTDOWNS.load(Ordering::Relaxed), 1);
        assert_eq!(CLOSES.load(Ordering::Relaxed), 1);
        assert!(!shared.session_live.load(Ordering::Relaxed));
        // Normal path: explicit close, drop is a no-op.
        {
            let mut guard = CaptureGuard::new(api, 43, shared.clone(), CaptureGate::new());
            guard.shutdown_both();
            guard.close_now();
            guard.close_now();
        }
        assert_eq!(SHUTDOWNS.load(Ordering::Relaxed), 2);
        assert_eq!(CLOSES.load(Ordering::Relaxed), 2);
        // Panic path: the guard still closes.
        let shared2 = shared.clone();
        let r = std::panic::catch_unwind(move || {
            let _guard = CaptureGuard::new(api, 44, shared2, CaptureGate::new());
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
        assert_eq!(shared.block_version(), seen + 1);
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
    fn send_breaker_trips_on_intermittent_failures() {
        // Fail/succeed alternating: the consecutive counter
        // never passes 1, but half the packets are being
        // lost, so the leaky score must trip the breaker.
        let mut h = SendHealth::default();
        for _ in 0..100 {
            h.record(false);
            if h.broken() {
                break;
            }
            h.record(true);
        }
        assert!(h.broken(), "score {}", h.score);
        assert_eq!(h.consecutive_failures, 1);
        // One failure in five is the sustained-rate floor:
        // it decays exactly and never trips.
        let mut h = SendHealth::default();
        for _ in 0..200 {
            h.record(false);
            for _ in 0..4 {
                h.record(true);
            }
        }
        assert!(!h.broken(), "score {}", h.score);
        // A burst just under the consecutive limit that
        // then recovers decays instead of staying armed.
        let mut h = SendHealth::default();
        for _ in 0..SEND_FAIL_LIMIT - 1 {
            h.record(false);
        }
        assert!(!h.broken());
        for _ in 0..100 {
            h.record(true);
        }
        assert_eq!(h.score, 0);
        assert!(!h.broken());
    }

    #[test]
    fn dead_gate_refuses_sends_without_feeding_breaker() {
        let gate = CaptureGate::new();
        let mut h = SendHealth::with_gate(gate.clone());
        gate.mark_dead();
        // fake_send would succeed; the dead gate must not
        // let the call reach the (closed, maybe reused)
        // handle, and the refusal is not a send failure.
        assert!(!h.send(fake_api(), 7, b"x", &[0u8; ADDR_LEN]));
        assert_eq!(h.sent, 0);
        assert_eq!(h.failed, 0);
        assert!(!h.broken());
    }

    #[test]
    fn flush_rules_keep_blocks_from_session_and_current_policy() {
        let mut session = HashMap::new();
        session.insert("c:\\old-block.exe".to_string(), Rule::Drop);
        session.insert("c:\\capped.exe".to_string(), Rule::Cap(1_000));
        // Block landed after the session's last policy
        // check, and the session's block was since removed:
        // both must drop in the flush, the capped app (no
        // longer in the policy) is handed back.
        let current = Policy {
            caps: Vec::new(),
            boosted: Vec::new(),
            blocked: vec!["c:\\new-block.exe".to_string()],
            any: true,
        };
        let m = flush_rules(&session, &current);
        assert_eq!(m.get("c:\\old-block.exe"), Some(&Rule::Drop));
        assert_eq!(m.get("c:\\new-block.exe"), Some(&Rule::Drop));
        assert_eq!(m.get("c:\\capped.exe"), None);
        // Current cap/boost still read through for
        // everyone the session did not block.
        let current = Policy {
            caps: vec![("c:\\capped.exe".to_string(), 2_000)],
            boosted: vec!["c:\\old-block.exe".to_string()],
            blocked: Vec::new(),
            any: true,
        };
        let m = flush_rules(&session, &current);
        assert_eq!(m.get("c:\\capped.exe"), Some(&Rule::Cap(2_000)));
        // Session Block wins over a current Boost.
        assert_eq!(m.get("c:\\old-block.exe"), Some(&Rule::Drop));
    }

    #[test]
    fn drain_snapshot_refreshes_on_block_and_attribution() {
        let shared = EngineShared::new();
        let mut cache: Option<RollbackCache> = None;
        assert!(rollback_cached(&mut cache, &shared, true).rules.is_empty());
        // A Block landing mid-drain refreshes the snapshot
        // the next drained packet is judged under.
        shared.publish_block("c:\\blocked.exe", true);
        let snap = rollback_cached(&mut cache, &shared, true);
        assert_eq!(snap.rules.get("c:\\blocked.exe"), Some(&Rule::Drop));
        // An attribution change alone refreshes the drain
        // snapshot, but not the overflow one (which only
        // follows policy, plus its 2 s bound).
        shared.flows_version.fetch_add(1, Ordering::Release);
        let before = cache.as_ref().unwrap().3;
        let _ = rollback_cached(&mut cache, &shared, false);
        assert_eq!(cache.as_ref().unwrap().3, before);
        let _ = rollback_cached(&mut cache, &shared, true);
        assert!(cache.as_ref().unwrap().3 >= before);
        assert_eq!(
            cache.as_ref().unwrap().2,
            shared.flows_version.load(Ordering::Acquire)
        );
    }

    #[test]
    fn watchdog_steps_recv_then_both_and_never_on_idle() {
        let t = 10_000_000_000u64;
        // Fresh heartbeat, reader idle in receive: nothing,
        // however old the reader's last progress is.
        assert_eq!(
            watchdog_step(t, t, false, 1, None, false),
            WatchdogStep::None
        );
        // Scheduler silent past the bound: RECV first.
        assert_eq!(
            watchdog_step(t, t - WATCHDOG_NS - 1, false, 0, None, false),
            WatchdogStep::ShutdownRecv
        );
        // Reader busy with no progress (wedged mid-send):
        // RECV first even with a fresh scheduler heartbeat.
        assert_eq!(
            watchdog_step(t, t, true, t - WATCHDOG_NS - 1, None, false),
            WatchdogStep::ShutdownRecv
        );
        // Still stale inside the grace: no escalation yet.
        assert_eq!(
            watchdog_step(t, 1, false, 0, Some(t - WATCHDOG_GRACE_NS + 1), false),
            WatchdogStep::None
        );
        // Still stale past the grace: BOTH, once.
        assert_eq!(
            watchdog_step(t, 1, false, 0, Some(t - WATCHDOG_GRACE_NS), false),
            WatchdogStep::ShutdownBoth
        );
        assert_eq!(
            watchdog_step(t, 1, false, 0, Some(t - WATCHDOG_GRACE_NS), true),
            WatchdogStep::None
        );
        // Recovered heartbeat after firing: no escalation.
        assert_eq!(
            watchdog_step(t, t, false, 0, Some(t - WATCHDOG_GRACE_NS), false),
            WatchdogStep::None
        );
    }

    #[test]
    fn bounded_join_wait_is_bounded() {
        let (tx, rx) = sync_channel::<()>(1);
        let started = Instant::now();
        assert!(!wait_done(&rx, Duration::from_millis(30)));
        assert!(started.elapsed() < Duration::from_secs(1));
        tx.send(()).unwrap();
        assert!(wait_done(&rx, Duration::from_millis(30)));
    }

    #[test]
    fn detached_flow_thread_cannot_write_next_session() {
        let shared = EngineShared::new();
        let key: SockKey = (6, false, [0u8; 16], 5001);
        let app: AppKey = Arc::from("c:\\a.exe");
        let epoch1 = shared.begin_flow_epoch();
        assert!(shared.apply_flow_updates_if_epoch(epoch1, vec![(key, Some(Some(app.clone())))],));
        assert_eq!(lock(&shared.flows).len(), 1);
        // Next session: the table clears at the epoch bump,
        // and the old generation can neither write nor
        // clear the new session's claims.
        let epoch2 = shared.begin_flow_epoch();
        assert!(epoch2 > epoch1);
        assert!(lock(&shared.flows).is_empty());
        assert!(shared.apply_flow_updates_if_epoch(epoch2, vec![(key, Some(Some(app.clone())))],));
        assert!(!shared.apply_flow_updates_if_epoch(epoch1, vec![(key, None)]));
        shared.clear_flows_if_epoch(epoch1);
        assert_eq!(lock(&shared.flows).len(), 1);
        shared.clear_flows_if_epoch(epoch2);
        assert!(lock(&shared.flows).is_empty());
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
        assert!(evict_flow_claims(
            &mut claims,
            &mut order,
            &mut live_gen,
            &mut f,
            5,
            5
        ));
        assert!(claims.len() <= 5, "len {}", claims.len());
        assert!(live_gen.len() <= 5, "endpoints {}", live_gen.len());
        // Shared poison kept, newest claims kept, oldest
        // unshared evicted.
        assert_eq!(f.get(&key(1000)), Some(&None));
        assert!(f.contains_key(&key(1011)));
        assert!(!f.contains_key(&key(1002)));
    }

    #[test]
    fn eviction_reaches_behind_poison_and_reports_blocked() {
        let mut claims = attrib::FlowClaims::<SockKey, AppKey>::default();
        let mut f: HashMap<SockKey, Option<AppKey>> = HashMap::new();
        let mut order: VecDeque<(u64, u64, Vec<SockKey>)> = VecDeque::new();
        let mut live_gen: HashMap<u64, u64> = HashMap::new();
        let key = |port: u16| (17u8, false, [0u8; 16], port);
        // Three poison-keeping endpoints queued ahead of
        // two evictable ones: the old walk stopped after
        // skipping half the queue and never reached them.
        for (ep, port, app) in [
            (0u64, 1000u16, "c:\\a.exe"),
            (1, 1000, "c:\\b.exe"),
            (2, 1000, "c:\\c.exe"),
            (3, 1003, "c:\\a.exe"),
            (4, 1004, "c:\\a.exe"),
        ] {
            let app: AppKey = Arc::from(app);
            let updates = claims.establish(ep, vec![key(port)], app);
            apply_flow_updates(&mut f, updates);
            live_gen.insert(ep, ep + 1);
            order.push_back((ep, ep + 1, vec![key(port)]));
        }
        assert_eq!(f.get(&key(1000)), Some(&None));
        assert!(evict_flow_claims(
            &mut claims,
            &mut order,
            &mut live_gen,
            &mut f,
            1,
            3
        ));
        assert_eq!(live_gen.len(), 3);
        assert!(!f.contains_key(&key(1003)));
        assert!(!f.contains_key(&key(1004)));
        assert_eq!(f.get(&key(1000)), Some(&None));
        // Nothing evictable left: poison-blocked is
        // reported, poison and order survive for the retry.
        assert!(!evict_flow_claims(
            &mut claims,
            &mut order,
            &mut live_gen,
            &mut f,
            0,
            0
        ));
        assert_eq!(live_gen.len(), 3);
        assert_eq!(order.len(), 3);
        assert_eq!(f.get(&key(1000)), Some(&None));
    }

    #[test]
    fn flow_order_compacts_to_live_and_eviction_gate_holds() {
        let key = |port: u16| (17u8, false, [0u8; 16], port);
        let mut live_gen: HashMap<u64, u64> = HashMap::new();
        live_gen.insert(1, 10);
        live_gen.insert(2, 20);
        // Short-flow churn: thousands of stale entries
        // around two live ones.
        let mut order: VecDeque<(u64, u64, Vec<SockKey>)> = VecDeque::new();
        order.push_back((1, 10, vec![key(1001)]));
        for ep in 1000..4000u64 {
            order.push_back((ep, 1, vec![key(2000)]));
        }
        order.push_back((2, 20, vec![key(1002)]));
        compact_flow_order(&mut order, &live_gen);
        assert_eq!(
            order.iter().map(|(ep, _, _)| *ep).collect::<Vec<_>>(),
            vec![1, 2]
        );
        // Below the bound nothing is rebuilt.
        let mut small: VecDeque<(u64, u64, Vec<SockKey>)> = VecDeque::new();
        small.push_back((9, 1, vec![key(1009)]));
        compact_flow_order(&mut small, &live_gen);
        assert_eq!(small.len(), 1);
        // The poison-blocked retry gate: no retry at a
        // constant size or inside the delta, one retry
        // once the tables really moved either way.
        assert!(flow_eviction_due(None, 0));
        assert!(!flow_eviction_due(Some(10_000), 10_000));
        assert!(!flow_eviction_due(
            Some(10_000),
            10_000 + FLOW_EVICT_RETRY_DELTA - 1
        ));
        assert!(flow_eviction_due(
            Some(10_000),
            10_000 + FLOW_EVICT_RETRY_DELTA
        ));
        assert!(flow_eviction_due(
            Some(10_000),
            10_000 - FLOW_EVICT_RETRY_DELTA
        ));
        // The endpoint hard cap itself.
        assert!(flow_endpoint_admitted(true, FLOW_ENDPOINTS_MAX - 1));
        assert!(!flow_endpoint_admitted(true, FLOW_ENDPOINTS_MAX));
        assert!(flow_endpoint_admitted(false, FLOW_ENDPOINTS_MAX));
    }

    #[test]
    fn wait_wake_survives_a_missed_notify() {
        // Publish (and its notify) lands before the wait
        // begins: the wait must still return at once, not
        // sleep the whole backoff over the new policy.
        let shared = EngineShared::new();
        let ver = shared.policy_version.load(Ordering::Acquire);
        shared.publish_block("c:\\bad.exe", true);
        let t0 = Instant::now();
        shared.wait_wake(5_000, ver);
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        // Stop already set before the wait: same.
        let shared = EngineShared::new();
        let ver = shared.policy_version.load(Ordering::Acquire);
        shared.stop.store(true, Ordering::Relaxed);
        let t0 = Instant::now();
        shared.wait_wake(5_000, ver);
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        // Nothing moves: the wait really waits.
        let shared = EngineShared::new();
        let ver = shared.policy_version.load(Ordering::Acquire);
        let t0 = Instant::now();
        shared.wait_wake(150, ver);
        assert!(
            t0.elapsed() >= Duration::from_millis(140),
            "{:?}",
            t0.elapsed()
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        // A publish during the wait wakes it early.
        let shared = EngineShared::new();
        let ver = shared.policy_version.load(Ordering::Acquire);
        let sh = shared.clone();
        let th = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            sh.publish_block("c:\\bad.exe", true);
        });
        let t0 = Instant::now();
        shared.wait_wake(5_000, ver);
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let _ = th.join();
    }

    #[test]
    fn flow_snapshot_pairs_version_with_table() {
        let shared = EngineShared::new();
        let blocked: AppKey = Arc::from("c:\\blocked.exe");
        let mut local = [0u8; 16];
        local[..4].copy_from_slice(&[10, 0, 0, 2]);
        {
            let mut f = lock(&shared.flows);
            Arc::make_mut(&mut f).insert((6, false, local, 5001), Some(blocked));
        }
        shared.flows_version.store(7, Ordering::Release);
        let (ver, flows) = flow_snapshot(&shared);
        assert_eq!(ver, 7);
        assert_eq!(flows.len(), 1);
        // The session-end flush reading this fresh table
        // refuses the blocked app's channel packet, where
        // the stale empty cache handed it back.
        let mut rules = HashMap::new();
        rules.insert("c:\\blocked.exe".to_string(), Rule::Drop);
        let (pkt, addr) = tcp_packet(5001, 100);
        let ports: HashMap<SockKey, Option<AppKey>> = HashMap::new();
        assert_eq!(
            flush_decision(&pkt, &addr, &ports, &flows, &rules, &shared),
            HeldStep::DropBlocked
        );
        assert_eq!(
            flush_decision(&pkt, &addr, &ports, &HashMap::new(), &rules, &shared),
            HeldStep::Send
        );
        // After a rollback the snapshot is the new empty
        // table at the bumped version, never the old pair.
        shared.clear_flows();
        let (ver, flows) = flow_snapshot(&shared);
        assert_eq!(ver, 8);
        assert!(flows.is_empty());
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
            let r = shaper(fake_api(), 7, &sh, &pol2, &CaptureGate::new());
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
