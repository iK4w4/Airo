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

use crate::core::pkt;
use crate::core::shape::Pacer;
use crate::model::{EngineState, Policy};

use super::driver::{
    self, Api, ADDR_LEN, FLAG_RECV_ONLY, FLAG_SNIFF, LAYER_FLOW, LAYER_NETWORK, PARAM_QUEUE_LENGTH, PARAM_QUEUE_SIZE,
    PARAM_QUEUE_TIME, SHUTDOWN_BOTH, SHUTDOWN_RECV,
};
use super::lock;

/// (proto, v6, local address, local port)
pub type SockKey = (u8, bool, [u8; 16], u16);

/// An app's identity (lowercase exe path), shared rather than
/// copied: the hot path clones one per packet.
pub type AppKey = Arc<str>;

/// The socket table, swapped whole when the sampler rescans.
pub type PortMap = Arc<HashMap<SockKey, AppKey>>;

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
    let mut m: HashMap<String, Rule> = HashMap::with_capacity(pol.caps.len() + pol.boosted.len() + pol.blocked.len());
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
    /// Fallback attribution from the OS tables, versioned.
    pub ports: Mutex<(u64, PortMap)>,
    /// Exact attribution from flow events, versioned so the
    /// scheduler snapshots it instead of locking per packet.
    pub flows: Mutex<HashMap<SockKey, AppKey>>,
    pub flows_version: AtomicU64,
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
            flows: Mutex::new(HashMap::new()),
            flows_version: AtomicU64::new(0),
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

    pub fn set_state(&self, s: EngineState) {
        *lock(&self.state) = s;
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
    q_bytes: usize,
    cap: u64,
    lane: u64, // lane credit bytes, refilled per second
    lane_at: u64,
}

impl AppShape {
    fn new(cap: u64) -> Self {
        Self {
            up: Pacer::new(cap),
            down: Pacer::new(cap),
            q_up: VecDeque::new(),
            q_down: VecDeque::new(),
            q_bytes: 0,
            cap,
            lane: 64 * 1024,
            lane_at: now_ns(),
        }
    }
}

