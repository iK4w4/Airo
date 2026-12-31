//! Per-app connection names from DNS Client ETW events: the
//! name an app actually asked for, keyed (app, address).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Diagnostics::Etw::*;

use super::lock;

// Microsoft-Windows-DNS-Client
const DNS_GUID: windows_sys::core::GUID = windows_sys::core::GUID {
    data1: 0x1c95126e,
    data2: 0x7eea,
    data3: 0x49a9,
    data4: [0xa3, 0xfe, 0xa3, 0x78, 0xb0, 0x3d, 0xdb, 0x4d],
};
const QUERY_COMPLETED: u16 = 3008;
const TTL: Duration = Duration::from_secs(24 * 3600);

pub struct Names {
    /// (lowercase exe path, ip) -> (domain, learned at)
    map: Mutex<HashMap<(String, String), (String, Instant)>>,
    /// ip -> (domain, learned at), from any app: the fallback
    /// when this app's own lookup was not seen (cached answers,
    /// lookups made before Airo started, shared resolvers).
    any: Mutex<HashMap<String, (String, Instant)>>,
    /// Live session handle with its generation (see
    /// core::loss::Reading::generation), kept together so a
    /// reading never pairs a new session with the old
    /// session's generation.
    session: Mutex<Option<(CONTROLTRACE_HANDLE, u64)>>,
    next_generation: std::sync::atomic::AtomicU64,
    stopped: std::sync::atomic::AtomicBool,
    /// The consumer is draining events right now.
    running: std::sync::atomic::AtomicBool,
    /// Why names are off, when they are: the step that failed
    /// and its Windows code. Diagnostics report this instead
    /// of claiming "running" over bare addresses.
    failure: Mutex<Option<(&'static str, u32)>>,
    /// pid -> (path, create time, checked at). A DNS event used
    /// to open the process twice and query its path on every
    /// single lookup; the same pid asks again and again.
    paths: Mutex<HashMap<u32, (String, u64, Instant)>>,
}

static SHARED: OnceLock<Arc<Names>> = OnceLock::new();

impl Names {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            map: Mutex::new(HashMap::new()),
            any: Mutex::new(HashMap::new()),
            session: Mutex::new(None),
            next_generation: std::sync::atomic::AtomicU64::new(0),
            stopped: std::sync::atomic::AtomicBool::new(false),
            running: std::sync::atomic::AtomicBool::new(false),
            failure: Mutex::new(None),
            paths: Mutex::new(HashMap::new()),
        })
    }

    /// The name this app asked for at this address; failing
    /// that, the name any app most recently asked for there.
    pub fn lookup(&self, path: &str, ip: &str) -> Option<String> {
        let fresh = |(d, t): &(String, Instant)| {
            if t.elapsed() < TTL {
                Some(d.clone())
            } else {
                None
            }
        };
        let own = lock(&self.map)
            .get(&(path.to_lowercase(), ip.to_string()))
            .and_then(fresh);
        own.or_else(|| lock(&self.any).get(ip).and_then(fresh))
    }

    /// Cumulative (events, real-time buffers) this session
    /// dropped; None when there is no session or the query
    /// fails, so a failed read is never mistaken for a
    /// clean one. Dropped lookups are names that never
    /// arrive, leaving bare addresses behind.
    fn dropped(&self) -> Option<(u32, u32)> {
        self.reading().map(|r| (r.events_lost, r.buffers_lost))
    }

    /// Cumulative loss counters plus pool allocated/free
    /// buffers for this session; None when there is no
    /// session or the query fails, so a failed read is
    /// never mistaken for a clean one.
    pub fn reading(&self) -> Option<crate::core::loss::Reading> {
        let s = lock(&self.session);
        let (handle, generation) = (*s)?;
        let mut props = PropsBuf::new();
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

    /// Raise the session's buffer-pool ceiling after loss,
    /// the same live update the traffic session uses:
    /// MaximumBuffers is updatable while running, and
    /// buffers are only allocated as they fill. False when
    /// there is no session or the update is refused.
    pub fn grow_pool(&self, max_buffers: u32) -> bool {
        let s = lock(&self.session);
        let Some((handle, _)) = *s else { return false };
        let mut props = PropsBuf::for_update(max_buffers);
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

    /// The diagnostics line for this session's real state.
    pub fn status(&self) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        crate::core::diag::names_line(
            self.running.load(Relaxed),
            self.stopped.load(Relaxed),
            *lock(&self.failure),
            self.dropped(),
        )
    }

    fn fail(&self, step: &'static str, code: u32) {
        *lock(&self.failure) = Some((step, code));
    }
}

