//! Windows side: one module per job, all native APIs.
//! Nothing in here is compiled on other hosts.

pub mod dns;
pub mod driver;
pub mod engine;
pub mod etw;
pub mod icmp;
pub mod nic;
pub mod persist;
pub mod proc;
pub mod reg;
pub mod single;
pub mod tables;
pub mod tray;
pub mod tweaks;
pub mod wfp;

use std::sync::{Mutex, MutexGuard};

/// Lock helper: a poisoned lock still holds valid data for our
/// use (counters and maps), so recover instead of panicking.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(z: &[u16]) -> String {
    let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    String::from_utf16_lossy(&z[..end])
}