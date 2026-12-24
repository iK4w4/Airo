//! Round-trip probes with the native ICMP echo API. No admin
//! needed, no sockets of our own, one thread, round robin.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::*;

/// Public anycast reflectors, addressed by number only.
pub const REFLECTORS: [&str; 6] = [
    "1.1.1.1",
    "8.8.8.8",
    "9.9.9.9",
    "1.0.0.1",
    "8.8.4.4",
    "94.140.14.14",
];

pub struct Echo {
    handle: HANDLE,
}

// The API mis-reports timeouts below 1000 ms; always ask for a
// full second and measure the real elapsed time ourselves.
const TIMEOUT_MS: u32 = 1000;

impl Echo {
    pub fn new() -> Option<Self> {
        let h = unsafe { IcmpCreateFile() };
        if h == INVALID_HANDLE_VALUE {
            let _ = unsafe { GetLastError() };
            return None;
        }
        Some(Self { handle: h })
    }

    /// One echo; None on timeout or error.
    pub fn ping(&self, ip: &str) -> Option<f32> {
        let addr = parse_v4(ip)?;
        let payload = b"airo";
        let mut reply = [0u8; std::mem::size_of::<ICMP_ECHO_REPLY>() + 8 + 8];
        let t0 = Instant::now();
        let n = unsafe {
            IcmpSendEcho(
                self.handle,
                addr,
                payload.as_ptr() as *const _,
                payload.len() as u16,
                std::ptr::null(),
                reply.as_mut_ptr() as *mut _,
                reply.len() as u32,
                TIMEOUT_MS,
            )
        };
        let elapsed = t0.elapsed().as_secs_f32() * 1000.0;
        if n == 0 {
            return None;
        }
        let r = unsafe { &*(reply.as_ptr() as *const ICMP_ECHO_REPLY) };
        if r.Status != 0 {
            return None;
        }
        // RoundTripTime is whole milliseconds, truncated: the true
        // value lies in [rtt, rtt + 1). Our own clock is finer but
        // carries call overhead, so keep it inside that window.
        let lo = r.RoundTripTime as f32;
        Some(elapsed.clamp(lo.max(0.1), lo + 1.0))
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        unsafe { IcmpCloseHandle(self.handle) };
    }
}

pub fn parse_v4(ip: &str) -> Option<u32> {
    let mut oct = [0u8; 4];
    for (i, part) in ip.split('.').enumerate() {
        if i >= 4 {
            return None;
        }
        oct[i] = part.parse().ok()?;
    }
    Some(u32::from_le_bytes(oct)) // network order in memory
}

/// The first hop, cached for 30 s: looking it up walks every
/// adapter and the whole route table, and it rarely changes.
pub fn gateway_ip() -> Option<String> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    let mut c = super::lock(&CACHE);
    if let Some((at, v)) = c.as_ref() {
        if at.elapsed() < Duration::from_secs(30) {
            return v.clone();
        }
    }
    let v = lookup_gateway();
    *c = Some((Instant::now(), v.clone()));
    v
}

fn lookup_gateway() -> Option<String> {
    let adapters = super::tables::adapters();
    let def = super::tables::default_adapter(&adapters)?;
    // Gateway via GetAdaptersAddresses was skipped; ask the
    // route table for the next hop of the default route.
    let mut size = 0u32;
    unsafe {
        GetIpForwardTable(std::ptr::null_mut(), &mut size, 0);
        let mut buf = super::AlignedBuf::new(size as usize + 4096);
        size = buf.len() as u32;
        if GetIpForwardTable(buf.as_mut_ptr() as *mut _, &mut size, 0) != 0 {
            return None;
        }
        let n = *(buf.as_ptr() as *const u32) as usize;
        let rows = buf.as_ptr().add(4) as *const MIB_IPFORWARDROW;
        // The default route on the adapter traffic actually uses
        // wins; any default route is the fallback.
        let mut best: Option<(bool, u32, u32)> = None;
        let fit = buf.len().saturating_sub(4) / std::mem::size_of::<MIB_IPFORWARDROW>();
        for i in 0..n.min(fit) {
            let r = &*rows.add(i);
            if r.dwForwardDest == 0 && r.dwForwardMask == 0 && r.dwForwardNextHop != 0 {
                let on_def = r.dwForwardIfIndex == def.if_index;
                let metric = r.dwForwardMetric1;
                let better = match best {
                    None => true,
                    Some((d, m, _)) => (on_def && !d) || (on_def == d && metric < m),
                };
                if better {
                    best = Some((on_def, metric, r.dwForwardNextHop));
                }
            }
        }
        let (_, _, hop) = best?;
        let b = hop.to_le_bytes();
        Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]))
    }
}

pub const PROBE_INTERVAL: Duration = Duration::from_millis(400);
