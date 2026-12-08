//! The rate engine: one packet capture, one scheduler. Boost,
//! Limit and Focus budgets ride the same pacer;
//! Block drops here too while the engine runs. Opens only while
//! a rate policy exists, closes the moment the last one goes.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::core::pkt;
use crate::core::shape::Pacer;
use crate::model::{EngineState, Policy};

use super::driver::{self, Api, ADDR_LEN, LAYER_FLOW, LAYER_NETWORK, FLAG_SNIFF, FLAG_RECV_ONLY, PARAM_QUEUE_LEN, PARAM_QUEUE_TIME, SHUTDOWN_RECV};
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
    pub state: Mutex<EngineState>,
    /// Fallback attribution from the OS tables, versioned.
    pub ports: Mutex<(u64, PortMap)>,
    /// Exact attribution from flow events.
    pub flows: Mutex<HashMap<SockKey, AppKey>>,
    pub wake_m: Mutex<()>,
    pub wake: Condvar,
    pub stop: AtomicBool,
}

impl EngineShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            policy: Mutex::new(Policy::default()),
            policy_version: AtomicU64::new(0),
            state: Mutex::new(EngineState::Idle),
            ports: Mutex::new((0, Arc::new(HashMap::new()))),
            flows: Mutex::new(HashMap::new()),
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

fn epoch() -> &'static Instant {
    static E: OnceLock<Instant> = OnceLock::new();
    E.get_or_init(Instant::now)
}

fn now_ns() -> u64 {
    epoch().elapsed().as_nanos() as u64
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

struct PendingIo {
    ov: OVERLAPPED,
    recv_len: u32,
    addr_len: u32,
}

const ERROR_IO_PENDING: u32 = 997;
const ERROR_IO_INCOMPLETE: u32 = 996;

const BATCH_BUF: usize = 256 * 1024;
const BATCH_ADDRS: usize = 1024;
const MAX_WAIT_NS: u64 = 2_000_000_000;
/// All held packets together, across apps.
const GLOBAL_Q_MAX: usize = 32 * 1024 * 1024;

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
        if let Some(sp) = a.set_param {
            unsafe {
                sp(handle, PARAM_QUEUE_TIME, 2000);
                sp(handle, PARAM_QUEUE_LEN, 16384);
            }
        }
        let flow_stop = Arc::new(AtomicBool::new(false));
        let flow_handle = unsafe {
            (a.open)(c"true".as_ptr() as *const u8, LAYER_FLOW, 0, FLAG_SNIFF | FLAG_RECV_ONLY)
        };
        let ft = if flow_handle != -1 && flow_handle != 0 {
            let fs = shared.clone();
            let stop = flow_stop.clone();
            Some(std::thread::spawn(move || flow_loop(a, flow_handle, fs, stop)))
        } else {
            None
        };
        shared.set_state(EngineState::Running);
        let err = shaper(a, handle, &shared, &pol);
        // Drain everything held, then close.
        unsafe { (a.shutdown)(handle, SHUTDOWN_RECV) };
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
        }
    }
}

