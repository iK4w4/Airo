//! Per-app traffic from a private real-time ETW session on the
//! kernel network provider. The callback only adds counters;
//! all interpretation happens on the sampler thread.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Diagnostics::Etw::*;

use super::lock;

// Microsoft-Windows-Kernel-Network
const KNET_GUID: windows_sys::core::GUID = windows_sys::core::GUID {
    data1: 0x7dd42a49,
    data2: 0x5329,
    data3: 0x4832,
    data4: [0x8d, 0xfd, 0x43, 0xd9, 0x79, 0x15, 0x3a, 0x88],
};

// TCP send 10 (v4) / 26 (v6), UDP send 42 / 58, plus 14 / 30
// (retransmit-family sends); receive 11 / 27 / 43 / 59.
// Every payload starts with PID u32 then size u32.
const SEND_IDS: [u16; 6] = [10, 14, 26, 30, 42, 58];
const RECV_IDS: [u16; 4] = [11, 27, 43, 59];
const V6_IDS: [u16; 5] = [26, 27, 30, 58, 59];
const ERROR_ALREADY_EXISTS: u32 = 183;
// The core constant must stay the real Windows bit.
const _: () = assert!(crate::core::loss::UPDATE_LOG_FILE_MODE == EVENT_TRACE_REAL_TIME_MODE);
/// FlushTimer is in milliseconds (Windows 8 and later).
const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x0000_0010;

/// Local address classification, refreshed by the sampler.
#[derive(Default, Clone)]
pub struct IpClass {
    pub v4_wire: HashSet<u32>,
    pub v6_wire: HashSet<[u8; 16]>,
}

/// pid -> (wire_in, wire_out, tunnel_in, tunnel_out).
/// Wire bytes crossed the network once; tunnel bytes also ride
/// the wire under the VPN process, so totals count wire only.
pub type Counts = HashMap<u32, (u64, u64, u64, u64)>;

pub struct Shared {
    agg: Mutex<(Counts, IpClass)>,
    /// Live session handle with its generation (see
    /// core::loss::Reading::generation), kept together so a
    /// reading never pairs a new session with the old
    /// session's generation.
    session: Mutex<Option<(CONTROLTRACE_HANDLE, u64)>>,
    next_generation: AtomicU64,
    stopped: AtomicBool,
    /// Why measurement is not running; None while it is.
    error: Mutex<Option<String>>,
}

/// A human sentence for a trace-session error code.
pub fn describe(rc: u32) -> String {
    let why = match rc {
        5 => "Windows refused access - Airo needs administrator rights",
        1450 | 1816 => "Windows is out of trace sessions - close other monitoring tools or restart",
        _ => "the traffic session would not start",
    };
    format!("Traffic measurement is off: {why} (error {rc}).")
}

impl Shared {
    pub fn set_error(&self, e: Option<String>) {
        *lock(&self.error) = e;
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            agg: Mutex::new((Counts::new(), IpClass::default())),
            session: Mutex::new(None),
            next_generation: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            error: Mutex::new(None),
        })
    }

    pub fn set_class(&self, class: IpClass) {
        lock(&self.agg).1 = class;
    }

    pub fn drain(&self) -> Counts {
        std::mem::take(&mut lock(&self.agg).0)
    }

    /// Cumulative loss counters plus pool allocated/free
    /// buffers for this session; None when there is no
    /// session or the query fails, so a failed read is
    /// never mistaken for a clean one. The two loss
    /// counters count different things and stay separate.
    pub fn loss(&self) -> Option<crate::core::loss::Reading> {
        let s = lock(&self.session);
        let (handle, generation) = (*s)?;
        let mut props = PropsBuf::new(&session_name());
        let rc = unsafe {
            ControlTraceW(
                handle,
                std::ptr::null(),
                props.ptr(),
                EVENT_TRACE_CONTROL_QUERY,
            )
        };
        if rc != 0 {
            return None;
        }
        let p = unsafe { &*props.ptr() };
        Some(crate::core::loss::Reading {
            events_lost: p.EventsLost,
            buffers_lost: p.RealTimeBuffersLost,
            allocated: p.NumberOfBuffers,
            free: p.FreeBuffers,
            ceiling: p.MaximumBuffers,
            generation,
        })
    }

    /// Raise the session's buffer-pool ceiling after loss.
    /// MaximumBuffers is one of the few properties
    /// ControlTrace can update live, and buffers are only
    /// allocated as they fill, so a higher ceiling costs
    /// nothing until a burst needs it. False when there is
    /// no session or the update is refused.
    pub fn grow_pool(&self, max_buffers: u32) -> bool {
        let s = lock(&self.session);
        let Some((handle, _)) = *s else { return false };
        let mut props = PropsBuf::for_update(&session_name(), max_buffers);
        let rc = unsafe {
            ControlTraceW(
                handle,
                std::ptr::null(),
                props.ptr(),
                EVENT_TRACE_CONTROL_UPDATE,
            )
        };
        rc == 0
    }
}