/// This process's session name. The fixed name "AiroNames"
/// meant a second tool (or a second Airo) using it got its
/// session stopped out from under it on our start:
/// ALREADY_EXISTS was answered by stopping whatever held
/// the name. A per-process name can only collide with our
/// own earlier session, which is the one case stopping is
/// right.
fn session_name() -> String {
    format!("AiroNames-{}", std::process::id())
}

#[repr(align(8))]
struct PropsBuf([u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);

impl PropsBuf {
    fn new() -> Self {
        let struct_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
        let mut buf = PropsBuf([0u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);
        let name: Vec<u16> = session_name()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let p = buf.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*p).Wnode.BufferSize = buf.0.len() as u32;
            (*p).Wnode.ClientContext = 1;
            (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*p).BufferSize = 64;
            (*p).MinimumBuffers = 2;
            (*p).MaximumBuffers = crate::core::loss::NAMES_START_BUFFERS;
            (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
            (*p).FlushTimer = 1;
            (*p).LoggerNameOffset = struct_size as u32;
            let dst = buf.0.as_mut_ptr().add(struct_size) as *mut u16;
            for (i, ch) in name.iter().enumerate() {
                std::ptr::write_unaligned(dst.add(i), *ch);
            }
        }
        buf
    }
    /// Minimal properties for EVENT_TRACE_CONTROL_UPDATE:
    /// MaximumBuffers is the change; FlushTimer 0 means
    /// "leave it", but LogFileMode must name real-time
    /// mode or the update turns delivery off.
    fn for_update(max_buffers: u32) -> Self {
        let mut buf = PropsBuf::new();
        unsafe {
            let p = buf.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*p).BufferSize = 0;
            (*p).MinimumBuffers = 0;
            (*p).MaximumBuffers = max_buffers;
            (*p).LogFileMode = crate::core::loss::UPDATE_LOG_FILE_MODE;
            (*p).FlushTimer = 0;
        }
        buf
    }
    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }
}

/// One manifest property as a string, read through TDH.
unsafe fn prop(rec: *const EVENT_RECORD, name: &str) -> Option<String> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let desc = PROPERTY_DATA_DESCRIPTOR {
        PropertyName: wide.as_ptr() as u64,
        ArrayIndex: u32::MAX,
        Reserved: 0,
    };
    unsafe {
        let mut size = 0u32;
        if TdhGetPropertySize(rec, 0, std::ptr::null_mut(), 1, &desc, &mut size) != 0
            || size == 0
            || size > 8192
        {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if TdhGetProperty(
            rec,
            0,
            std::ptr::null_mut(),
            1,
            &desc,
            size,
            buf.as_mut_ptr(),
        ) != 0
        {
            return None;
        }
        let units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&u| u != 0)
            .collect();
        let s = String::from_utf16_lossy(&units);
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

// SAFETY: valid EVENT_RECORD for the call; guarded reads.
// A panic must never unwind through this FFI boundary
// into ProcessTrace, so the body runs under
// catch_unwind: one bad event costs its name, not the
// consumer.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        on_event_inner(record)
    }));
}

unsafe fn on_event_inner(record: *mut EVENT_RECORD) {
    unsafe {
        let rec = &*record;
        if rec.EventHeader.EventDescriptor.Id != QUERY_COMPLETED {
            return;
        }
        let shared = match SHARED.get() {
            Some(s) => s,
            None => return,
        };
        let name = match prop(record, "QueryName") {
            Some(n) => n.trim_end_matches('.').to_lowercase(),
            None => return,
        };
        let results = match prop(record, "QueryResults") {
            Some(r) => r,
            None => return,
        };
        let pid = rec.EventHeader.ProcessId;
        let path = match cached_path(shared, pid) {
            Some(p) => p,
            None => return,
        };
        let now = Instant::now();
        let ips: Vec<String> = results
            .split(';')
            .filter_map(crate::core::fmt::dns_answer_ip)
            .collect();
        if ips.is_empty() {
            return;
        }
        {
            let mut m = lock(&shared.map);
            for ip in &ips {
                m.insert((path.clone(), ip.clone()), (name.clone(), now));
            }
            if m.len() > 8192 {
                m.retain(|_, (_, t)| t.elapsed() < TTL);
                if m.len() > 8192 {
                    m.clear();
                }
            }
        }
        let mut a = lock(&shared.any);
        for ip in ips {
            a.insert(ip, (name.clone(), now));
        }
        if a.len() > 8192 {
            a.retain(|_, (_, t)| t.elapsed() < TTL);
            if a.len() > 8192 {
                a.clear();
            }
        }
    }
}