/// Returns Some(error) if the loop died unexpectedly.
fn shaper(a: Api, handle: isize, shared: &EngineShared, initial: &Policy) -> Option<String> {
    let mut shapes: HashMap<AppKey, AppShape> = HashMap::new();
    let mut rules = rules_of(initial);
    let mut pol_ver = shared.policy_version.load(Ordering::Acquire);
    let mut ports_cache: PortMap = Arc::new(HashMap::new());
    let mut ports_ver = u64::MAX;

    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        return Some("event creation failed".into());
    }
    let mut buf = vec![0u8; BATCH_BUF];
    let mut addrs = vec![0u8; ADDR_LEN * BATCH_ADDRS];
    let mut global_q: usize = 0;
    // The read in flight: its OVERLAPPED and out-lengths must
    // stay put until it completes, so they live on the heap.
    let mut io: Box<PendingIo> = Box::new(PendingIo { ov: unsafe { std::mem::zeroed() }, recv_len: 0, addr_len: 0 });
    let mut pending = false;

    let result = loop {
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
            // Forget shapers of apps no longer capped once their
            // queues have drained.
            shapes.retain(|p, s| s.q_bytes > 0 || matches!(rules.get(&**p), Some(Rule::Cap(_))));
        }
        // The socket table: a pointer swap when it changed, and
        // nothing at all otherwise. (It used to be deep-copied on
        // every pass of this loop — every packet batch and every
        // 50 ms timeout.)
        {
            let p = lock(&shared.ports);
            if p.0 != ports_ver {
                ports_ver = p.0;
                ports_cache = p.1.clone();
            }
        }

        // Flush due packets first.
        let now = now_ns();
        let mut next_due = u64::MAX;
        for s in shapes.values_mut() {
            for q in [&mut s.q_up, &mut s.q_down] {
                while let Some(front) = q.front() {
                    if front.due <= now {
                        let h = q.pop_front().unwrap();
                        s.q_bytes -= h.data.len();
                        global_q -= h.data.len();
                        send_pkt(a, handle, &h.data, &h.addr);
                    } else {
                        next_due = next_due.min(front.due);
                        break;
                    }
                }
                // Over-age packets are dropped, not sent late.
                while let Some(front) = q.front() {
                    if now.saturating_sub(front.queued) > MAX_WAIT_NS {
                        let h = q.pop_front().unwrap();
                        s.q_bytes -= h.data.len();
                        global_q -= h.data.len();
                    } else {
                        break;
                    }
                }
            }
        }
        let wait_ms = if next_due == u64::MAX {
            50
        } else {
            ((next_due.saturating_sub(now_ns())) / 1_000_000).clamp(1, 50) as u32
        };

        // Receive a batch (overlapped so held packets still flush).
        // One read is ever outstanding: on a timeout it stays
        // pending and is waited on again next pass. Re-issuing a
        // read every timeout used to stack overlapped reads into
        // the same buffer with an OVERLAPPED that had gone out
        // of scope.
        if !pending {
            io.ov = unsafe { std::mem::zeroed() };
            io.ov.hEvent = event;
            io.recv_len = 0;
            io.addr_len = (ADDR_LEN * BATCH_ADDRS) as u32;
            let ok = unsafe {
                (a.recv_ex)(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut io.recv_len,
                    0,
                    addrs.as_mut_ptr(),
                    &mut io.addr_len,
                    &mut io.ov,
                )
            };
            if ok == 0 {
                let e = unsafe { GetLastError() };
                if e != ERROR_IO_PENDING {
                    break Some(format!("receive failed ({e})"));
                }
                pending = true;
            }
        }
        let recv_len = if pending {
            let w = unsafe { WaitForSingleObject(event, wait_ms) };
            if w != WAIT_OBJECT_0 {
                continue; // timeout: flush loop runs again
            }
            let mut got = 0u32;
            let done = unsafe {
                windows_sys::Win32::System::IO::GetOverlappedResult(handle as *mut _, &io.ov, &mut got, 0)
            };
            if done == 0 {
                let e = unsafe { GetLastError() };
                if e == ERROR_IO_INCOMPLETE {
                    continue;
                }
                pending = false;
                continue;
            }
            pending = false;
            got
        } else {
            io.recv_len
        };
        let addr_len = io.addr_len;
        if recv_len == 0 {
            continue;
        }
        let n_pkts = addr_len as usize / ADDR_LEN;
        let mut off = 0usize;
        for i in 0..n_pkts {
            if off >= recv_len as usize {
                break;
            }
            let plen = pkt_len(&buf[off..recv_len as usize]);
            if plen == 0 || off + plen > recv_len as usize {
                break;
            }
            let data = &buf[off..off + plen];
            let mut addr = [0u8; ADDR_LEN];
            addr.copy_from_slice(&addrs[i * ADDR_LEN..(i + 1) * ADDR_LEN]);
            off += plen;
            handle_pkt(
                a,
                handle,
                data,
                &mut addr,
                &rules,
                &mut shapes,
                &ports_cache,
                shared,
                &mut global_q,
            );
        }
    };
    // Cancel the read in flight and wait for it to finish before
    // its buffers go away.
    if pending {
        unsafe {
            windows_sys::Win32::System::IO::CancelIoEx(handle as *mut _, &io.ov);
            let mut got = 0u32;
            windows_sys::Win32::System::IO::GetOverlappedResult(handle as *mut _, &io.ov, &mut got, 1);
        }
    }
    // Flush held packets on the way out.
    for s in shapes.values_mut() {
        for q in [&mut s.q_up, &mut s.q_down] {
            for h in q.drain(..) {
                send_pkt(a, handle, &h.data, &h.addr);
            }
        }
    }
    unsafe { CloseHandle(event) };
    result
}