/// This process's session name. The fixed name "Airo" meant
/// a second tool (or a second Airo) using it got its session
/// stopped out from under it on our start: ALREADY_EXISTS
/// was answered by stopping whatever held the name. A
/// per-process name can only collide with our own earlier
/// session, which is the one case stopping is right.
fn session_name() -> String {
    format!("Airo-{}", std::process::id())
}

fn logger_name() -> Vec<u16> {
    session_name()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// EVENT_TRACE_PROPERTIES plus the logger name, 8-byte aligned.
#[repr(align(8))]
struct PropsBuf([u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);

impl PropsBuf {
    fn new(name: &str) -> Self {
        let struct_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
        let mut buf = PropsBuf([0u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let props = buf.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*props).Wnode.BufferSize = buf.0.len() as u32;
            (*props).Wnode.ClientContext = 1; // QPC
            (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*props).BufferSize = 128;
            (*props).MinimumBuffers = 16;
            (*props).MaximumBuffers = crate::core::loss::START_MAX_BUFFERS;
            // Flush every 250 ms instead of every second, so the
            // half-second sampler sees fresh counts and speeds
            // follow reality closely instead of in 1 s bursts.
            (*props).LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_USE_MS_FLUSH_TIMER;
            (*props).FlushTimer = 250;
            (*props).LoggerNameOffset = struct_size as u32;
            let dst = buf.0.as_mut_ptr().add(struct_size) as *mut u16;
            for (i, ch) in wide.iter().enumerate() {
                std::ptr::write_unaligned(dst.add(i), *ch);
            }
        }
        buf
    }

    /// Minimal properties for EVENT_TRACE_CONTROL_UPDATE:
    /// MaximumBuffers is the change; FlushTimer 0 means
    /// "leave it", but LogFileMode must name real-time
    /// mode or the update turns delivery off.
    fn for_update(name: &str, max_buffers: u32) -> Self {
        let mut buf = PropsBuf::new(name);
        unsafe {
            let props = buf.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*props).BufferSize = 0;
            (*props).MinimumBuffers = 0;
            (*props).MaximumBuffers = max_buffers;
            (*props).LogFileMode = crate::core::loss::UPDATE_LOG_FILE_MODE;
            (*props).FlushTimer = 0;
        }
        buf
    }

    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

// SAFETY: ETW guarantees a valid EVENT_RECORD for the call;
// every payload read is length-guarded. A panic must never
// unwind through this FFI boundary into ProcessTrace, so
// the body runs under catch_unwind: one bad event costs
// its counters, not the consumer.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        on_event_inner(record)
    }));
}