fn queue_limit(cap: u64) -> usize {
    (cap / 4).clamp(64 * 1024, 2 * 1024 * 1024) as usize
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
        let ok = unsafe { (a.send)(handle, data.as_ptr(), data.len() as u32, &mut sent, addr.as_ptr()) };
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

pub fn run(shared: Arc<EngineShared>, exe_dir: std::path::PathBuf, writable: bool) {
    let mut api: Option<Api> = None;
    let mut backoff = 2u64;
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
                    shared.wait_wake(backoff * 1000);
                    backoff = (backoff * 2).min(25);
                    continue;
                }
            }
        }
        let a = api.unwrap();
        let filter = b"(tcp or udp) and !loopback\0";
        let handle = unsafe { (a.open)(filter.as_ptr(), LAYER_NETWORK, 0, 0) };
        if handle == -1 || handle == 0 {
            let code = unsafe { GetLastError() };
            shared.set_state(EngineState::Unavailable(driver::open_error(code)));
            shared.wait_wake(backoff * 1000);
            backoff = (backoff * 2).min(25);
            continue;
        }
        backoff = 2;
        configure(a, handle);
        let flow_stop = Arc::new(AtomicBool::new(false));
        let flow_handle = unsafe { (a.open)(c"true".as_ptr() as *const u8, LAYER_FLOW, 0, FLAG_SNIFF | FLAG_RECV_ONLY) };
        let ft = if flow_handle != -1 && flow_handle != 0 {
            let fs = shared.clone();
            let stop = flow_stop.clone();
            Some(std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flow_loop(a, flow_handle, fs, stop)));
            }))
        } else {
            None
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
        if flow_handle != -1 && flow_handle != 0 {
            unsafe { (a.shutdown)(flow_handle, SHUTDOWN_RECV) };
        }
        if let Some(t) = ft {
            let _ = t.join();
        }
        unsafe { (a.close)(handle) };
        if flow_handle != -1 && flow_handle != 0 {
            unsafe { (a.close)(flow_handle) };
        }
        if let Some(e) = err {
            // Back off before reopening: a receive that fails at
            // once used to make this loop spin a core.
            shared.set_state(EngineState::Unavailable(e));
            shared.wait_wake(backoff * 1000);
            backoff = (backoff * 2).min(25);
        } else {
            // A clean end (policy emptied, or stop): no rate
            // policy is active any more, and the state must say
            // so rather than leaving "Running" over a closed
            // capture.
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
    for (param, value) in [(PARAM_QUEUE_LENGTH, 16384u64), (PARAM_QUEUE_TIME, 2000), (PARAM_QUEUE_SIZE, 16 * 1024 * 1024)] {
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
) {
    let mut buf = vec![0u8; PKT_BUF];
    let mut addr = [0u8; ADDR_LEN];
    while !stop.load(Ordering::Relaxed) {
        let mut len = 0u32;
        let ok = unsafe { (a.recv)(handle, buf.as_mut_ptr(), buf.len() as u32, &mut len, addr.as_mut_ptr()) };
        if ok == 0 {
            // Shutdown or a dead handle: the session is ending.
            return;
        }
        if len == 0 || len as usize > buf.len() {
            continue;
        }
        let hb = heartbeat.load(Ordering::Relaxed);
        if hb != 0 && now_ns().saturating_sub(hb) > WATCHDOG_NS {
            unsafe { (a.shutdown)(handle, SHUTDOWN_BOTH) };
            return;
        }
        let pkt = Packet { data: buf[..len as usize].to_vec(), addr };
        match tx.try_send(pkt) {
            Ok(()) => {}
            Err(TrySendError::Full(p)) => {
                let mut h = lock(&health);
                h.send(a, handle, &p.data, &p.addr);
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Returns Some(error) if the loop died unexpectedly.
fn shaper(a: Api, handle: isize, shared: &EngineShared, _initial: &Policy) -> Option<String> {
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
    let mut flows_cache: HashMap<SockKey, AppKey> = HashMap::new();
    let mut flows_ver = u64::MAX;
    let mut flows_at = Instant::now() - Duration::from_secs(1);
    let mut global_q: usize = 0;
    let health = Arc::new(Mutex::new(SendHealth::default()));
    let heartbeat = Arc::new(AtomicU64::new(now_ns()));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (tx, rx): (SyncSender<Packet>, Receiver<Packet>) = sync_channel(CHANNEL_CAP);
    let reader = {
        let (a2, stop2, hb2, h2) = (a, reader_stop.clone(), heartbeat.clone(), health.clone());
        std::thread::spawn(move || reader_loop(a2, handle, tx, stop2, hb2, h2))
    };
    // The reader exists now: the session is really running.
    shared.set_state(EngineState::Running);

    let result = 'session: loop {
        heartbeat.store(now_ns(), Ordering::Relaxed);
        if shared.stop.load(Ordering::Relaxed) {
            break None;
        }
        let ver = shared.policy_version.load(Ordering::Acquire);
        if ver != pol_ver {
            let pol = lock(&shared.policy).clone();
            pol_ver = ver;
            if !pol.any {
                break None;
            }
            rules = rules_of(&pol);
            *lock(&shared.applied) = Some(pol);
            // Forget shapers of apps no longer capped once their
            // queues have drained.
            shapes.retain(|p, s| s.q_bytes > 0 || matches!(rules.get(&**p), Some(Rule::Cap(_))));
        }
        // The socket table: a pointer swap when it changed.
        {
            let p = lock(&shared.ports);
            if p.0 != ports_ver {
                ports_ver = p.0;
                ports_cache = p.1.clone();
            }
        }
        // The flow table: a snapshot when it changed, at most
        // every 50 ms — never a lock per packet.
        if shared.flows_version.load(Ordering::Acquire) != flows_ver && flows_at.elapsed() >= Duration::from_millis(50) {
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
                for q in [&mut s.q_up, &mut s.q_down] {
                    while let Some(front) = q.front() {
                        if front.due <= now {
                            let held = q.pop_front().unwrap();
                            s.q_bytes -= held.data.len();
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
                            s.q_bytes -= held.data.len();
                            global_q -= held.data.len();
                        } else {
                            break;
                        }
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
            Duration::from_nanos(next_due.saturating_sub(now_ns())).clamp(Duration::from_millis(0), Duration::from_millis(50))
        };
        match rx.recv_timeout(wait) {
            Ok(p) => {
                let mut h = lock(&health);
                handle_pkt(a, handle, &p.data, &p.addr, &rules, &mut shapes, &ports_cache, &flows_cache, &mut h, &mut global_q);
                if h.broken() {
                    break 'session Some("Rate controls are off: packets could not be handed back to Windows, so the capture was closed and your connection was left untouched.".into());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                break 'session Some("Rate controls are off: the packet reader stopped, so the capture was closed and your connection was left untouched.".into());
            }
        }
    };
    // Stop the reader (a shutdown unblocks its receive), then
    // flush everything still held before the handle closes.
    reader_stop.store(true, Ordering::Relaxed);
    unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
    let _ = reader.join();
    {
        let mut h = lock(&health);
        for s in shapes.values_mut() {
            for q in [&mut s.q_up, &mut s.q_down] {
                for held in q.drain(..) {
                    h.send(a, handle, &held.data, &held.addr);
                }
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn handle_pkt(
    a: Api,
    handle: isize,
    data: &[u8],
    addr: &[u8; ADDR_LEN],
    rules: &HashMap<String, Rule>,
    shapes: &mut HashMap<AppKey, AppShape>,
    ports: &HashMap<SockKey, AppKey>,
    flows: &HashMap<SockKey, AppKey>,
    health: &mut SendHealth,
    global_q: &mut usize,
) {
    let info = match pkt::parse(data) {
        Some(i) => i,
        None => {
            health.send(a, handle, data, addr);
            return;
        }
    };
    let outbound = addr[10] & 0x02 != 0;
    let (local_raw, lport) = if outbound { (info.src, info.sport) } else { (info.dst, info.dport) };
    let (v6, local) = pkt::unmapped(info.v6, local_raw);
    let key: SockKey = (info.proto, v6, local, lport);
    // Exact flow first, then the socket table: the exact local
    // address, then a socket bound to the wildcard address of
    // its family, then a dual-stack v6 socket bound to "::"
    // carrying v4 traffic.
    let path: Option<AppKey> = flows
        .get(&key)
        .cloned()
        .or_else(|| ports.get(&key).cloned())
        .or_else(|| ports.get(&(info.proto, v6, [0u8; 16], lport)).cloned())
        .or_else(|| if v6 { None } else { ports.get(&(info.proto, true, [0u8; 16], lport)).cloned() });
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
    if s.cap != cap {
        s.cap = cap;
        s.up.set_rate(cap);
        s.down.set_rate(cap);
    }
    // Control packets never wait: TCP handshakes, bare ACKs,
    // teardown. Non-first fragments carry no ports to pace by.
    let control = info.proto == 6 && (info.tcp_flags & 0x07 != 0 || info.payload == 0);
    if control || !info.has_ports {
        health.send(a, handle, data, addr);
        return;
    }
    let now = now_ns();
    let wire = (data.len() as u64).max(84);
    let (pacer, q) = if outbound { (&mut s.up, &mut s.q_up) } else { (&mut s.down, &mut s.q_down) };
    // Priority lane: small packets and DNS skip the queue on a
    // per-second credit. They are still charged to the pacer, so
    // the cap holds: before, they bypassed it entirely and an app
    // made of small packets (a game, a call) ignored a low limit.
    let remote_port = if outbound { info.dport } else { info.sport };
    let small = data.len() <= 128 || remote_port == 53;
    if small {
        if now.saturating_sub(s.lane_at) > 1_000_000_000 {
            s.lane = (s.cap / 4).clamp(4 * 1024, 64 * 1024);
            s.lane_at = now;
        }
        if s.lane >= data.len() as u64 {
            s.lane -= data.len() as u64;
            let _ = pacer.delay(now, wire);
            health.send(a, handle, data, addr);
            return;
        }
    }
    if pacer.wait(now) == 0 {
        let _ = pacer.delay(now, wire);
        health.send(a, handle, data, addr);
        return;
    }
    let limit = queue_limit(s.cap);
    // Make room by dropping the oldest held packets of this
    // direction (head drop keeps the newest data flowing).
    while s.q_bytes + data.len() > limit || *global_q + data.len() > GLOBAL_Q_MAX {
        match q.pop_front() {
            Some(h) => {
                s.q_bytes -= h.data.len();
                *global_q -= h.data.len();
            }
            None => break,
        }
    }
    if s.q_bytes + data.len() > limit || *global_q + data.len() > GLOBAL_Q_MAX {
        return; // still no room: drop, uncharged
    }
    // Charge only on admit: a dropped packet must not push
    // the pacer clock for the packets behind it.
    let delay = pacer.delay(now, wire);
    s.q_bytes += data.len();
    *global_q += data.len();
    q.push_back(Held { data: data.to_vec(), addr: *addr, due: now + delay, queued: now });
}

/// Flow events give exact per-process attribution. The driver
/// reports every flow in 16-byte form; v4 rides appear mapped.
fn flow_loop(a: Api, handle: isize, shared: Arc<EngineShared>, stop: Arc<AtomicBool>) {
    let mut cache = super::proc::ProcCache::default();
    let mut interned: HashMap<String, AppKey> = HashMap::new();
    let mut seen = 0u64;
    let mut addr = [0u8; ADDR_LEN];
    while !stop.load(Ordering::Relaxed) {
        let mut len = 0u32;
        let ok = unsafe { (a.recv)(handle, std::ptr::null_mut(), 0, &mut len, addr.as_mut_ptr()) };
        if ok == 0 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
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
            if let Some(id) = id {
                let app = interned.entry(id.path.clone()).or_insert_with(|| Arc::from(id.path.as_str())).clone();
                {
                    let mut f = lock(&shared.flows);
                    for k in keys {
                        f.insert(k, app.clone());
                    }
                    if f.len() > 16384 {
                        f.clear();
                        interned.clear();
                    }
                }
                shared.flows_version.fetch_add(1, Ordering::Release);
            }
            // The pid cache only grows; start it afresh now and
            // then so exited processes do not accumulate.
            seen += 1;
            if seen.is_multiple_of(20_000) {
                cache = super::proc::ProcCache::default();
            }
        } else if event == 2 {
            {
                let mut f = lock(&shared.flows);
                for k in keys {
                    f.remove(&k);
                }
            }
            shared.flows_version.fetch_add(1, Ordering::Release);
        }
    }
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
    unsafe extern "system" fn fake_recv(_h: isize, buf: *mut u8, buflen: u32, len: *mut u32, addrp: *mut u8) -> i32 {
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
    unsafe extern "system" fn fake_send(_h: isize, data: *const u8, len: u32, sent: *mut u32, _a: *const u8) -> i32 {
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
        Api { open: fake_open, recv: fake_recv, send: fake_send, close: fake_close, shutdown: fake_shutdown, set_param: None }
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
    fn shaper_paces_caps_passes_bystanders_marks_boost() {
        let (script_tx, script_rx): (ScriptTx, ScriptRx) = channel();
        *lock(&SCRIPT) = Some(script_rx);
        lock(&SENT).clear();
        FAKE_STOP.store(false, Ordering::Relaxed);

        let shared = EngineShared::new();
        let capped: AppKey = Arc::from("c:\\capped.exe");
        let boosted: AppKey = Arc::from("c:\\boosted.exe");
        let bystander: AppKey = Arc::from("c:\\plain.exe");
        let mut ports: HashMap<SockKey, AppKey> = HashMap::new();
        let mut local = [0u8; 16];
        local[..4].copy_from_slice(&[10, 0, 0, 2]);
        ports.insert((6, false, local, 5001), capped.clone());
        ports.insert((6, false, local, 5002), boosted.clone());
        ports.insert((6, false, local, 5003), bystander.clone());
        *lock(&shared.ports) = (1, Arc::new(ports));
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
        let res = done_rx.recv_timeout(Duration::from_secs(10)).expect("shaper must finish");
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
        assert!(boo.iter().all(|(_, p)| p[1] >> 2 == 46), "boost must mark EF");
        // Capped pacing: 40 x ~1544 wire bytes at 100 KB/s —
        // the tail must be spread over hundreds of ms, and the
        // bystanders must not be stuck behind them.
        let first_cap = cap.first().unwrap().0;
        let last_cap = cap.last().unwrap().0;
        assert!(last_cap.duration_since(first_cap) >= Duration::from_millis(300), "cap must pace, spread was {:?}", last_cap.duration_since(first_cap));
        let last_by = by.last().unwrap().0;
        assert!(last_by.duration_since(first_cap) < Duration::from_millis(300), "bystanders must not wait on the capped queue");
    }
}
