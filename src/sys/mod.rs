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
pub mod updater;
pub mod wfp;
pub mod winhttp;

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use crate::core::config::OnDisk;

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
        Self {
            words: vec![0u64; len.div_ceil(8)],
            len,
        }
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
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(z: &[u16]) -> String {
    let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    String::from_utf16_lossy(&z[..end])
}

/// What sits at `path`, read without following a link there:
/// symlink_metadata plus the reparse attribute, so junctions
/// count as links too, and a hard-linked file (more than one
/// name) counts as a link as well: appending to it or reading
/// it as state would write through, or disclose, the file
/// its other name points at. Shared by every reader and
/// writer beside the exe so none of them follows a planted
/// link with Airo's rights.
pub fn on_disk(path: &Path) -> OnDisk {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OnDisk::Missing,
        Err(_) => OnDisk::Other,
        Ok(m) => {
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if m.file_type().is_symlink() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                OnDisk::Link
            } else if m.is_file() {
                if hard_link_count(path) > 1 {
                    OnDisk::Link
                } else {
                    OnDisk::PlainFile
                }
            } else if m.is_dir() {
                OnDisk::PlainDir
            } else {
                OnDisk::Other
            }
        }
    }
}

/// How many names the file at `path` has. The handle opens
/// the entry itself (reparse point included, though on_disk
/// only asks about plain files) with attribute access only,
/// so asking never reads or writes the file. An answer that
/// cannot be had reads as one name: the read or append that
/// follows then fails on its own terms (permission, lock)
/// instead of this check inventing a link.
fn hard_link_count(path: &Path) -> u32 {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::*;
    unsafe {
        let h = CreateFileW(
            wide(&path.to_string_lossy()).as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return 1;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(h, &mut info);
        CloseHandle(h);
        if ok == 0 {
            1
        } else {
            info.nNumberOfLinks
        }
    }
}