/// The image path for a pid, cached for a few seconds and
/// re-verified against the process create time so a recycled pid
/// is never attributed to the old app.
fn cached_path(shared: &Names, pid: u32) -> Option<String> {
    if let Some((p, created, _at)) = lock(&shared.paths).get(&pid).cloned() {
        // Verify on every hit: a pid recycled inside a blind
        // trust window would attribute host names to the dead
        // app. The create-time check is one open; the path
        // query it saves is the expensive half.
        if super::proc::create_time(pid) == Some(created) {
            lock(&shared.paths).insert(pid, (p.clone(), created, Instant::now()));
            return Some(p);
        }
    }
    // Create time and path from ONE handle: reading them
    // through two opens pairs the dead app's create time
    // with the recycled pid's new path, so this lookup's
    // host names land on the wrong app (and the cache then
    // holds that mismatched pair). The shared identity read
    // also grows its path buffer, where the old fixed
    // 1024-char query dropped long-path apps entirely.
    let id = super::proc::identity_of(pid)?;
    let mut m = lock(&shared.paths);
    if m.len() > 2048 {
        m.retain(|_, (_, _, at)| at.elapsed() < Duration::from_secs(30));
        if m.len() > 2048 {
            m.clear();
        }
    }
    m.insert(pid, (id.path.clone(), id.created, Instant::now()));
    Some(id.path)
}

/// Start one names session: trace session plus provider.
/// Err carries the step and code diagnostics report. The
/// session handle is published only once the provider is
/// live, so readings never query a half-started session.
fn start_session(shared: &Names) -> Result<(), (&'static str, u32)> {
    let name: Vec<u16> = session_name()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut props = PropsBuf::new();
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    let mut rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
    if rc == 183 {
        let mut sp = PropsBuf::new();
        unsafe {
            ControlTraceW(
                CONTROLTRACE_HANDLE { Value: 0 },
                name.as_ptr(),
                sp.ptr(),
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
    }
    if rc != 0 {
        return Err(("session start", rc));
    }
    let rc2 = unsafe {
        EnableTraceEx2(
            handle,
            &DNS_GUID,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            5,
            u64::MAX,
            0,
            0,
            std::ptr::null(),
        )
    };
    if rc2 != 0 {
        let mut sp = PropsBuf::new();
        unsafe { ControlTraceW(handle, std::ptr::null(), sp.ptr(), EVENT_TRACE_CONTROL_STOP) };
        return Err(("provider enable", rc2));
    }
    let generation = shared
        .next_generation
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    *lock(&shared.session) = Some((handle, generation));
    Ok(())
}

/// Stop the live session, if any, without marking names
/// stopped: the consumer thread uses this between a death
/// and its restart, where `stopped` must stay false or the
/// restart would read as Airo's own shutdown. (Same shape
/// as the traffic session in sys::etw.)
fn stop_session(shared: &Names) {
    if let Some((handle, _)) = lock(&shared.session).take() {
        let mut props = PropsBuf::new();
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
fn consume(shared: &Names) -> u32 {
    let name: Vec<u16> = session_name()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
    logfile.LoggerName = name.as_ptr() as *mut u16;
    logfile.Anonymous1 = EVENT_TRACE_LOGFILEW_0 {
        ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
    };
    logfile.Anonymous2 = EVENT_TRACE_LOGFILEW_1 {
        EventRecordCallback: Some(on_event),
    };
    // OpenTrace can refuse a session that has only just
    // started; the traffic session retries the open a few
    // times before giving up, and this one used to stop
    // the whole session and restart it after the backoff
    // for the same transient refusal. Retry in place,
    // unless Airo is stopping.
    let mut trace = unsafe { OpenTraceW(&mut logfile) };
    let mut code = if trace.Value == u64::MAX {
        unsafe { windows_sys::Win32::Foundation::GetLastError() }
    } else {
        0
    };
    for _ in 0..4 {
        if trace.Value != u64::MAX || shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        trace = unsafe { OpenTraceW(&mut logfile) };
        if trace.Value == u64::MAX {
            code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        }
    }
    if trace.Value == u64::MAX {
        // Same rule as the traffic session: no consumer,
        // no lingering session. The caller stops it.
        shared.fail("consumer open", code);
        return code;
    }
    shared
        .running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // Live again: only now does an earlier failure come down.
    *lock(&shared.failure) = None;
    let rc = unsafe { ProcessTrace(&trace, 1, std::ptr::null(), std::ptr::null()) };
    shared
        .running
        .store(false, std::sync::atomic::Ordering::Relaxed);
    unsafe { CloseTrace(trace) };
    rc
}

/// Start the names session and its consumer thread. The
/// thread owns the session for the rest of the run,
/// restarting it after the shared backoff whenever the
/// consumer ends unasked or a start fails — the same
/// recovery the traffic session already gets. This used to
/// be one-shot: a consumer that died (or a start that
/// failed) left bare addresses until Airo relaunched. Only
/// Airo's own stop ends the thread.
pub fn start(shared: Arc<Names>) {
    // Orphaned names sessions from a crashed earlier Airo,
    // same sweep as the traffic session.
    super::etw::sweep_orphan_sessions("AiroNames-");
    let _ = SHARED.set(shared.clone());
    std::thread::spawn(move || {
        // Supervised, like the traffic session: a panic
        // anywhere in the loop used to kill this thread
        // outright, leaving bare addresses (or a session
        // running undrained) until relaunch. Catch, stop
        // the session, restart. The backoff lives here,
        // across incarnations: rebuilt inside each loop
        // with a flat 2 s supervisor wait, a loop that
        // panicked at once restarted every 2 s forever.
        // One shared backoff sizes both waits, from how
        // long the incarnation actually ran.
        let mut backoff = crate::core::policy::RestartBackoff::new();
        loop {
            let shared2 = shared.clone();
            let started = Instant::now();
            let backoff_ref = &mut backoff;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                dns_loop(shared2, backoff_ref)
            }));
            if shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            shared.fail("consumer", 0);
            shared
                .running
                .store(false, std::sync::atomic::Ordering::Relaxed);
            stop_session(&shared);
            let mut left = backoff.wait_after(started.elapsed().as_secs()) * 10;
            while left > 0 && !shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                left -= 1;
            }
            if shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
        }
    });
}

