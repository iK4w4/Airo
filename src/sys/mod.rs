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

/// A zeroed byte buffer that is 8-byte aligned, for Win32 calls
/// that hand back structs (MIB rows, IP_ADAPTER_ADDRESSES). A
/// plain Vec<u8> is only 1-byte aligned by its type, so casting
/// its pointer to a struct pointer is undefined behaviour even
/// when the allocator happens to align it.
pub struct AlignedBuf {
    words: Vec<u64>,
    len: usize,
}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        Self { words: vec![0u64; len.div_ceil(8)], len }
    }
    pub fn resize(&mut self, len: usize) {
        self.words = vec![0u64; len.div_ceil(8)];
        self.len = len;
    }
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.words.as_mut_ptr() as *mut u8
    }
    pub fn as_ptr(&self) -> *const u8 {
        self.words.as_ptr() as *const u8
    }
    pub fn len(&self) -> usize {
        self.len
    }
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(z: &[u16]) -> String {
    let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    String::from_utf16_lossy(&z[..end])
}