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
    session: Mutex<Option<CONTROLTRACE_HANDLE>>,
    stopped: std::sync::atomic::AtomicBool,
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
            stopped: std::sync::atomic::AtomicBool::new(false),
            paths: Mutex::new(HashMap::new()),
        })
    }

    /// The name this app asked for at this address; failing
    /// that, the name any app most recently asked for there.
    pub fn lookup(&self, path: &str, ip: &str) -> Option<String> {
        let fresh = |(d, t): &(String, Instant)| if t.elapsed() < TTL { Some(d.clone()) } else { None };
        let own = lock(&self.map).get(&(path.to_lowercase(), ip.to_string())).and_then(fresh);
        own.or_else(|| lock(&self.any).get(ip).and_then(fresh))
    }
}

#[repr(align(8))]
struct PropsBuf([u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);

impl PropsBuf {
    fn new() -> Self {
        let struct_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
        let mut buf = PropsBuf([0u8; std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128]);
        let name: Vec<u16> = "AiroNames\0".encode_utf16().collect();
        unsafe {
            let p = buf.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
            (*p).Wnode.BufferSize = buf.0.len() as u32;
            (*p).Wnode.ClientContext = 1;
            (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*p).BufferSize = 64;
            (*p).MinimumBuffers = 2;
            (*p).MaximumBuffers = 16;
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
        if TdhGetProperty(rec, 0, std::ptr::null_mut(), 1, &desc, size, buf.as_mut_ptr()) != 0 {
            return None;
        }
        let units: Vec<u16> = buf
            .as_chunks::<2>().0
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

// SAFETY: valid EVENT_RECORD for the call; guarded reads; no panics.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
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
        let ips: Vec<String> = results.split(';').filter_map(crate::core::fmt::dns_answer_ip).collect();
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
    let created = super::proc::create_time(pid)?;
    let path = query_path_lower(pid)?;
    let mut m = lock(&shared.paths);
    if m.len() > 2048 {
        m.retain(|_, (_, _, at)| at.elapsed() < Duration::from_secs(30));
        if m.len() > 2048 {
            m.clear();
        }
    }
    m.insert(pid, (path.clone(), created, Instant::now()));
    Some(path)
}

fn query_path_lower(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::*;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n as usize]).to_lowercase())
    }
}

pub fn start(shared: Arc<Names>) {
    let _ = SHARED.set(shared.clone());
    std::thread::spawn(move || {
        let name: Vec<u16> = "AiroNames\0".encode_utf16().collect();
        let mut props = PropsBuf::new();
        let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
        let mut rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
        if rc == 183 {
            let mut sp = PropsBuf::new();
            unsafe {
                ControlTraceW(CONTROLTRACE_HANDLE { Value: 0 }, name.as_ptr(), sp.ptr(), EVENT_TRACE_CONTROL_STOP);
            }
            rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
        }
        if rc != 0 {
            return; // names off; connections keep bare addresses
        }
        let rc2 = unsafe {
            EnableTraceEx2(handle, &DNS_GUID, EVENT_CONTROL_CODE_ENABLE_PROVIDER, 5, u64::MAX, 0, 0, std::ptr::null())
        };
        if rc2 != 0 {
            let mut sp = PropsBuf::new();
            unsafe { ControlTraceW(handle, std::ptr::null(), sp.ptr(), EVENT_TRACE_CONTROL_STOP) };
            return;
        }
        *lock(&shared.session) = Some(handle);
        if shared.stopped.load(std::sync::atomic::Ordering::Relaxed) {
            stop(&shared);
            return;
        }
        let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
        logfile.LoggerName = name.as_ptr() as *mut u16;
        logfile.Anonymous1 = EVENT_TRACE_LOGFILEW_0 {
            ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
        };
        logfile.Anonymous2 = EVENT_TRACE_LOGFILEW_1 { EventRecordCallback: Some(on_event) };
        let trace = unsafe { OpenTraceW(&mut logfile) };
        if trace.Value == u64::MAX {
            // Same rule as the traffic session: no consumer,
            // no lingering session.
            stop(&shared);
            return;
        }
        unsafe { ProcessTrace(&trace, 1, std::ptr::null(), std::ptr::null()) };
        unsafe { CloseTrace(trace) };
    });
}

pub fn stop(shared: &Names) {
    shared.stopped.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(handle) = lock(&shared.session).take() {
        let mut props = PropsBuf::new();
        unsafe { ControlTraceW(handle, std::ptr::null(), props.ptr(), EVENT_TRACE_CONTROL_STOP) };
    }
}