fn dns_loop(shared: Arc<Names>, backoff: &mut crate::core::policy::RestartBackoff) {
    // Ok: a session is live, consume it. Err: nothing is
    // live; wait, then start one. `ran` is how long the
    // last consumer ran, which sizes the wait.
    let mut pending = start_session(&shared);
    if let Err((step, code)) = pending {
        shared.fail(step, code);
    }
    if pending.is_ok() && shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
        stop_session(&shared);
        return;
    }
    let mut ran = 0u64;
    loop {
        match pending {
            Ok(()) => {
                let started = Instant::now();
                let rc = consume(&shared);
                ran = started.elapsed().as_secs();
                // The consumer ends when the session stops;
                // anything else means names died while Airo
                // kept running. Stop the session too (left
                // running undrained it takes kernel buffers
                // and discards every one), then restart
                // instead of staying dead.
                match crate::core::loss::consumer_step(
                    shared.stopped.load(std::sync::atomic::Ordering::Relaxed),
                    rc,
                ) {
                    crate::core::loss::ConsumerStep::Exit => return,
                    crate::core::loss::ConsumerStep::Restart => {
                        if lock(&shared.failure).is_none() {
                            shared.fail("consumer", rc);
                        }
                        stop_session(&shared);
                        pending = Err(("consumer", rc));
                    }
                }
            }
            Err(_) => {
                // Sleep the backoff in short slices so
                // quitting never waits on a restart.
                let mut left = backoff.wait_after(ran) * 10;
                while left > 0 && !shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    left -= 1;
                }
                if shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                match start_session(&shared) {
                    Ok(()) => {
                        // A stop that landed while the
                        // session was starting must not
                        // leave it running unconsumed.
                        if shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                            stop_session(&shared);
                            return;
                        }
                        pending = Ok(());
                    }
                    Err((step, code)) => {
                        shared.fail(step, code);
                        ran = 0;
                        pending = Err((step, code));
                    }
                }
            }
        }
    }
}

pub fn stop(shared: &Names) {
    shared
        .stopped
        .store(true, std::sync::atomic::Ordering::Relaxed);
    stop_session(shared);
}
