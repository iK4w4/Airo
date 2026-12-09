//! Per-app traffic from a private real-time ETW session on the
//! kernel network provider. The callback only adds counters;
//! all interpretation happens on the sampler thread.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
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
    session: Mutex<Option<CONTROLTRACE_HANDLE>>,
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

    /// Events ETW dropped: real-time loss is silent otherwise.
    pub fn events_lost(&self) -> u32 {
        let s = lock(&self.session);
        if let Some(handle) = *s {
            let mut props = PropsBuf::new("Airo");
            let rc = unsafe {
                ControlTraceW(handle, std::ptr::null(), props.ptr(), EVENT_TRACE_CONTROL_QUERY)
            };
            if rc == 0 {
                let p = unsafe { &*props.ptr() };
                return p.EventsLost.saturating_add(p.RealTimeBuffersLost);
            }
        }
        0
    }
}

fn logger_name() -> Vec<u16> {
    "Airo\0".encode_utf16().collect()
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
            (*props).MaximumBuffers = 64;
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

    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

// SAFETY: ETW guarantees a valid EVENT_RECORD for the call;
// every payload read is length-guarded; no panics allowed here.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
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
        let data = std::slice::from_raw_parts(rec.UserData as *const u8, rec.UserDataLength as usize);
        let payload_pid = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as u64;
        let pid = if payload_pid != 0 { payload_pid } else { rec.EventHeader.ProcessId };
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
            let (local, remote) = if is_send { (saddr, daddr) } else { (daddr, saddr) };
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
            let (local, remote) = if is_send { (saddr, daddr) } else { (daddr, saddr) };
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

/// Start the session and its consumer thread.
pub fn start(shared: Arc<Shared>) -> Result<(), u32> {
    let _ = SHARED.set(shared.clone());
    let name = logger_name();
    let mut props = PropsBuf::new("Airo");
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    let mut rc = unsafe { StartTraceW(&mut handle, name.as_ptr(), props.ptr()) };
    if rc == ERROR_ALREADY_EXISTS {
        let mut stop_props = PropsBuf::new("Airo");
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
        let mut stop_props = PropsBuf::new("Airo");
        unsafe { ControlTraceW(handle, std::ptr::null(), stop_props.ptr(), EVENT_TRACE_CONTROL_STOP) };
        return Err(rc2);
    }
    *lock(&shared.session) = Some(handle);
    if shared.stopped.load(Ordering::Relaxed) {
        stop(&shared);
        return Ok(());
    }
    let shared2 = shared.clone();
    std::thread::spawn(move || {
        let shared = shared2;
        let mut trace = PROCESSTRACE_HANDLE { Value: u64::MAX };
        for _ in 0..5 {
            let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
            logfile.LoggerName = name.as_ptr() as *mut u16;
            logfile.Anonymous1 = EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
            };
            logfile.Anonymous2 = EVENT_TRACE_LOGFILEW_1 { EventRecordCallback: Some(on_event) };
            trace = unsafe { OpenTraceW(&mut logfile) };
            if trace.Value != u64::MAX {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        if trace.Value == u64::MAX {
            let rc = unsafe { GetLastError() };
            shared.set_error(Some(describe(rc)));
            // No consumer is coming: stop the session instead
            // of leaving it running with nobody draining it
            // for the rest of the run.
            stop(&shared);
            return;
        }
        let rc = unsafe { ProcessTrace(&trace, 1, std::ptr::null(), std::ptr::null()) };
        unsafe { CloseTrace(trace) };
        // The consumer ends when the session stops; anything else
        // means measurement died while Airo kept running.
        if !shared.stopped.load(Ordering::Relaxed) {
            shared.set_error(Some(describe(rc)));
        }
    });
    Ok(())
}

pub fn stop(shared: &Shared) {
    shared.stopped.store(true, Ordering::Relaxed);
    if let Some(handle) = lock(&shared.session).take() {
        let mut props = PropsBuf::new("Airo");
        unsafe { ControlTraceW(handle, std::ptr::null(), props.ptr(), EVENT_TRACE_CONTROL_STOP) };
    }
}