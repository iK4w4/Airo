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

/// A path as Windows holds it, NUL-terminated: encode_wide
/// keeps every code unit, where to_string_lossy rewrites
/// unpaired surrogates (legal in a Windows folder name) to
/// U+FFFD and the call then opens a different path, or none.
pub fn wide_os(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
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
                // Only a proven single name is a plain file.
                // A count that cannot be had is treated as a
                // link: trusting the file anyway was exactly
                // the write-through this check exists to stop,
                // and every caller already handles Link by
                // refusing or replacing the entry itself.
                match hard_link_count(path) {
                    Some(1) => OnDisk::PlainFile,
                    _ => OnDisk::Link,
                }
            } else if m.is_dir() {
                OnDisk::PlainDir
            } else {
                OnDisk::Other
            }
        }
    }
}

/// How many names the file at `path` has, or None when the
/// answer cannot be had (the open or the query failed).
/// The handle opens the entry itself (reparse point
/// included, though on_disk only asks about plain files)
/// with attribute access only, so asking never reads or
/// writes the file. None is not one name: on_disk treats
/// an unproven count as a link, fail-closed.
fn hard_link_count(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::*;
    unsafe {
        let h = CreateFileW(
            wide_os(path.as_os_str()).as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(h, &mut info);
        CloseHandle(h);
        if ok == 0 {
            None
        } else {
            Some(info.nNumberOfLinks)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn wide_os_keeps_unpaired_surrogates_exactly() {
        // A folder name Windows allows but UTF-8 cannot
        // hold: lossy conversion rewrote the surrogate and
        // the open then named a different path.
        let name = OsString::from_wide(&[0x0061, 0xD800, 0x0062]);
        assert_eq!(wide_os(&name), vec![0x0061, 0xD800, 0x0062, 0]);
    }

    #[test]
    fn unproven_link_count_is_not_one_name() {
        // The open fails for a path that is not there, and
        // that failure must not read as a plain file.
        let missing = std::env::temp_dir().join("airo-no-such-file-for-link-count");
        let _ = fs::remove_file(&missing);
        assert_eq!(hard_link_count(&missing), None);
        // A real single-name file counts one and is plain;
        // a second name makes it a link.
        let base = std::env::temp_dir().join(format!("airo-link-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let one = base.join("one.txt");
        fs::write(&one, b"x").unwrap();
        assert_eq!(hard_link_count(&one), Some(1));
        assert_eq!(on_disk(&one), OnDisk::PlainFile);
        fs::hard_link(&one, base.join("two.txt")).unwrap();
        assert_eq!(hard_link_count(&one), Some(2));
        assert_eq!(on_disk(&one), OnDisk::Link);
        let _ = fs::remove_dir_all(&base);
    }
}