fn pkt_len(b: &[u8]) -> usize {
    if b.len() < 4 {
        return 0;
    }
    match b[0] >> 4 {
        4 => u16::from_be_bytes([b[2], b[3]]) as usize,
        6 if b.len() >= 6 => 40 + u16::from_be_bytes([b[4], b[5]]) as usize,
        _ => 0,
    }
}

fn send_pkt(a: Api, handle: isize, data: &[u8], addr: &[u8; ADDR_LEN]) {
    let mut sent = 0u32;
    unsafe { (a.send)(handle, data.as_ptr(), data.len() as u32, &mut sent, addr.as_ptr()) };
}

#[allow(clippy::too_many_arguments)]
fn handle_pkt(
    a: Api,
    handle: isize,
    data: &[u8],
    addr: &mut [u8; ADDR_LEN],
    rules: &HashMap<String, Rule>,
    shapes: &mut HashMap<AppKey, AppShape>,
    ports: &HashMap<SockKey, AppKey>,
    shared: &EngineShared,
    global_q: &mut usize,
) {
    let info = match pkt::parse(data) {
        Some(i) => i,
        None => {
            send_pkt(a, handle, data, addr);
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
    let path: Option<AppKey> = {
        let f = lock(&shared.flows);
        f.get(&key).cloned()
    }
    .or_else(|| ports.get(&key).cloned())
    .or_else(|| ports.get(&(info.proto, v6, [0u8; 16], lport)).cloned())
    .or_else(|| if v6 { None } else { ports.get(&(info.proto, true, [0u8; 16], lport)).cloned() });
    let Some(path) = path else {
        send_pkt(a, handle, data, addr);
        return;
    };
    let cap = match rules.get(&*path) {
        Some(Rule::Drop) => return,
        Some(Rule::Boost) => {
            let mut v = data.to_vec();
            pkt::mark_ef(&mut v, &info);
            send_pkt(a, handle, &v, addr);
            return;
        }
        Some(Rule::Cap(c)) => *c,
        None => {
            send_pkt(a, handle, data, addr);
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
        send_pkt(a, handle, data, addr);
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
            send_pkt(a, handle, data, addr);
            return;
        }
    }
    let delay = pacer.delay(now, wire);
    if delay == 0 {
        send_pkt(a, handle, data, addr);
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
        return; // still no room: drop
    }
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
        let mut f = lock(&shared.flows);
        if event == 1 {
            let pid = u32::from_le_bytes(addr[32..36].try_into().unwrap());
            if let Some(id) = cache.get(pid) {
                let app = interned.entry(id.path.clone()).or_insert_with(|| Arc::from(id.path.as_str())).clone();
                for k in keys {
                    f.insert(k, app.clone());
                }
            }
            if f.len() > 16384 {
                f.clear();
                interned.clear();
            }
            // The pid cache only grows; start it afresh now and
            // then so exited processes do not accumulate.
            seen += 1;
            if seen.is_multiple_of(20_000) {
                cache = super::proc::ProcCache::default();
            }
        } else if event == 2 {
            for k in keys {
                f.remove(&k);
            }
        }
    }
}