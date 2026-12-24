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

use std::collections::{HashMap, VecDeque};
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
    pub flows: Mutex<HashMap<SockKey, Option<AppKey>>>,
    pub flows_version: AtomicU64,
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
            flows: Mutex::new(HashMap::new()),
            flows_version: AtomicU64::new(0),
            frags: Mutex::new(FragCache::default()),
            wake_m: Mutex::new(()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        })
    }

    pub fn publish(&self, p: Policy) {
        *lock(&self.policy) = p;
        self.policy_version.fetch_add(1, Ordering::Release);
        let _g = lock(&self.wake_m);
        self.wake.notify_all();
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
        attrib::rollback_flow_table(&mut lock(&self.flows));
        self.flows_version.fetch_add(1, Ordering::Release);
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
/// Scheduler silence (while packets are arriving) after which
/// the reader force-ends the session.
const WATCHDOG_NS: u64 = 4_000_000_000;

struct Packet {
    data: Vec<u8>,
    addr: [u8; ADDR_LEN],
}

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
        let handle = unsafe { (a.open)(filter.as_ptr(), LAYER_NETWORK, 0, 0) };
        if handle == -1 || handle == 0 {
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
        let flow_live: Arc<Mutex<Option<isize>>> = Arc::new(Mutex::new(None));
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
        unsafe { (a.shutdown)(handle, SHUTDOWN_BOTH) };
        flow_stop.store(true, Ordering::Relaxed);
        if let Some(fh) = *lock(&flow_live) {
            unsafe { (a.shutdown)(fh, SHUTDOWN_RECV) };
        }
        let _ = ft.join();
        // The flow loop rolls its claims back on exit; do it
        // again here so a panicked flow thread (or a flow
        // handle that never opened over a previous session's
        // table) cannot leave stale attribution behind.
        shared.clear_flows();
        unsafe { (a.close)(handle) };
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
        (PARAM_QUEUE_TIME, 2000),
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
            let snap = rollback_snapshot(&shared);
            hand_back(
                a,
                handle,
                &health,
                &buf[..len as usize],
                &addr,
                &snap,
                &shared,
            );
            drain_queue(a, handle, &health, &mut buf, &mut addr, &snap, &shared);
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
                let ver = shared.policy_version.load(Ordering::Acquire);
                let stale = snap_cache
                    .as_ref()
                    .is_none_or(|(v, at, _)| *v != ver || at.elapsed() >= Duration::from_secs(2));
                if stale {
                    snap_cache = Some((ver, Instant::now(), rollback_snapshot(&shared)));
                }
                let snap = &snap_cache.as_ref().unwrap().2;
                hand_back(a, handle, &health, &p.data, &p.addr, snap, &shared);
            }
            Err(TrySendError::Disconnected(p)) => {
                // The scheduler is gone: hand this packet and
                // the queued rest back instead of dropping
                // them on the way out.
                unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
                let snap = rollback_snapshot(&shared);
                hand_back(a, handle, &health, &p.data, &p.addr, &snap, &shared);
                drain_queue(a, handle, &health, &mut buf, &mut addr, &snap, &shared);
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
    flows: HashMap<SockKey, Option<AppKey>>,
}

fn rollback_snapshot(shared: &EngineShared) -> Rollback {
    Rollback {
        rules: rules_of(&lock(&shared.policy)),
        ports: lock(&shared.ports).1.clone(),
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
    let owner_blocked = packet_owner(data, addr, &snap.ports, &snap.flows, shared)
        .and_then(|(_, _, path)| path)
        .map(|path| matches!(snap.rules.get(&*path), Some(Rule::Drop)));
    flush_step(owner_blocked)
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
    let mut flows_cache: HashMap<SockKey, Option<AppKey>> = HashMap::new();
    let mut flows_ver = u64::MAX;
    let mut flows_at = Instant::now() - Duration::from_secs(1);
    let mut global_q: usize = 0;
    let health = Arc::new(Mutex::new(SendHealth::default()));
    let heartbeat = Arc::new(AtomicU64::new(now_ns()));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (tx, rx): (SyncSender<Packet>, Receiver<Packet>) = sync_channel(CHANNEL_CAP);
    let reader = {
        let (a2, stop2, hb2, h2, sh2) = (
            a,
            reader_stop.clone(),
            heartbeat.clone(),
            health.clone(),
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
                                            pkt::mark_ef(&mut v, &info);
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
            // Forget shapers of apps no longer capped: their
            // queues were flushed (or dropped) just above.
            shapes.retain(|p, s| s.q_bytes() > 0 || matches!(rules.get(&**p), Some(Rule::Cap(_))));
        }
        // The socket table: a pointer swap when it changed.
        // The version check is atomic, so the common packet
        // pays no lock for a table that changes every 2 s.
        if shared.ports_version.load(Ordering::Acquire) != ports_ver {
            let p = lock(&shared.ports);
            ports_ver = p.0;
            ports_cache = p.1.clone();
        }
        // The flow table: a snapshot when it changed, at most
        // every 50 ms — never a lock per packet.
        if shared.flows_version.load(Ordering::Acquire) != flows_ver
            && flows_at.elapsed() >= Duration::from_millis(50)
        {
            flows_cache = lock(&shared.flows).clone();
            flows_ver = shared.flows_version.load(Ordering::Acquire);
            flows_at = Instant::now();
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
                handle_pkt(
                    a,
                    handle,
                    &p.data,
                    &p.addr,
                    &rules,
                    &mut shapes,
                    &ports_cache,
                    &flows_cache,
                    &mut h,
                    &mut global_q,
                    shared,
                );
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
            let owner_blocked = packet_owner(&p.data, &p.addr, &ports_cache, &flows_cache, shared)
                .and_then(|(_, _, path)| path)
                .map(|path| matches!(rules.get(&*path), Some(Rule::Drop)));
            if flush_step(owner_blocked) == HeldStep::Send {
                h.send(a, handle, &p.data, &p.addr);
            }
        }
    }
    result
}

/// Parse a packet and name its owner: exact flow first, then
/// the socket table (exact local address, wildcard of its
/// family, dual-stack v6 wildcard carrying v4). A shared port
/// is a decided answer (attribute to neither), not a miss to
/// fall through from. None only when the packet does not
/// parse; an unnamed owner is Some with a None path.
fn packet_owner(
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    ports: &HashMap<SockKey, Option<AppKey>>,
    flows: &HashMap<SockKey, Option<AppKey>>,
    shared: &EngineShared,
) -> Option<(pkt::Pkt, bool, Option<AppKey>)> {
    let mut info = pkt::parse(data)?;
    // Fragments: the first seeds its ports, later ones (no
    // ports of their own) borrow the seed, so the whole
    // datagram attributes to one app. Without this a capped
    // or blocked app split its traffic into fragments and
    // everything past the first rode unshaped, uncharged
    // and unblocked. A seed miss stays fail-open.
    if info.fragmented {
        let mut frags = lock(&shared.frags);
        if info.has_ports {
            frags.seed(info.frag_key(), info.sport, info.dport, now_ns());
        } else if let Some((sport, dport)) = frags.lookup(&info.frag_key(), now_ns()) {
            info.sport = sport;
            info.dport = dport;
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
    let path: Option<AppKey> = decide(flows, &key)
        .or_else(|| decide(ports, &key))
        .or_else(|| decide(ports, &(info.proto, v6, [0u8; 16], lport)))
        .or_else(|| {
            if v6 {
                None
            } else {
                decide(ports, &(info.proto, true, [0u8; 16], lport))
            }
        })
        .flatten();
    Some((info, outbound, path))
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

#[allow(clippy::too_many_arguments)]
fn handle_pkt(
    a: Api,
    handle: isize,
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    rules: &HashMap<String, Rule>,
    shapes: &mut HashMap<AppKey, AppShape>,
    ports: &HashMap<SockKey, Option<AppKey>>,
    flows: &HashMap<SockKey, Option<AppKey>>,
    health: &mut SendHealth,
    global_q: &mut usize,
    shared: &EngineShared,
) {
    let Some((info, outbound, path)) = packet_owner(data, addr, ports, flows, shared) else {
        health.send(a, handle, data, addr);
        return;
    };
    let Some(path) = path else {
        health.send(a, handle, data, addr);
        return;
    };
    let cap = match rules.get(&*path) {
        Some(Rule::Drop) => return,
        Some(Rule::Boost) => {
            let mut v = data.to_vec();
            pkt::mark_ef(&mut v, &info);
            health.send(a, handle, &v, addr);
            return;
        }
        Some(Rule::Cap(c)) => *c,
        None => {
            health.send(a, handle, data, addr);
            return;
        }
    };
    let s = match shapes.get_mut(&*path) {
        Some(s) => s,
        None => shapes.entry(path).or_insert_with(|| AppShape::new(cap)),
    };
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
        return;
    }
    if pacer.wait(now) == 0 {
        let _ = pacer.delay(now, wire);
        health.send(a, handle, data, addr);
        return;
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
        return;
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
        return; // still no room: drop data, uncharged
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
    live: Arc<Mutex<Option<isize>>>,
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
            *lock(&live) = Some(handle);
            if stop.load(Ordering::Relaxed) {
                // The session ended while the open was in
                // flight; nobody will shut this handle down
                // for us, so close it here.
                *lock(&live) = None;
                unsafe { (a.close)(handle) };
                return;
            }
            let started = Instant::now();
            flow_loop(a, handle, shared.clone(), stop.clone());
            *lock(&live) = None;
            unsafe { (a.close)(handle) };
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
                if !updates.is_empty() || claims.len() > 16384 {
                    let mut f = lock(&shared.flows);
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
                    if claims.len() > 16384 {
                        claims.clear();
                        f.clear();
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
            let updates = claims.delete(endpoint);
            if !updates.is_empty() {
                let mut f = lock(&shared.flows);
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
            flows: HashMap::new(),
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
        let (_, _, path) = packet_owner(&first, &addr, &snap.ports, &snap.flows, &shared).unwrap();
        assert_eq!(path.as_deref(), Some("c:\\blocked.exe"));
        assert_eq!(lock(&shared.frags).len(), 1);
        // Later fragment: no ports in the packet, but the
        // seed attributes it to the same blocked app, so the
        // hand-back refuses it too.
        let (mut later, _) = tcp_packet(0, 100);
        later[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        later[6] = 0x00;
        later[7] = 0xB9; // offset 185 units
        let (info, _, path) =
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
        let (_, _, path) = packet_owner(&orphan, &addr, &snap.ports, &snap.flows, &shared).unwrap();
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
            &ports,
            &flows,
            &mut health,
            &mut global_q,
            &shared,
        );
        assert_eq!(health.sent, 4);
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