unsafe fn on_event_inner(record: *mut EVENT_RECORD) {
    unsafe {
        let rec = &*record;
        let id = rec.EventHeader.EventDescriptor.Id;
        let is_send = SEND_IDS.contains(&id);
        let is_recv = RECV_IDS.contains(&id);
        if (!is_send && !is_recv) || rec.UserData.is_null() || rec.UserDataLength < 8 {
            return;
        }
        let shared = match SHARED.get() {
            Some(s) => s,
            None => return,
        };
        let data =
            std::slice::from_raw_parts(rec.UserData as *const u8, rec.UserDataLength as usize);
        let payload_pid = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as u64;
        // Payload pid only: the header's ProcessId is whatever
        // ran on that processor, not the socket owner, so a
        // payload of 0 stays unattributed (wire totals only).
        let pid = crate::core::attrib::event_pid(payload_pid, rec.EventHeader.ProcessId);
        let v6 = V6_IDS.contains(&id);
        // Payload carries daddr then saddr; the local end is
        // saddr on sends, daddr on receives.
        let mut a = lock(&shared.agg);
        let (counts, class) = &mut *a;
        let wire = if v6 {
            if data.len() < 40 {
                return;
            }
            let daddr: [u8; 16] = data[8..24].try_into().unwrap();
            let saddr: [u8; 16] = data[24..40].try_into().unwrap();
            let (local, remote) = if is_send {
                (saddr, daddr)
            } else {
                (daddr, saddr)
            };
            let loop6 = |x: &[u8; 16]| {
                (x[..15] == [0u8; 15] && x[15] == 1)
                    || (x[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] && x[12] == 127)
            };
            if loop6(&local) || loop6(&remote) {
                return;
            }
            class.v6_wire.contains(&local)
        } else {
            if data.len() < 16 {
                return;
            }
            let daddr = u32::from_le_bytes(data[8..12].try_into().unwrap());
            let saddr = u32::from_le_bytes(data[12..16].try_into().unwrap());
            let (local, remote) = if is_send {
                (saddr, daddr)
            } else {
                (daddr, saddr)
            };
            // Network order in memory: first octet is the low byte.
            if (local & 0xff) == 127 || (remote & 0xff) == 127 {
                return;
            }
            class.v4_wire.contains(&local)
        };
        let e = counts.entry(pid).or_insert((0, 0, 0, 0));
        match (wire, is_recv) {
            (true, true) => e.0 += size,
            (true, false) => e.1 += size,
            (false, true) => e.2 += size,
            (false, false) => e.3 += size,
        }
    }
}

/// Start one trace session and enable the provider on it.
/// The handle lands in `shared.session`; nothing consumes yet.
fn start_session(shared: &Shared, name: &[u16]) -> Result<(), u32> {
    let mut props = PropsBuf::new(&session_name());
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    let mut rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
    if rc == ERROR_ALREADY_EXISTS {
        let mut stop_props = PropsBuf::new(&session_name());
        unsafe {
            ControlTraceW(
                CONTROLTRACE_HANDLE { Value: 0 },
                name.as_ptr(),
                stop_props.ptr(),
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
    }
    if rc != 0 {
        return Err(rc);
    }
    // All-ones keyword mask: a zero mask starves the session.
    let rc2 = unsafe {
        EnableTraceEx2(
            handle,
            &KNET_GUID,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            5,
            u64::MAX,
            0,
            0,
            std::ptr::null(),
        )
    };
    if rc2 != 0 {
        let mut stop_props = PropsBuf::new(&session_name());
        unsafe {
            ControlTraceW(
                handle,
                std::ptr::null(),
                stop_props.ptr(),
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        return Err(rc2);
    }
    let generation = shared.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
    *lock(&shared.session) = Some((handle, generation));
    Ok(())
}

/// Stop the live session, if any, without marking the whole
/// measurement stopped: the consumer thread uses this between
/// a death and its restart, where `stopped` must stay false
/// or the restart would read as Airo's own shutdown.
fn stop_session(shared: &Shared) {
    if let Some((handle, _)) = lock(&shared.session).take() {
        let mut props = PropsBuf::new(&session_name());
        unsafe {
            ControlTraceW(
                handle,
                std::ptr::null(),
                props.ptr(),
                EVENT_TRACE_CONTROL_STOP,
            )
        };
    }
}

/// Open the consumer on the live session and process until
/// it ends. Returns the processing call's code, or the open
/// failure's code when no consumer ever opened.
fn consume(name: &[u16]) -> u32 {
    let mut trace = PROCESSTRACE_HANDLE { Value: u64::MAX };
    for _ in 0..5 {
        let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
        logfile.LoggerName = name.as_ptr() as *mut u16;
        logfile.Anonymous1 = EVENT_TRACE_LOGFILEW_0 {
            ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
        };
        logfile.Anonymous2 = EVENT_TRACE_LOGFILEW_1 {
            EventRecordCallback: Some(on_event),
        };
        trace = unsafe { OpenTraceW(&mut logfile) };
        if trace.Value != u64::MAX {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if trace.Value == u64::MAX {
        return unsafe { GetLastError() };
    }
    let rc = unsafe { ProcessTrace(&trace, 1, std::ptr::null(), std::ptr::null()) };
    unsafe { CloseTrace(trace) };
    rc
}

/// Stop trace sessions a crashed earlier Airo left behind:
/// names are per-process (`Airo-<pid>`, `AiroNames-<pid>`),
/// so a crash orphaned its sessions under a dead pid and
/// nothing ever removed them — kernel buffers accumulating
/// across crashes. Conservative: only a session whose pid
/// is provably gone (OpenProcess says no such process) is
/// stopped; a reused pid or an access refusal keeps it, so
/// a live second copy is never stopped out from under
/// itself. Best-effort throughout: any failure just leaves
/// the orphan for the next launch.
pub fn sweep_orphan_sessions(prefix: &str) {
    const MAX_SESSIONS: usize = 64;
    // Query buffers carry room for other tools' session and
    // log-file names, not just Airo's short ones: a buffer
    // too small for a foreign long name fails the whole
    // query, and the sweep would silently never run.
    let struct_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let buf_bytes = struct_size + 4096;
    let mut bufs: Vec<Vec<u64>> = (0..MAX_SESSIONS)
        .map(|_| vec![0u64; buf_bytes.div_ceil(8)])
        .collect();
    for buf in &mut bufs {
        unsafe {
            let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*props).Wnode.BufferSize = buf_bytes as u32;
            (*props).LoggerNameOffset = struct_size as u32;
            (*props).LogFileNameOffset = (struct_size + 2048) as u32;
        }
    }
    let mut ptrs: Vec<*mut EVENT_TRACE_PROPERTIES> = bufs
        .iter_mut()
        .map(|b| b.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES)
        .collect();
    let mut count: u32 = 0;
    let rc = unsafe { QueryAllTracesW(ptrs.as_mut_ptr(), MAX_SESSIONS as u32, &mut count) };
    if rc != 0 {
        return;
    }
    let own = std::process::id();
    for buf in bufs.iter_mut().take((count as usize).min(MAX_SESSIONS)) {
        let name = unsafe {
            let props = &*(buf.as_ptr() as *const EVENT_TRACE_PROPERTIES);
            let offset = props.LoggerNameOffset as usize;
            if offset == 0 || offset >= buf_bytes {
                continue;
            }
            let start = (buf.as_ptr() as *const u8).add(offset) as *const u16;
            let max = (buf_bytes - offset) / 2;
            let mut wide = Vec::new();
            for i in 0..max {
                let ch = std::ptr::read_unaligned(start.add(i));
                if ch == 0 {
                    break;
                }
                wide.push(ch);
            }
            String::from_utf16_lossy(&wide)
        };
        let Some(pid) = crate::core::loss::orphan_session_pid(&name, prefix, own) else {
            continue;
        };
        if !pid_gone(pid) {
            continue;
        }
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut stop_props = PropsBuf::new(&name);
        unsafe {
            ControlTraceW(
                CONTROLTRACE_HANDLE { Value: 0 },
                wide.as_ptr(),
                stop_props.ptr(),
                EVENT_TRACE_CONTROL_STOP,
            );
        }
    }
}

/// True only when Windows says no such process exists.
/// Access denied means it exists; anything else is unknown
/// and treated as alive.
fn pid_gone(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if !h.is_null() {
        unsafe { CloseHandle(h) };
        return false;
    }
    // ERROR_INVALID_PARAMETER: the pid names no process.
    unsafe { GetLastError() == 87 }
}

/// Start the session and its consumer thread. The first
/// attempt runs here so a launch failure reports at once;
/// the thread then owns the session for the rest of the
/// run, restarting it after the shared backoff whenever
/// the consumer ends unasked or a start fails -- the same
/// recovery the sampler, probe and engine already get.
/// Only Airo's own stop ends the thread.
pub fn start(shared: Arc<Shared>) -> Result<(), u32> {
    sweep_orphan_sessions("Airo-");
    let _ = SHARED.set(shared.clone());
    let name = logger_name();
    let first = start_session(&shared, &name);
    if first.is_ok() && shared.stopped.load(Ordering::Relaxed) {
        stop(&shared);
        return Ok(());
    }
    let shared2 = shared.clone();
    std::thread::spawn(move || {
        // Supervised: a panic anywhere in the loop used to
        // kill this thread outright, leaving measurement
        // dead (or a session running undrained) until
        // relaunch. Catch, stop the session, restart. The
        // backoff lives here, across incarnations: it used
        // to be rebuilt inside each loop and the supervisor
        // waited a flat 2 s, so a loop that panicked at
        // once restarted every 2 s forever, hammering
        // StartTrace. One shared backoff sizes both the
        // in-loop restart waits and the panic wait, from
        // how long the incarnation actually ran.
        let mut pending = Some(first);
        let mut backoff = crate::core::policy::RestartBackoff::new();
        loop {
            let shared3 = shared2.clone();
            let name2 = name.clone();
            let first_pending = pending.take();
            let started = std::time::Instant::now();
            let backoff_ref = &mut backoff;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                etw_loop(shared3, name2, first_pending, backoff_ref)
            }));
            if shared2.stopped.load(Ordering::Relaxed) {
                return;
            }
            shared2.set_error(Some(
                "Traffic measurement hit a fault and restarted.".into(),
            ));
            stop_session(&shared2);
            let mut left = backoff.wait_after(started.elapsed().as_secs()) * 10;
            while left > 0 && !shared2.stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                left -= 1;
            }
            if shared2.stopped.load(Ordering::Relaxed) {
                return;
            }
        }
    });
    first
}

fn etw_loop(
    shared: Arc<Shared>,
    name: Vec<u16>,
    first: Option<Result<(), u32>>,
    backoff: &mut crate::core::policy::RestartBackoff,
) {
    // Some(Ok): a session is live, consume it. Some(Err):
    // nothing is live; wait the backoff, then start one.
    // None: the supervisor already waited after a panic,
    // so start at once. `ran` is how long the last
    // consumer ran, which sizes the wait.
    let mut pending = first;
    let mut ran = 0u64;
    loop {
        match pending.take() {
            Some(Ok(())) => {
                let started = std::time::Instant::now();
                let rc = consume(&name);
                ran = started.elapsed().as_secs();
                // The consumer ends when the session stops;
                // anything else means measurement died while
                // Airo kept running. Stop the session too:
                // left running with nobody draining it, it
                // would keep taking kernel buffers and
                // discarding every one, and the loss watch
                // would grow its pool feeding a corpse.
                // Then restart instead of staying dead.
                match crate::core::loss::consumer_step(shared.stopped.load(Ordering::Relaxed), rc) {
                    crate::core::loss::ConsumerStep::Exit => return,
                    crate::core::loss::ConsumerStep::Restart => {
                        shared.set_error(Some(describe(rc)));
                        stop_session(&shared);
                        pending = Some(Err(rc));
                    }
                }
            }
            other => {
                if other.is_some() {
                    // Sleep the backoff in short slices so
                    // quitting never waits on a restart.
                    let mut left = backoff.wait_after(ran) * 10;
                    while left > 0 && !shared.stopped.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                        left -= 1;
                    }
                }
                if shared.stopped.load(Ordering::Relaxed) {
                    return;
                }
                match start_session(&shared, &name) {
                    Ok(()) => {
                        // A stop that landed while the
                        // session was starting must not
                        // leave it running unconsumed.
                        if shared.stopped.load(Ordering::Relaxed) {
                            stop_session(&shared);
                            return;
                        }
                        // Live again: only now does the
                        // error come down.
                        shared.set_error(None);
                        pending = Some(Ok(()));
                    }
                    Err(rc) => {
                        shared.set_error(Some(describe(rc)));
                        ran = 0;
                        pending = Some(Err(rc));
                    }
                }
            }
        }
    }
}

pub fn stop(shared: &Shared) {
    shared.stopped.store(true, Ordering::Relaxed);
    stop_session(shared);
}
