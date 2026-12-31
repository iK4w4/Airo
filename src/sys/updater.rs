//! Auto-update shell: network, staging, swap, rollback.
//! Decisions live in `core::update`; this module only
//! executes them. The only requests ever made are the public
//! release JSON and, on the user's Install click, the release
//! asset. Settings, usage, tweaks, logs and the engine folder
//! are never touched: an update replaces only the exe, with
//! the previous exe kept beside it until the new copy proves
//! it can start.
//!
//! Swap shape, for crash recovery: the verified download is
//! copied beside the exe as `Airo-new.exe` (synced and
//! re-verified), the journal is written `prepared`, then
//! advanced to `swapping`, then the two renames happen
//! back to back (running exe -> `Airo.exe.old`, then
//! `Airo-new.exe` -> `Airo.exe`), then the journal is marked
//! `landed`. The only gap with no exe at the exe path is
//! between those two renames; a crash there leaves the
//! journal, the marker, the .old copy and the runnable
//! Airo-new.exe, and any Airo copy launched from the folder
//! (Airo-new.exe itself included) recovers from the journal
//! before anything else runs.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::core::config::OnDisk;
use crate::core::update::{
    canonical_version, checksum_preflight, effective_attempts, install_guard_kind, is_new_exe_name,
    is_pe_exe, launch_action, lock_heartbeat_continues, lock_token_pid, lock_token_time,
    offer_fresh, parse_attempt_marker, parse_new_exe_marker, parse_release_list_json_kind,
    parse_waiting_offer, recovery_action, salvage_attempt_blocked, salvage_blocked_version,
    sanitize_retry_after, serialize_attempt_marker, serialize_new_exe_marker,
    serialize_waiting_offer, stale_break_allowed, swap_phase, update_lock_stale,
    verify_download_parts, versions_equal, AttemptMarker, Journal, LaunchAction, LockTouch,
    NewExeMarker, RecoveryAction, Release, WaitingOffer, MAX_EXE_BYTES, MAX_UPDATE_ATTEMPTS,
    MIN_EXE_BYTES, RELEASES_LIST_API, STAGED_MAX_AGE_SECS, UPDATED_ARG,
};

use super::persist::write_atomic;
use super::winhttp::{fetch_allowed, FetchError};
use super::{on_disk, persist};

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Downloading { done: u64, total: u64 },
    Verifying,
    Staged,
}

#[derive(Clone, Debug)]
pub struct Staged {
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
    pub size: u64,
    /// When the download finished verifying. Past
    /// STAGED_MAX_AGE_SECS it is discarded, never installed.
    pub staged_at: Instant,
}

impl Staged {
    pub fn expired(&self) -> bool {
        self.staged_at.elapsed() > Duration::from_secs(STAGED_MAX_AGE_SECS)
    }
}

/// A download/install failure, and whether offering Install
/// again could change anything. No-asset, no-checksum and
/// read-only-folder failures are not retryable identically.
#[derive(Clone, Debug)]
pub struct UpdateFailure {
    pub message: String,
    pub retryable: bool,
}

impl UpdateFailure {
    fn retryable(message: String) -> Self {
        Self {
            message,
            retryable: true,
        }
    }
    fn final_(message: String) -> Self {
        Self {
            message,
            retryable: false,
        }
    }
}

impl From<String> for UpdateFailure {
    fn from(message: String) -> Self {
        Self::retryable(message)
    }
}

pub enum LaunchGate {
    Run,
    RolledBack(PathBuf),
}

fn exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

fn beside(exe: &Path, name: &str) -> PathBuf {
    exe.parent()
        .map(|d| d.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Existence that sees a dangling symlink: `Path::exists`
/// follows the link and calls it missing, which once made
/// rename targets look free when they were not.
fn lexists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Flush a directory entry change (rename/create) toward
/// disk: Windows allows FlushFileBuffers on a directory
/// handle opened with backup semantics. A filesystem that
/// cannot flush a directory at all (invalid handle /
/// function / not supported, as on FAT) reports Ok — nothing
/// more can be done there, and failing every update on such
/// a folder would be worse. Every other failure is returned:
/// silently swallowing it once let journal renames report
/// durable when a power cut could still revert them.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let unsupported = |e: &std::io::Error| matches!(e.raw_os_error(), Some(1 | 6 | 50));
    // FlushFileBuffers needs a write handle; the old
    // read-only open failed with access denied every time,
    // which the swallowed error hid completely.
    match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
    {
        Ok(f) => match f.sync_all() {
            Ok(()) => Ok(()),
            Err(e) if unsupported(&e) => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) if unsupported(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

fn sync_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(dir) => sync_dir(dir),
        None => Ok(()),
    }
}

/// Sync after a change that has already landed and cannot be
/// un-landed by reporting failure (a rename, a delete): the
/// failure is logged beside the exe, never silently dropped.
fn sync_parent_logged(path: &Path, what: &str) {
    if let Err(e) = sync_parent(path) {
        log_update(
            path,
            &format!("update {what} could not be flushed to disk: {e}"),
        );
    }
}

/// Open a state file beside the exe by handle and prove from
/// that handle — not from a path check a swap can race —
/// that it is one plain file: no reparse point (symlink,
/// junction), no directory, exactly one name (no hard link).
/// The returned file is the checked file, whatever the path
/// names a moment later.
fn open_plain_file(path: &Path) -> std::io::Result<std::fs::File> {
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::*;
    open_plain_file_access(
        path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

fn open_plain_file_access(path: &Path, access: u32, share: u32) -> std::io::Result<std::fs::File> {
    open_plain_file_access_links(path, access, share, 1)
}

/// As open_plain_file_access, but allowing up to `max_links`
/// names: quarantine has just hard-linked the corrupt file
/// to its `.corrupt` name, so the source it must recheck and
/// delete by handle legitimately has two.
fn open_plain_file_access_links(
    path: &Path,
    access: u32,
    share: u32,
    max_links: u32,
) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::*;
    let wide = super::wide_os(path.as_os_str());
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    if ok == 0
        || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks == 0
        || info.nNumberOfLinks > max_links
    {
        unsafe { CloseHandle(handle) };
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "state file is a link, not a plain file",
        ));
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle as _) })
}

/// Read a whole state file, never more than `limit` bytes:
/// one byte past the limit is InvalidData, not a truncated
/// read. The link proof rides the open handle (see
/// open_plain_file), so a plain file swapped for a link
/// between a path check and the open is never read through.
fn read_state_file(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    open_plain_file(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file is larger than Airo will read",
        ))
    } else {
        Ok(buf)
    }
}

/// First bytes of a state file, for salvaging a blocked
/// version out of one too large or corrupt to read whole.
/// Same handle proof as a full read.
fn read_state_head(path: &Path, limit: u64) -> Option<String> {
    let mut buf = Vec::new();
    open_plain_file(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// One line in airo.log beside the exe, same shape and
/// rotation as the store's log. Update failures that used to
/// vanish (a journal write, an attempt count) land here.
fn log_update(exe: &Path, msg: &str) {
    let path = beside(exe, "airo.log");
    persist::append_log_line(&path, msg);
}

// --- Journal IO (beside the exe, like every Airo file) ---

fn journal_path(exe: &Path) -> PathBuf {
    beside(exe, "airo-update.txt")
}

enum JournalRead {
    Missing,
    Ok(Journal),
    /// Parse-corrupt: quarantined by the reader.
    Corrupt,
    /// Transient read failure (sharing, permission, a link):
    /// never quarantined, never acted on.
    Transient,
}

fn read_journal_state(exe: &Path) -> JournalRead {
    let path = journal_path(exe);
    let bytes = match read_state_file(&path, 64 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalRead::Missing,
        // Oversize is corrupt, not transient: a journal past
        // the cap will never become readable, and treating it
        // as transient stranded every update decision forever.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            if on_disk(&path) == OnDisk::PlainFile {
                // The blocked line sits near the top; salvage
                // it before the file moves aside, or a
                // rolled-back version is offered again.
                if let Some(version) =
                    read_state_head(&path, 8192).and_then(|t| salvage_blocked_version(&t))
                {
                    salvage_blocked(exe, &version);
                }
                quarantine(&path, None, 64 * 1024);
                log_update(exe, "update journal was oversize; quarantined");
            }
            return JournalRead::Corrupt;
        }
        Err(_) => return JournalRead::Transient,
    };
    match std::str::from_utf8(&bytes).ok().and_then(Journal::parse) {
        Some(j) => JournalRead::Ok(j),
        None => {
            if let Some(version) = std::str::from_utf8(&bytes)
                .ok()
                .and_then(salvage_blocked_version)
            {
                salvage_blocked(exe, &version);
            }
            // Only parse-corrupt plain files are quarantined,
            // stepping over blocked names (a dangling symlink
            // or directory at .corrupt must not strand it).
            if on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path, Some(&bytes), 64 * 1024);
            }
            JournalRead::Corrupt
        }
    }
}

fn read_journal_at(exe: &Path) -> Option<Journal> {
    match read_journal_state(exe) {
        JournalRead::Ok(j) => Some(j),
        _ => None,
    }
}

/// Keep a salvaged blocked version in the fallback marker
/// before its journal is quarantined away. An existing
/// blocked marker wins (one block record; never trade one
/// blocked version for another silently — the loss is
/// logged). A plain attempt count is overwritten: with the
/// journal corrupt its pending record is gone either way,
/// and the block is the record that stops a re-offer loop.
fn salvage_blocked(exe: &Path, version: &str) {
    // A corrupt marker is restored by its reader and reads
    // as None that once; read again so a block it salvaged
    // is seen before this one overwrites it.
    match read_attempt_marker(exe).or_else(|| read_attempt_marker(exe)) {
        Some(m) if m.blocked && versions_equal(&m.version, version) => {}
        Some(m) if m.blocked => {
            log_update(
                exe,
                &format!(
                    "update blocked version {version} salvaged from a corrupt record could not be kept: {} is already recorded blocked",
                    m.version
                ),
            );
        }
        _ => {
            let marker = AttemptMarker {
                version: version.to_string(),
                attempts: 0,
                blocked: true,
            };
            match write_attempt_marker(exe, &marker) {
                Ok(()) => log_update(
                    exe,
                    &format!("update blocked version {version} salvaged from a corrupt record"),
                ),
                Err(e) => log_update(
                    exe,
                    &format!("update blocked version {version} could not be salvaged: {e}"),
                ),
            }
        }
    }
}

/// Move a corrupt state file aside, stepping over blocked
/// `.corrupt` names. The content is rechecked first: a fresh
/// valid record another copy wrote after our corrupt read is
/// never the file moved. The destination is claimed with a
/// hard link, which fails rather than replacing an existing
/// file the way a rename on Windows would, so two copies
/// quarantining at once cannot overwrite each other's (or a
/// user's) `.corrupt` file; where hard links do not exist
/// (FAT), a rename onto a name just seen free is the
/// fallback. `expected` is the corrupt bytes read, or None
/// for an oversize file, which must still be oversize.
fn quarantine(path: &Path, expected: Option<&[u8]>, limit: u64) -> bool {
    let still_corrupt = |path: &Path| match (expected, read_state_file(path, limit)) {
        (Some(want), Ok(bytes)) => bytes == want,
        (None, Err(e)) => e.kind() == std::io::ErrorKind::InvalidData,
        _ => false,
    };
    if !still_corrupt(path) {
        return false;
    }
    for n in 0..100u32 {
        let mut dest = path.as_os_str().to_os_string();
        if n == 0 {
            dest.push(".corrupt");
        } else {
            dest.push(format!(".corrupt{n}"));
        }
        let dest = PathBuf::from(dest);
        match std::fs::hard_link(path, &dest) {
            Ok(()) => {
                // Recheck and delete through one handle: the
                // source now has two names (ours is the
                // `.corrupt` link), and a path recheck followed
                // by remove_file could delete a fresh valid
                // record swapped in between the two steps.
                // Delete-by-handle removes exactly the file
                // whose bytes were just compared; the link
                // keeps the corrupt copy.
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::Foundation::GENERIC_READ;
                use windows_sys::Win32::Storage::FileSystem::*;
                let removed = open_plain_file_access_links(
                    path,
                    GENERIC_READ | DELETE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    2,
                )
                .ok()
                .is_some_and(|mut file| {
                    let unchanged = match expected {
                        Some(want) => {
                            let mut buf = Vec::new();
                            std::io::Read::by_ref(&mut file)
                                .take(limit.saturating_add(1))
                                .read_to_end(&mut buf)
                                .is_ok_and(|_| buf == want)
                        }
                        None => file
                            .metadata()
                            .is_ok_and(|m| m.is_file() && m.len() > limit),
                    };
                    if !unchanged {
                        return false;
                    }
                    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
                    let ok = unsafe {
                        SetFileInformationByHandle(
                            file.as_raw_handle() as _,
                            FileDispositionInfo,
                            &info as *const _ as *const core::ffi::c_void,
                            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                        )
                    };
                    drop(file);
                    ok != 0
                });
                if removed {
                    sync_parent_logged(path, "quarantine");
                    return true;
                }
                let _ = std::fs::remove_file(&dest);
                return false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // No hard links here. Rename only onto a name
                // seen free, and only while the content is
                // still the corrupt record. The destination
                // carries pid+counter so Windows' replacing
                // rename cannot overwrite a `.corrupt` file
                // created in the gap after the free check.
                static COUNTER: AtomicU64 = AtomicU64::new(0);
                let mut unique = dest.as_os_str().to_os_string();
                unique.push(format!(
                    ".{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                let dest = PathBuf::from(unique);
                if !lexists(&dest) && still_corrupt(path) && std::fs::rename(path, &dest).is_ok() {
                    sync_parent_logged(path, "quarantine");
                    return true;
                }
                if lexists(&dest) {
                    continue;
                }
                return false;
            }
        }
    }
    false
}

fn write_journal_at(exe: &Path, journal: &Journal) -> Result<(), String> {
    let path = journal_path(exe);
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = beside(
        exe,
        &format!(
            "airo-update.txt.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    write_atomic(&tmp, &path, journal.serialize().as_bytes())
        .map_err(|e| format!("could not write the update record: {e}"))?;
    // The rename landed; a folder that will not flush means
    // a power cut can still revert it, so the write does not
    // count as recorded and the caller's retry decides.
    sync_parent(&path).map_err(|e| format!("could not flush the update record to disk: {e}"))
}

/// Journal write with retries: an antivirus scan holding the
/// fresh file for a moment must not lose an attempt count or
/// a blocked version. The caller logs a final failure.
fn write_journal_retry(exe: &Path, journal: &Journal) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..3 {
        match write_journal_at(exe, journal) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(last)
}

fn clear_journal_at(exe: &Path) -> bool {
    let path = journal_path(exe);
    let gone = std::fs::remove_file(&path).is_ok() || !lexists(&path);
    // Gone counts only once the deletion is flushed: an
    // unflushed delete can resurrect a pending journal after
    // a power cut and recount a healthy copy. Already gone
    // still syncs, so a retry can finish the flush.
    gone && sync_parent(&path).is_ok()
}

/// Version rolled back from, if the journal (or the fallback
/// attempt marker) remembers one for this exe. It is never
/// offered again.
pub fn blocked_version() -> String {
    let Some(exe) = exe_path() else {
        return String::new();
    };
    blocked_version_at(&exe)
}

fn blocked_version_at(exe: &Path) -> String {
    if let Some(j) = read_journal_at(exe) {
        if j.applies_to(&exe.to_string_lossy()) && !j.blocked_version.is_empty() {
            return j.blocked_version;
        }
    }
    match read_attempt_marker(exe) {
        Some(m) if m.blocked => m.version,
        _ => String::new(),
    }
}

// --- Attempt marker IO (fallback attempt/blocked record) ---

fn attempt_marker_path(exe: &Path) -> PathBuf {
    beside(exe, "airo-update.attempts")
}

fn read_attempt_marker(exe: &Path) -> Option<AttemptMarker> {
    let path = attempt_marker_path(exe);
    let bytes = match read_state_file(&path, 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log_update(exe, &format!("update attempt marker unreadable: {e}"));
            if e.kind() == std::io::ErrorKind::InvalidData && on_disk(&path) == OnDisk::PlainFile {
                let salvaged =
                    read_state_head(&path, 8192).and_then(|t| salvage_attempt_blocked(&t));
                quarantine(&path, None, 1024);
                restore_salvaged_marker(exe, salvaged);
            }
            return None;
        }
    };
    match std::str::from_utf8(&bytes)
        .ok()
        .and_then(parse_attempt_marker)
    {
        Some(m) => Some(m),
        None => {
            if on_disk(&path) == OnDisk::PlainFile {
                let salvaged = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(salvage_attempt_blocked);
                quarantine(&path, Some(&bytes), 1024);
                log_update(exe, "update attempt marker was corrupt; quarantined");
                restore_salvaged_marker(exe, salvaged);
            }
            None
        }
    }
}

/// A blocked version salvaged from a corrupt attempt marker
/// goes back as a fresh, parseable marker: quarantining the
/// corrupt file without this lost the only block record.
fn restore_salvaged_marker(exe: &Path, salvaged: Option<String>) {
    let Some(version) = salvaged else {
        return;
    };
    let marker = AttemptMarker {
        version: version.clone(),
        attempts: 0,
        blocked: true,
    };
    match write_attempt_marker(exe, &marker) {
        Ok(()) => log_update(
            exe,
            &format!("update blocked version {version} salvaged from a corrupt marker"),
        ),
        Err(e) => log_update(
            exe,
            &format!("update blocked version {version} could not be salvaged: {e}"),
        ),
    }
}

fn write_attempt_marker(exe: &Path, marker: &AttemptMarker) -> Result<(), String> {
    let path = attempt_marker_path(exe);
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = beside(
        exe,
        &format!(
            "airo-update.attempts.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    write_atomic(&tmp, &path, serialize_attempt_marker(marker).as_bytes())
        .map_err(|e| format!("could not write the update attempt marker: {e}"))?;
    sync_parent(&path)
        .map_err(|e| format!("could not flush the update attempt marker to disk: {e}"))
}

fn clear_attempt_marker(exe: &Path) -> bool {
    let path = attempt_marker_path(exe);
    let gone = std::fs::remove_file(&path).is_ok() || !lexists(&path);
    gone && sync_parent(&path).is_ok()
}

/// Clear the attempt marker only when the journal now carries
/// everything it held: a blocked version the journal does not
/// name stays in the marker, or it would be offered again.
fn clear_attempt_marker_if_carried(exe: &Path, journal_blocked: &str) {
    match read_attempt_marker(exe) {
        Some(m) if m.blocked && !versions_equal(&m.version, journal_blocked) => {}
        _ => {
            clear_attempt_marker(exe);
        }
    }
}

// --- Pre-staged exe ownership marker IO ---

fn new_marker_path(exe: &Path) -> PathBuf {
    beside(exe, "airo-update.new.marker")
}

fn read_new_marker(exe: &Path) -> Option<NewExeMarker> {
    let path = new_marker_path(exe);
    let bytes = read_state_file(&path, 1024).ok()?;
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(parse_new_exe_marker)
}

fn write_new_marker(exe: &Path, marker: &NewExeMarker) -> Result<(), String> {
    let path = new_marker_path(exe);
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = beside(
        exe,
        &format!(
            "airo-update.new.marker.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    write_atomic(&tmp, &path, serialize_new_exe_marker(marker).as_bytes())
        .map_err(|e| format!("could not write the update ownership marker: {e}"))?;
    sync_parent(&path)
        .map_err(|e| format!("could not flush the update ownership marker to disk: {e}"))
}

fn clear_new_marker(exe: &Path) {
    let path = new_marker_path(exe);
    if std::fs::remove_file(&path).is_ok() {
        sync_parent_logged(&path, "ownership marker removal");
    }
}

/// The pre-staged copy is proven ours: the ownership marker
/// names a hash and size the file beside the exe matches.
fn new_exe_proven_ours(exe: &Path) -> bool {
    match read_new_marker(exe) {
        Some(m) => file_matches(&new_exe_path(exe), &m.sha256, m.size),
        None => false,
    }
}

// --- Persisted waiting offer IO ---

fn offer_path(exe: &Path) -> PathBuf {
    beside(exe, "airo-update.offer")
}

/// Save the waiting offer so the banner returns next launch
/// without a network check. Failure is logged, never fatal:
/// this run's banner works either way.
pub fn save_waiting_offer(release: &Release, checked_at: u64, manual: bool) {
    let Some(exe) = exe_path() else {
        return;
    };
    let offer = WaitingOffer {
        release: release.clone(),
        checked_at,
        manual,
    };
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = beside(
        &exe,
        &format!(
            "airo-update.offer.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let path = offer_path(&exe);
    match write_atomic(&tmp, &path, serialize_waiting_offer(&offer).as_bytes()) {
        Ok(()) => sync_parent_logged(&path, "saved offer"),
        Err(e) => log_update(
            &exe,
            &format!("could not save the waiting update offer: {e}"),
        ),
    }
}

/// The saved waiting offer, when it is still inside its
/// throttle window. A stale or corrupt offer is cleared, so
/// it cannot banner forever or strand the next check.
pub fn load_waiting_offer() -> Option<WaitingOffer> {
    let exe = exe_path()?;
    let path = offer_path(&exe);
    let bytes = match read_state_file(&path, 256 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log_update(&exe, &format!("saved update offer unreadable: {e}"));
            if e.kind() == std::io::ErrorKind::InvalidData && on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path, None, 256 * 1024);
            }
            return None;
        }
    };
    let offer = std::str::from_utf8(&bytes)
        .ok()
        .and_then(parse_waiting_offer);
    match offer {
        Some(offer) if offer_fresh(offer.checked_at, unix_now_secs()) => Some(offer),
        Some(_) => {
            clear_waiting_offer();
            None
        }
        None => {
            if on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path, Some(&bytes), 256 * 1024);
                log_update(&exe, "saved update offer was corrupt; quarantined");
            }
            None
        }
    }
}

pub fn clear_waiting_offer() {
    let Some(exe) = exe_path() else {
        return;
    };
    let path = offer_path(&exe);
    if std::fs::remove_file(&path).is_ok() {
        sync_parent_logged(&path, "saved offer removal");
    }
}

// --- Exe-side paths ---

fn old_exe_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".old");
    PathBuf::from(s)
}

fn old_marker_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".old.marker");
    PathBuf::from(s)
}

/// The pre-staged new exe beside the exe: runnable, so it is
/// also the recovery copy a user can launch by hand.
fn new_exe_path(exe: &Path) -> PathBuf {
    beside(exe, "Airo-new.exe")
}

fn marker_is_ours(exe: &Path) -> bool {
    match read_state_file(&old_marker_path(exe), 1024) {
        Ok(bytes) => String::from_utf8(bytes)
            .is_ok_and(|t| t.trim_start_matches('\u{feff}').trim() == "airo update"),
        Err(_) => false,
    }
}

fn write_old_marker(exe: &Path) -> Result<(), String> {
    let path = old_marker_path(exe);
    match on_disk(&path) {
        OnDisk::Link => {
            std::fs::remove_file(&path)
                .map_err(|e| format!("could not replace marker link: {e}"))?;
        }
        OnDisk::PlainFile | OnDisk::Missing => {}
        _ => return Err("the update marker path is not a file".into()),
    }
    let tmp = beside(
        exe,
        &format!("airo-update.marker.tmp-{}", std::process::id()),
    );
    write_atomic(&tmp, &path, b"airo update")
        .map_err(|e| format!("could not write the update marker: {e}"))?;
    sync_parent(&path).map_err(|e| format!("could not flush the update marker to disk: {e}"))
}

// --- Update lock: one installer / one attempt counter ---
// Fail-closed for install. The lock carries an ownership
// token: Drop deletes it only while the token is still ours,
// so a stale-break by another copy can never make our Drop
// delete their fresh lock. A heartbeat thread refreshes the
// lock file's mtime while it is held, so the 180-second
// stale-break can only ever take a crashed holder's lock,
// never a live install that is merely slow (an antivirus
// scan of the fresh exe can hold a rename for minutes).

struct UpdateLock {
    path: PathBuf,
    token: String,
    stop_heartbeat: std::sync::Arc<AtomicBool>,
    /// Proven loss (another holder's token in the lock
    /// file): the heartbeat sets this and stops. Holders
    /// check it before mutating the swap — proceeding on a
    /// lost lock let two copies move the exe at once.
    lost: std::sync::Arc<AtomicBool>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
}

impl UpdateLock {
    fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        self.stop_heartbeat.store(true, Ordering::Relaxed);
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
        // Delete by handle, only the file whose token we read
        // from that same handle: a check-then-remove by path
        // deleted a fresh holder's lock when ours was
        // stale-broken and recreated between the two steps.
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::GENERIC_READ;
        use windows_sys::Win32::Storage::FileSystem::*;
        let Ok(mut file) = open_plain_file_access(
            &self.path,
            GENERIC_READ | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        ) else {
            return;
        };
        if lock_token_of(&mut file).as_deref() != Some(self.token.as_str()) {
            return;
        }
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as _,
                FileDispositionInfo,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        drop(file);
        if ok != 0 {
            sync_parent_logged(&self.path, "lock removal");
        }
    }
}

/// Token read from an open lock handle, rewound first.
fn lock_token_of(file: &mut std::fs::File) -> Option<String> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0)).ok()?;
    let mut buf = Vec::new();
    file.take(1024).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok().map(|t| t.trim().to_string())
}

/// Refresh the lock's mtime, only while the token in it is
/// still ours. The token is read from the same handle that
/// then rewrites it, opened denying write/delete sharing:
/// the old read-then-open shape truncated and re-tokened a
/// fresh holder's lock when ours was stale-broken and
/// recreated between the read and the open. Writing through
/// a handle whose path was since replaced refreshes only
/// the replaced file, never the lock now at the path.
/// Only a proven other token is Lost; every other failure
/// (sharing refusal, transient write/sync error, the file
/// momentarily missing) is Transient and the heartbeat
/// retries — dying on one transient failure let the
/// stale-break take this live holder's lock minutes later.
fn touch_lock(path: &Path, token: &str) -> LockTouch {
    use std::io::Seek;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::*;
    let Ok(mut file) = open_plain_file_access(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ)
    else {
        return LockTouch::Transient;
    };
    match lock_token_of(&mut file) {
        Some(found) if found == token => {}
        Some(_) => return LockTouch::Lost,
        None => return LockTouch::Transient,
    }
    if file.seek(std::io::SeekFrom::Start(0)).is_ok()
        && file.write_all(token.as_bytes()).is_ok()
        && file.set_len(token.len() as u64).is_ok()
        && file.sync_all().is_ok()
    {
        LockTouch::Refreshed
    } else {
        LockTouch::Transient
    }
}

/// Break a judged-stale lock through an open handle to it:
/// the handle's own token and mtime are re-judged
/// (stale_break_allowed), and only that file is deleted,
/// by handle. The old rename-aside/verify/put-back shape
/// opened an absence window at the lock path: a fresh lock
/// created there in the gap left the renamed-aside fresh
/// lock stranded at the aside name, its holder still
/// believing it held the lock while another holder ran.
/// Delete-by-handle has no absence window and no put-back:
/// a fresh lock at the path fails the token re-judge and
/// is never touched. False means not broken (not stale
/// anymore, not the judged file, or a sharing refusal —
/// the holder's heartbeat handle denies delete sharing
/// for the moment it writes); the caller backs off.
fn break_stale_lock(path: &Path, judged: &(Option<u64>, String)) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::*;
    let Ok(mut file) = open_plain_file_access(
        path,
        GENERIC_READ | DELETE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    ) else {
        return false;
    };
    let token = lock_token_of(&mut file);
    let mtime = file
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    if !stale_break_allowed(
        &judged.1,
        token.as_deref(),
        unix_now_secs(),
        mtime,
        lock_holder_dead(&judged.1),
    ) {
        return false;
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            FileDispositionInfo,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    drop(file);
    if ok != 0 {
        sync_parent_logged(path, "stale lock removal");
    }
    ok != 0
}

/// A lock file's identity for stale-breaking: modification
/// time (unix seconds) and token, read together so the file
/// renamed aside can be proven the file that was judged.
fn lock_snapshot(path: &Path) -> Option<(Option<u64>, String)> {
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let token = read_state_file(path, 1024)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|t| t.trim().to_string())?;
    Some((mtime, token))
}

/// Is the lock token's holder process dead? The token
/// records the holder pid and the second it was minted. A
/// pid that no longer exists is dead; a pid whose process
/// was created plainly after the token was minted is a
/// reused pid and the real holder is just as dead. Anything
/// unreadable (access denied, no creation time) counts as
/// alive: breaking a live holder's lock is the one error
/// this must never make, and the stale window still covers
/// it. Our own pid is alive by definition — another thread
/// of this copy holds it.
fn lock_holder_dead(token: &str) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let Some(pid) = lock_token_pid(token) else {
        return false;
    };
    if pid == std::process::id() {
        return false;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            // No such process: dead. Access denied: a live
            // process we may not inspect. Anything else is
            // not proof either way.
            return GetLastError() == ERROR_INVALID_PARAMETER;
        }
        let mut exit_code: u32 = 0;
        let still_active = 259u32; // STILL_ACTIVE
        if GetExitCodeProcess(process, &mut exit_code) != 0 && exit_code != still_active {
            CloseHandle(process);
            return true;
        }
        // Pid reuse: the process at this pid started after
        // the lock was minted, so it is not the holder. The
        // slack covers the holder minting the token in the
        // same second it started and clock granularity.
        if let Some(minted) = lock_token_time(token) {
            let mut created: FILETIME = std::mem::zeroed();
            let mut exited: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) != 0 {
                let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
                // FILETIME ticks (100 ns) since 1601; unix
                // epoch sits 11,644,473,600 seconds later.
                let created_unix = ticks / 10_000_000;
                if created_unix > minted.saturating_add(11_644_473_600).saturating_add(5) {
                    CloseHandle(process);
                    return true;
                }
            }
        }
        CloseHandle(process);
        false
    }
}

fn acquire_lock(exe: &Path) -> Option<UpdateLock> {
    let path = beside(exe, "airo-update.lock");
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let token = format!(
        "{}-{}-{}",
        std::process::id(),
        unix_now_secs(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    for _ in 0..3 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                // The token is the lock: an empty lock file
                // (write refused, disk full) is broken as
                // stale within seconds and its heartbeat can
                // never refresh it, so reporting acquisition
                // here handed the swap to a holder another
                // copy could legitimately take over.
                if write!(file, "{token}")
                    .and_then(|()| file.sync_all())
                    .is_err()
                {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                drop(file);
                sync_parent_logged(&path, "lock creation");
                let stop_heartbeat = std::sync::Arc::new(AtomicBool::new(false));
                let lost = std::sync::Arc::new(AtomicBool::new(false));
                let heartbeat = {
                    let stop = stop_heartbeat.clone();
                    let lost = lost.clone();
                    let path = path.clone();
                    let token = token.clone();
                    std::thread::spawn(move || {
                        // Refresh well inside the stale window,
                        // sleeping in slices so Drop joins fast.
                        // A transient failure retries in a
                        // second, not at the next 30-second
                        // mark and never by dying: only proven
                        // loss (another holder's token) stops
                        // the heartbeat.
                        let mut waited_ms = 0u64;
                        let mut due_ms = 30_000u64;
                        while !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                            waited_ms += 100;
                            if waited_ms >= due_ms {
                                waited_ms = 0;
                                let touch = touch_lock(&path, &token);
                                if !lock_heartbeat_continues(touch) {
                                    lost.store(true, Ordering::Relaxed);
                                    return;
                                }
                                due_ms = if touch == LockTouch::Transient {
                                    1_000
                                } else {
                                    30_000
                                };
                            }
                        }
                    })
                };
                return Some(UpdateLock {
                    path,
                    token,
                    stop_heartbeat,
                    lost,
                    heartbeat: Some(heartbeat),
                });
            }
            Err(_) => {
                // Stale lock from a crashed holder: break it
                // only when it is a plain file and either
                // plainly old (a live holder's heartbeat keeps
                // it fresh; a future stamp is judged by the
                // token's own time, see update_lock_stale) or
                // its recorded holder pid is dead — a killed
                // installer must not strand updates and
                // recovery behind its lock for the whole stale
                // window. Broken by handle, re-judged on that
                // handle (break_stale_lock): exactly one
                // breaker deletes the judged file, the rest
                // see a fresh lock or no lock and back off or
                // create their own.
                let judged = lock_snapshot(&path);
                let stale = on_disk(&path) == OnDisk::PlainFile
                    && judged.as_ref().is_some_and(|(mtime, token)| {
                        lock_holder_dead(token) || update_lock_stale(unix_now_secs(), *mtime, token)
                    });
                if !stale {
                    return None;
                }
                let judged = judged?;
                if !break_stale_lock(&path, &judged) {
                    return None;
                }
                continue;
            }
        }
    }
    None
}

/// Lock with a few retries for the launch gate: a holder in
/// the middle of a short count/confirm/rollback releases
/// within moments, and giving up at once used to skip the
/// attempt count entirely.
fn acquire_lock_retry(exe: &Path) -> Option<UpdateLock> {
    for attempt in 0..4 {
        if let Some(lock) = acquire_lock(exe) {
            return Some(lock);
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    None
}

// --- Network ---

fn github_headers() -> Vec<(String, String)> {
    vec![
        ("Accept".into(), "application/vnd.github+json".into()),
        ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
    ]
}

fn status_error(status: u16, retry_after: Option<&str>) -> String {
    match status {
        404 => "no GitHub release found yet".into(),
        403 | 429 => match sanitize_retry_after(retry_after) {
            Some(secs) => format!(
                "GitHub is rate-limiting update checks (HTTP {status}); try again in about {secs} seconds"
            ),
            None => format!(
                "GitHub is rate-limiting update checks (HTTP {status}); try again later"
            ),
        },
        _ => format!("GitHub answered HTTP {status}"),
    }
}

/// Fetch the release this copy may be offered, from the list
/// for every copy: `latest` names only the most recently
/// published stable release, so a hotfix published after a
/// higher release would hide that release from a stable copy
/// (and it never names a prerelease). The list parser picks
/// the highest version this copy may take, filtering
/// prereleases out for a stable copy.
/// Latest-release check; for a manual check (`manual` true) a
/// rolled-back version is offered again, so the user can
/// retry it deliberately instead of being locked out by
/// burned attempts. Automatic checks pass false.
pub fn check_latest_kind(
    cancel: &AtomicBool,
    blocked_version: &str,
    dismissed_version: &str,
    manual: bool,
) -> Result<Release, String> {
    let current = current_version();
    let mut body: Vec<u8> = Vec::new();
    let outcome = fetch_allowed(
        RELEASES_LIST_API,
        &github_headers(),
        &|| cancel.load(Ordering::Relaxed),
        Instant::now() + Duration::from_secs(180),
        &mut |chunk| {
            if body.len() + chunk.len() > 2 * 1024 * 1024 {
                return Err("release data larger than allowed".into());
            }
            body.extend_from_slice(chunk);
            Ok(())
        },
    )
    .map_err(|e| match e {
        FetchError::Stopped => "cancelled".to_string(),
        FetchError::Failed(m) => m,
    })?;
    if outcome.status != 200 {
        return Err(status_error(outcome.status, outcome.retry_after.as_deref()));
    }
    let text = String::from_utf8(body).map_err(|_| "release data is not text".to_string())?;
    parse_release_list_json_kind(&text, current, blocked_version, dismissed_version, manual)
}

// --- Download + stage ---

fn staging_dir(exe: &Path) -> Result<PathBuf, String> {
    Ok(exe
        .parent()
        .ok_or("this program has no folder to update in")?
        .join("Airo-update"))
}

/// Prove the exe folder is writable before any download, and
/// sweep staged exes a crashed attempt left behind. A planted
/// link at the folder path is removed, never written through.
fn prepare_staging_dir(dir: &Path) -> Result<(), UpdateFailure> {
    match on_disk(dir) {
        OnDisk::Link => {
            std::fs::remove_file(dir).map_err(|e| {
                UpdateFailure::final_(format!("could not clear the update folder link: {e}"))
            })?;
        }
        OnDisk::PlainDir | OnDisk::Missing => {}
        _ => {
            return Err(UpdateFailure::final_(format!(
                "{} exists and is not a folder; move it away, then check for updates again. The current Airo was not replaced",
                dir.display()
            )));
        }
    }
    let unwritable = |e: std::io::Error| {
        UpdateFailure::final_(format!(
            "the folder Airo is in cannot be written to ({e}). Move Airo.exe to a folder you can write to, then check for updates again. The current Airo was not replaced"
        ))
    };
    std::fs::create_dir_all(dir).map_err(unwritable)?;
    sweep_staging_dir(dir);
    // The sweep removes the folder itself when it empties, so
    // recreate it before probing (and before the download
    // writes into it): probing the swept-away folder failed
    // every install on a fresh folder.
    std::fs::create_dir_all(dir).map_err(unwritable)?;
    let probe = dir.join(format!(".write-probe-{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.sync_all());
    let _ = std::fs::remove_file(&probe);
    written.map_err(unwritable)
}

/// Remove staged downloads a crashed or quit attempt left in
/// the staging folder, and the folder itself when it empties.
/// Anything else in there is left exactly as found.
fn sweep_staging_dir(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.starts_with("Airo-new-") && name.ends_with(".exe"))
                || name.starts_with(".write-probe-")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// Is this file name one of our own beside-exe scratch names
/// (an atomic-write temp, a write probe, a broken stale lock,
/// a copy-fallback temp)? The pid/counter suffix must be
/// digits and dashes, so a user's file that merely starts
/// like ours is never swept.
fn is_own_temp_name(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "airo-update.txt.tmp-",
        "airo-update.attempts.tmp-",
        "airo-update.new.marker.tmp-",
        "airo-update.offer.tmp-",
        "airo-update.marker.tmp-",
        "airo-update.lock.stale-",
        "Airo-new.exe.tmp-",
        "Airo.exe.tmp-",
        ".airo-write-probe-",
    ];
    PREFIXES.iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix.bytes().next().is_some_and(|b| b.is_ascii_digit())
                && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
    })
}

/// Sweep scratch files a crash orphaned beside the exe: the
/// atomic-write temps and probes are created fresh each time,
/// so one left behind is never reused, only litter. Plain
/// files only — a link at a scratch name is left alone.
fn sweep_beside_temps(exe: &Path) {
    let Some(dir) = exe.parent() else {
        return;
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_own_temp_name(&name) && entry.file_type().is_ok_and(|t| t.is_file()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Startup sweep of update leftovers, run only by the copy
/// that holds the single-instance lock (an extra launch must
/// never delete the running copy's download). Recovery of an
/// interrupted swap runs before this; a pre-staged Airo-new
/// is swept only when the journal or the ownership marker
/// proves it is ours and no swap is in flight. An unproven
/// file at that name is never deleted.
pub fn sweep_leftovers() {
    let Some(exe) = exe_path() else {
        return;
    };
    sweep_beside_temps(&exe);
    // A swap that crashed after moving the previous
    // rollback copy aside: put it back (or drop it when the
    // swap landed).
    reconcile_old_backup(&exe);
    if let Ok(dir) = staging_dir(&exe) {
        match on_disk(&dir) {
            OnDisk::PlainDir => sweep_staging_dir(&dir),
            OnDisk::Link => {
                let _ = std::fs::remove_file(&dir);
            }
            _ => {}
        }
    }
    let journal = read_journal_at(&exe).filter(|j| j.applies_to(&exe.to_string_lossy()));
    let swapping = journal
        .as_ref()
        .is_some_and(|j| j.swap == swap_phase::SWAPPING);
    let new = new_exe_path(&exe);
    // Never sweep the copy that is running (launched by hand
    // as Airo-new.exe).
    if !swapping && !paths_match(&new, &exe) {
        let journal_proves = journal.as_ref().is_some_and(|j| {
            !j.staged_path.is_empty()
                && paths_match(&PathBuf::from(&j.staged_path), &new)
                && file_matches(&new, &j.staged_sha256, j.staged_size)
        });
        if lexists(&new) && (journal_proves || new_exe_proven_ours(&exe)) {
            if std::fs::remove_file(&new).is_ok() {
                sync_parent_logged(&new, "staged copy removal");
                clear_new_marker(&exe);
            }
        } else if !lexists(&new) {
            // Ownership marker with no file: an orphan from a
            // landed swap or a swept copy.
            clear_new_marker(&exe);
        }
    }
    // Attempt marker with nothing pending and no block to
    // remember is an orphan; a blocked marker the journal
    // does not carry yet is the only block record and stays.
    if let Some(marker) = read_attempt_marker(&exe) {
        let pending_same = journal
            .as_ref()
            .is_some_and(|j| j.pending && versions_equal(&j.to_version, &marker.version));
        let block_carried = journal
            .as_ref()
            .is_some_and(|j| versions_equal(&j.blocked_version, &marker.version));
        if !pending_same && (!marker.blocked || block_carried) {
            clear_attempt_marker(&exe);
        }
    }
}

/// Prove the exe folder itself writable and every path the
/// swap will need usable, before any download: the journal,
/// the markers, the lock, the rollback copy and the
/// pre-staged name. A refusal here is final and named, not
/// discovered after a download.
fn preflight_install_paths(
    exe: &Path,
    staged_sha256: &str,
    staged_size: u64,
) -> Result<(), UpdateFailure> {
    let dir = exe
        .parent()
        .ok_or_else(|| UpdateFailure::final_("this program has no folder to update in".into()))?;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let probe = dir.join(format!(
        ".airo-write-probe-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.sync_all());
    let _ = std::fs::remove_file(&probe);
    written.map_err(|e| {
        UpdateFailure::final_(format!(
            "the folder Airo is in cannot be written to ({e}). Move Airo.exe to a folder you can write to, then check for updates again. The current Airo was not replaced"
        ))
    })?;
    for path in [
        journal_path(exe),
        old_marker_path(exe),
        new_marker_path(exe),
        attempt_marker_path(exe),
        beside(exe, "airo-update.lock"),
    ] {
        match on_disk(&path) {
            OnDisk::Missing | OnDisk::PlainFile => {}
            _ => {
                return Err(UpdateFailure::final_(format!(
                    "{} exists and is not a file Airo can use; move it away, then check for updates again. The current Airo was not replaced",
                    path.display()
                )));
            }
        }
    }
    let old = old_exe_path(exe);
    if lexists(&old) && !marker_is_ours(exe) {
        return Err(UpdateFailure::final_(format!(
            "{} already exists and was not left by an update; move or delete it, then retry. The current Airo was not replaced",
            old.display()
        )));
    }
    let new = new_exe_path(exe);
    if lexists(&new) && !file_matches(&new, staged_sha256, staged_size) && !new_exe_proven_ours(exe)
    {
        return Err(UpdateFailure::final_(format!(
            "{} already exists and is not the verified update; move or delete it, then retry. The current Airo was not replaced",
            new.display()
        )));
    }
    Ok(())
}

fn paths_match(a: &Path, b: &Path) -> bool {
    crate::core::update::paths_equal(&a.to_string_lossy(), &b.to_string_lossy())
}

/// Stream a file capped at `size + 1` and verify it against
/// the expected hash, size and PE shape, without holding the
/// whole exe in memory. The file must be one plain file by
/// handle proof: a symlink, junction or hard link at the
/// staged name whose target matches the hash was once reused
/// as-is, and the swap rename then landed the link itself at
/// the exe path, pointing wherever its target was later
/// aimed. A link is never verified, reused or landed.
fn verify_file(path: &Path, sha256: &str, size: u64) -> Result<(), String> {
    let file = open_plain_file(path)
        .map_err(|e| format!("could not read back {}: {e}", path.display()))?;
    let mut reader = file.take(size.saturating_add(1));
    let mut hasher = crate::core::sha256::Sha256::new();
    let mut head: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("could not read back {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if head.len() < 64 * 1024 {
            let take = (64 * 1024 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let asset = crate::core::update::ReleaseAsset {
        name: "Airo.exe".into(),
        url: String::new(),
        size,
        sha256: Some(sha256.to_string()),
    };
    verify_download_parts(&head, total, &hasher.finalize_hex(), &asset)
}

fn file_matches(path: &Path, sha256: &str, size: u64) -> bool {
    !sha256.is_empty() && size > 0 && verify_file(path, sha256, size).is_ok()
}

/// The running copy is the pre-staged `Airo-new.exe`, not
/// the installed exe: a recovery launch, never a copy that
/// may install over itself or swap the folder from under
/// the real exe's journal.
fn running_as_new_exe(exe: &Path) -> bool {
    exe.file_name()
        .is_some_and(|name| is_new_exe_name(&name.to_string_lossy()))
}

const NEW_EXE_REFUSAL: &str = "Airo is running as Airo-new.exe, the staged update copy, so it cannot install an update over itself. Close this copy and open Airo.exe in the same folder, then check for updates there. Nothing was installed.";

pub fn download_and_stage(
    release: &Release,
    dismissed_version: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Staged, UpdateFailure> {
    if let Some(exe) = exe_path() {
        if running_as_new_exe(&exe) {
            return Err(UpdateFailure::final_(NEW_EXE_REFUSAL.into()));
        }
    }
    // The Install click is the manual override: a version
    // rolled back from (attempts burned by a kill, say)
    // installs when the user deliberately chose it. A
    // dismissed version stays refused.
    install_guard_kind(
        release,
        current_version(),
        &blocked_version(),
        dismissed_version,
        true,
    )
    .map_err(UpdateFailure::final_)?;
    checksum_preflight(release).map_err(UpdateFailure::final_)?;
    let asset = release
        .asset
        .as_ref()
        .ok_or_else(|| UpdateFailure::final_("this release has no Airo.exe to install".into()))?;
    let exe = exe_path()
        .ok_or_else(|| UpdateFailure::final_("could not find this program's own file".into()))?;
    // A pending journal for this exact version means it is
    // already swapped in: staging again would endanger the
    // rollback copy.
    if let Some(journal) = read_journal_at(&exe) {
        if journal.pending
            && journal.applies_to(&exe.to_string_lossy())
            && versions_equal(&journal.to_version, &release.version)
            && journal.swap == swap_phase::LANDED
        {
            return Err(UpdateFailure::final_(format!(
                "version {} is already installed; close and open Airo to use it",
                release.version
            )));
        }
    }
    // Writability and swap-path preflight before the
    // download, not after it.
    preflight_install_paths(
        &exe,
        asset.sha256.as_deref().unwrap_or_default(),
        asset.size,
    )?;
    let dir = staging_dir(&exe).map_err(UpdateFailure::final_)?;
    prepare_staging_dir(&dir)?;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let staged = dir.join(format!(
        "Airo-new-{}-{}.exe",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let total = asset.size;
    progress(Progress::Downloading { done: 0, total });
    let result = (|| -> Result<(), UpdateFailure> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| {
                UpdateFailure::final_(format!("could not write the update beside Airo: {e}"))
            })?;
        let mut done: u64 = 0;
        let outcome = fetch_allowed(
            &asset.url,
            &github_headers(),
            &|| cancel.load(Ordering::Relaxed),
            // Generous total deadline: a slow link still
            // finishes, a drip does not run forever.
            Instant::now() + Duration::from_secs(30 * 60),
            &mut |chunk| {
                done = done.saturating_add(chunk.len() as u64);
                if done > MAX_EXE_BYTES as u64 || done > total {
                    return Err("the download is larger than the release says".into());
                }
                file.write_all(chunk)
                    .map_err(|e| format!("could not write the update beside Airo: {e}"))?;
                progress(Progress::Downloading { done, total });
                Ok(())
            },
        )
        .map_err(|e| match e {
            FetchError::Stopped => UpdateFailure::retryable("cancelled".into()),
            FetchError::Failed(m) => UpdateFailure::retryable(m),
        })?;
        if outcome.status != 200 {
            return Err(UpdateFailure::retryable(status_error(
                outcome.status,
                outcome.retry_after.as_deref(),
            )));
        }
        file.sync_all().map_err(|e| {
            UpdateFailure::final_(format!("could not write the update beside Airo: {e}"))
        })?;
        drop(file);
        sync_dir(&dir).map_err(|e| {
            UpdateFailure::final_(format!("could not flush the update folder to disk: {e}"))
        })?;
        progress(Progress::Verifying);
        // Verify what is on disk, not what was in flight.
        verify_file(&staged, asset.sha256.as_deref().unwrap_or_default(), total)
            .map_err(UpdateFailure::retryable)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&staged);
        let _ = std::fs::remove_dir(&dir);
        return Err(e);
    }
    progress(Progress::Staged);
    Ok(Staged {
        path: staged,
        version: release.version.clone(),
        sha256: asset.sha256.clone().unwrap_or_default(),
        size: total,
        staged_at: Instant::now(),
    })
}

/// Discard a staged download and its folder (quit, cancel,
/// expiry, aborted close).
pub fn discard_staged(staged: &Staged) {
    let _ = std::fs::remove_file(&staged.path);
    if let Some(dir) = staged.path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

// --- Swap ---

/// Rename with a few retries: an antivirus scan of the fresh
/// exe can hold it briefly, and one sharing violation must
/// not fail the whole update. The folder flush after a
/// landed rename is logged on failure, not reported as a
/// failed rename: the rename already happened, and a caller
/// told otherwise would try to undo a swap that landed.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..4 {
        match std::fs::rename(from, to) {
            Ok(()) => {
                sync_parent_logged(to, "rename");
                return Ok(());
            }
            Err(e) => {
                last = Some(e);
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// Copy `from` to a fresh `to` (create_new), sync, and verify
/// the copy against the expected hash before it counts.
/// Every failure removes the partial copy: it was created by
/// this call, and leaving it orphaned blocked later attempts.
fn copy_verified(from: &Path, to: &Path, sha256: &str, size: u64) -> Result<(), String> {
    let mut src =
        open_plain_file(from).map_err(|e| format!("could not read {}: {e}", from.display()))?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("could not write {}: {e}", to.display()))?;
    let result = (|| -> Result<(), String> {
        // Bounded: a source grown or swapped after verify
        // must not fill the disk before the size check.
        let copied = std::io::copy(&mut std::io::Read::take(&mut src, size + 1), &mut dst)
            .map_err(|e| format!("could not copy the update into place: {e}"))?;
        if copied != size {
            return Err("the copied update is the wrong size".into());
        }
        dst.sync_all()
            .map_err(|e| format!("could not write {}: {e}", to.display()))
    })();
    drop(dst);
    if let Err(e) = result {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    sync_parent(to).map_err(|e| format!("could not flush {} to disk: {e}", to.display()))?;
    if let Err(e) = verify_file(to, sha256, size) {
        let _ = std::fs::remove_file(to);
        sync_parent_logged(to, "rejected copy removal");
        return Err(e);
    }
    Ok(())
}

/// Copy-fallback landing for the exe path itself: copy to a
/// temp beside the exe, verify it there, then rename it into
/// place. Copying straight onto the exe path left a partial
/// exe at that path on a crash mid-copy, and recovery reads
/// an exe that exists but does not match the journal as
/// "nothing interrupted" — the partial copy would run (or
/// fail to) with the verified staged copy ignored. With the
/// temp, a crash leaves the exe path missing and recovery
/// installs the staged copy as designed.
fn copy_verified_into_place(from: &Path, to: &Path, sha256: &str, size: u64) -> Result<(), String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = to
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Airo.exe".into());
    let tmp = beside(
        to,
        &format!(
            "{name}.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    copy_verified(from, &tmp, sha256, size)?;
    rename_retry(&tmp, to).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        sync_parent_logged(&tmp, "temp copy removal");
        format!("could not move the copied update into place: {e}")
    })
}

/// Pre-stage the verified download beside the exe as
/// Airo-new.exe, with the ownership marker written before the
/// copy lands so a crash at any point leaves a proven-ours
/// file the sweep can remove. An existing plain file there
/// is reused when it already matches the expected hash,
/// replaced when the marker proves an older staged copy is
/// ours, and otherwise never overwritten. A link at the
/// staged name is never reused or replaced through: the
/// hash proof refuses links, so it reads as a stranger's
/// file and is left for the user to move.
fn prestage_new_exe(exe: &Path, staged: &Staged) -> Result<PathBuf, String> {
    let new = new_exe_path(exe);
    let marker = NewExeMarker {
        version: canonical_version(&staged.version).unwrap_or_else(|| staged.version.clone()),
        sha256: staged.sha256.clone(),
        size: staged.size,
    };
    if lexists(&new) {
        if file_matches(&new, &staged.sha256, staged.size) {
            write_new_marker(exe, &marker)?;
            return Ok(new);
        }
        if new_exe_proven_ours(exe) {
            std::fs::remove_file(&new)
                .map_err(|e| format!("could not remove the previous staged update: {e}"))?;
            sync_parent_logged(&new, "previous staged copy removal");
            clear_new_marker(exe);
        } else {
            return Err(format!(
                "{} already exists and is not the verified update; move or delete it, then retry. The current Airo was not replaced",
                new.display()
            ));
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = beside(
        exe,
        &format!(
            "Airo-new.exe.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    write_new_marker(exe, &marker)?;
    if let Err(e) = copy_verified(&staged.path, &tmp, &staged.sha256, staged.size) {
        clear_new_marker(exe);
        return Err(e);
    }
    rename_retry(&tmp, &new).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        if !lexists(&new) {
            clear_new_marker(exe);
        }
        format!("could not stage the update beside Airo: {e}")
    })?;
    Ok(new)
}

/// Land the swap journal. The previous rollback copy is
/// NOT deleted here: it is the running copy's way back
/// until the new swap has actually landed, and deleting it
/// before the renames left an aborted or crashed install
/// with no rollback at all. The caller moves it to a backup
/// name (`move_old_to_backup`) after this lands, deletes
/// the backup only once the new exe is verified in place,
/// and restores it on every abort path. The marker is
/// rewritten here, before any rename, so a crash after it
/// still proves the `.old` (or its backup) is ours.
fn land_swap_journal(exe: &Path, journal: &mut Journal) -> Result<(), String> {
    journal.swap = swap_phase::PREPARED;
    write_journal_retry(exe, journal)?;
    // From here a crash is recoverable from the journal.
    journal.swap = swap_phase::SWAPPING;
    write_journal_retry(exe, journal)?;
    // A fresh attempt cycle: the old count (and a block the
    // journal now carries) must not count against this swap.
    clear_attempt_marker_if_carried(exe, &journal.blocked_version);
    write_old_marker(exe)
}

/// Backup names for the previous rollback copy while a swap
/// runs: `Airo.exe.old.prev`, stepped when taken. The
/// `.old` name itself must be free for the running exe's
/// rename, but the copy under it survives until the new
/// swap lands.
fn old_backup_candidates(exe: &Path) -> Vec<PathBuf> {
    (0..100u32)
        .map(|n| {
            let mut s = exe.as_os_str().to_os_string();
            if n == 0 {
                s.push(".old.prev");
            } else {
                s.push(format!(".old.prev{n}"));
            }
            PathBuf::from(s)
        })
        .collect()
}

/// Move the previous `.old` aside to the first free backup
/// name. None when there is no previous copy. A failure
/// leaves `.old` exactly as found and refuses the swap:
/// proceeding would mean the exe rename overwrites it.
fn move_old_to_backup(exe: &Path) -> Result<Option<PathBuf>, String> {
    let old = old_exe_path(exe);
    if !lexists(&old) {
        return Ok(None);
    }
    for candidate in old_backup_candidates(exe) {
        if !lexists(&candidate) {
            rename_retry(&old, &candidate).map_err(|e| {
                format!("could not move the previous update copy aside ({e}). The current Airo was not replaced")
            })?;
            return Ok(Some(candidate));
        }
    }
    Err(
        "every backup name for the previous update copy is taken; move Airo.exe.old.prev away, then retry. The current Airo was not replaced"
            .into(),
    )
}

/// Put a moved-aside previous copy back at `.old` (abort
/// paths): the folder returns to its pre-swap state. Only
/// into a free `.old` name — if the swap's own rename
/// already landed a copy there, that copy is the rollback
/// now and the backup is left for the landed cleanup.
fn restore_old_backup(exe: &Path, backup: Option<&Path>) {
    let Some(backup) = backup else {
        return;
    };
    let old = old_exe_path(exe);
    if lexists(backup) && !lexists(&old) {
        if let Err(e) = rename_retry(backup, &old) {
            log_update(
                exe,
                &format!(
                    "previous update copy could not be put back from {}: {e}",
                    backup.display()
                ),
            );
        }
    }
}

/// Reconcile backup copies a crashed swap left behind, run
/// by the single-instance holder (sweep) and at install
/// start under the update lock. A landed journal means the
/// swap they were kept for succeeded: they are obsolete and
/// go. Otherwise, with `.old` missing, the newest backup
/// (highest stepped name — later moves stepped higher) is
/// the previous rollback copy and goes back to `.old`.
/// Unmarked backups are never touched.
fn reconcile_old_backup(exe: &Path) {
    let existing: Vec<PathBuf> = old_backup_candidates(exe)
        .into_iter()
        .filter(|p| lexists(p))
        .collect();
    if existing.is_empty() || !marker_is_ours(exe) {
        return;
    }
    let landed = read_journal_at(exe).is_some_and(|j| {
        j.pending && j.applies_to(&exe.to_string_lossy()) && j.swap == swap_phase::LANDED
    });
    if landed {
        for backup in &existing {
            if std::fs::remove_file(backup).is_ok() {
                sync_parent_logged(backup, "previous copy backup removal");
            }
        }
        return;
    }
    if !lexists(&old_exe_path(exe)) {
        if let Some(newest) = existing.last() {
            restore_old_backup(exe, Some(newest));
        }
    }
}

/// Swap a staged, verified update in and write the pending
/// journal. Returns the exe to spawn. Called on the shutdown
/// path, after settings/usage are saved and the engine has
/// handed its packets back (tweak restore is bounded there,
/// its restore points persist on disk), so a failure here
/// leaves a whole old Airo to reopen. A transient failure
/// keeps the staged copy for a retry.
pub fn install_staged(staged: &Staged) -> Result<PathBuf, String> {
    let exe = exe_path().ok_or("could not find this program's own file")?;
    if running_as_new_exe(&exe) {
        return Err(NEW_EXE_REFUSAL.into());
    }
    let lock = acquire_lock(&exe)
        .ok_or("another Airo copy is updating right now; wait for it to finish, then retry")?;
    // A crashed earlier swap may have left the previous
    // rollback copy under a backup name; settle it before
    // judging the folder.
    reconcile_old_backup(&exe);
    // Idempotent after a landed swap: the staged file was
    // renamed into place, so a second call must never swap
    // again and destroy the rollback copy.
    if !lexists(&staged.path) {
        if let Some(journal) = read_journal_at(&exe) {
            if journal.pending
                && journal.applies_to(&exe.to_string_lossy())
                && versions_equal(&journal.to_version, &staged.version)
                && journal.swap == swap_phase::LANDED
            {
                return Ok(exe);
            }
        }
        return Err("the staged update is gone; download it again".into());
    }
    if staged.expired() {
        return Err(
            "the downloaded update waited too long and was discarded; check for updates again"
                .into(),
        );
    }
    // Re-verify the staged exe at install time: what was
    // verified at download time may have been touched since.
    verify_file(&staged.path, &staged.sha256, staged.size).map_err(|e| {
        format!("the staged update no longer verifies ({e}); nothing was installed")
    })?;
    // Refusals that change nothing come before the journal:
    // an unmarked .old is the user's own file.
    let old = old_exe_path(&exe);
    let ours = marker_is_ours(&exe);
    if lexists(&old) && !ours {
        return Err(format!(
            "{} already exists and was not left by an update; move or delete it, then retry. The current Airo was not replaced",
            old.display()
        ));
    }
    let new = prestage_new_exe(&exe, staged)?;
    // Verify the pre-staged copy immediately before the swap.
    verify_file(&new, &staged.sha256, staged.size).map_err(|e| {
        format!("the staged update no longer verifies ({e}); nothing was installed")
    })?;
    // The blocked version may live only in the fallback
    // marker; the new journal carries it from here.
    let blocked = blocked_version_at(&exe);
    let mut journal = Journal::new(
        exe.to_string_lossy().into_owned(),
        current_version().to_string(),
        canonical_version(&staged.version).unwrap_or_else(|| staged.version.clone()),
    );
    journal.blocked_version = blocked;
    journal.staged_path = new.to_string_lossy().into_owned();
    journal.staged_sha256 = staged.sha256.clone();
    journal.staged_size = staged.size;
    journal.staged_at = unix_now_secs();

    let abort = |journal: &Journal, backup: Option<&Path>, message: String| -> String {
        // Swap refused or undone: the previous rollback copy
        // goes back to `.old` first, restoring the folder to
        // its pre-swap state, and the journal must not count
        // attempts against the old exe. The staged copies are
        // kept for a retry; the startup sweep cleans them if
        // no retry comes.
        restore_old_backup(&exe, backup);
        let mut kept = journal.clone();
        kept.pending = false;
        kept.swap = swap_phase::PREPARED;
        if let Err(e) = write_journal_retry(&exe, &kept) {
            log_update(&exe, &format!("update abort journal write failed: {e}"));
        }
        message
    };

    if lock.lost() {
        return Err(
            "the update lock was lost before the swap; nothing was installed, retry".into(),
        );
    }
    if let Err(e) = land_swap_journal(&exe, &mut journal) {
        return Err(abort(&journal, None, e));
    }
    // The previous rollback copy moves aside — never deleted
    // — until the new swap has landed and verified. Every
    // abort below restores it; a crash leaves it for the
    // sweep's reconcile.
    if lock.lost() {
        return Err(abort(
            &journal,
            None,
            "the update lock was lost before the swap; install aborted".into(),
        ));
    }
    let backup = match move_old_to_backup(&exe) {
        Ok(backup) => backup,
        Err(e) => return Err(abort(&journal, None, e)),
    };
    if lock.lost() {
        return Err(abort(
            &journal,
            backup.as_deref(),
            "the update lock was lost before the swap; install aborted".into(),
        ));
    }
    if let Err(e) = rename_retry(&exe, &old) {
        if !ours {
            let _ = std::fs::remove_file(old_marker_path(&exe));
        }
        return Err(abort(
            &journal,
            backup.as_deref(),
            format!(
                "could not move the current exe aside ({e}). The current Airo was not replaced"
            ),
        ));
    }
    // The gap: no exe at the exe path until the next rename
    // lands. Everything it needs is already beside it.
    // Past the exe-aside rename, a lost lock takes the same
    // restore-original path as a failed landing: the exe
    // path is never left empty over ownership alone.
    let landed = if lock.lost() {
        Err("the update lock was lost during the swap".to_string())
    } else {
        rename_retry(&new, &exe).map_err(|e| e.to_string())
    }
    .or_else(|e| {
        if lock.lost() {
            return Err(e);
        }
        // Rename refused (sharing): copy instead, to a temp
        // beside the exe, verified there, then renamed in —
        // never straight onto the exe path.
        copy_verified_into_place(&new, &exe, &staged.sha256, staged.size)
    });
    let landed = landed.and_then(|()| {
        // Verify the exe that actually landed.
        verify_file(&exe, &staged.sha256, staged.size)
    });
    if let Err(e) = landed {
        // Remove any partial/wrong exe, put the original back.
        if lexists(&exe) && on_disk(&exe) == OnDisk::PlainFile {
            let _ = std::fs::remove_file(&exe);
        }
        return Err(match rename_retry(&old, &exe) {
            Ok(()) => {
                // The marker stays while a backup copy is
                // being put back under it; with no backup,
                // `.old` is gone and the marker goes too.
                if backup.is_none() {
                    let _ = std::fs::remove_file(old_marker_path(&exe));
                }
                abort(
                    &journal,
                    backup.as_deref(),
                    format!("could not install the new exe, original restored: {e}"),
                )
            }
            Err(restore) => format!(
                "could not install the new exe ({e}) and could not restore the original ({restore}); the previous exe is at {} and the new one at {} - open the new one to finish recovery, or rename one of them back to {}",
                old.display(),
                new.display(),
                exe.display()
            ),
        });
    }
    journal.swap = swap_phase::LANDED;
    // A failed landed-write is recoverable: the next launch
    // sees the exe matching the journal hash and marks it.
    if let Err(e) = write_journal_retry(&exe, &journal) {
        log_update(&exe, &format!("update landed journal write failed: {e}"));
    }
    log_update(
        &exe,
        &format!(
            "update {} installed over {}; awaiting healthy proof",
            journal.to_version, journal.from_version
        ),
    );
    // Only now, with the new exe landed and verified, does
    // the previous rollback copy go: `.old` is the copy just
    // replaced, and the backup is two generations back.
    if let Some(backup) = &backup {
        if std::fs::remove_file(backup).is_ok() {
            sync_parent_logged(backup, "previous copy backup removal");
        } else {
            log_update(
                &exe,
                &format!(
                    "previous update copy backup at {} could not be removed; the sweep will settle it",
                    backup.display()
                ),
            );
        }
    }
    // The download staging copy has served its purpose.
    discard_staged(staged);
    if lexists(&new) {
        // Copy-fallback path left the pre-staged copy behind.
        let _ = std::fs::remove_file(&new);
        sync_parent_logged(&new, "staged copy removal");
    }
    clear_new_marker(&exe);
    Ok(exe)
}

// --- Recovery, launch gate, confirm, rollback ---

/// Recover an interrupted swap, before elevation and before
/// the single-instance lock: if the exe path is missing
/// mid-swap, any Airo copy launched from the folder puts a
/// verified exe back. Returns the exe to relaunch when this
/// process is not it (launched as Airo-new.exe or from the
/// staging folder), or a message when nothing verified could
/// be put back. `None` means run normally.
pub enum Recovery {
    Run,
    Relaunch(PathBuf),
    Stranded(String),
}

/// Where a recovery journal may sit for a copy launched as
/// `current`, as anchor paths (only the anchor's folder is
/// used): beside this exe, and — only when this copy sits in
/// the Airo-update staging folder — one folder up, where the
/// exe being updated lives. A copy launched from any other
/// subfolder must not reach into its parent folder's update.
fn recovery_journal_anchors(current: &Path) -> Vec<PathBuf> {
    let in_staging = current
        .parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|name| name.eq_ignore_ascii_case("Airo-update"));
    if in_staging {
        if let Some(parent) = current.parent().and_then(|dir| dir.parent()) {
            return vec![parent.join("Airo.exe"), current.to_path_buf()];
        }
    }
    vec![current.to_path_buf()]
}

/// The exe a journal found beside `anchor` belongs to: the
/// journal's own recorded path, never the running copy's —
/// launched as Airo-new.exe beside a missing Airo.exe, the
/// running copy is not the target. The recorded path is
/// trusted only when its folder is the folder the journal was
/// found in, so a journal copied from elsewhere cannot aim
/// recovery at another folder's exe.
fn journal_target(anchor: &Path, journal: &Journal) -> Option<PathBuf> {
    let target = PathBuf::from(&journal.exe_path);
    let folder = anchor.parent()?;
    if target.file_name().is_none()
        || !target.parent().is_some_and(|dir| paths_match(dir, folder))
        || !journal.applies_to(&target.to_string_lossy())
    {
        return None;
    }
    Some(target)
}

pub fn recover_interrupted_swap() -> Recovery {
    let Some(current) = exe_path() else {
        return Recovery::Run;
    };
    for anchor in recovery_journal_anchors(&current) {
        if let Some(recovery) = recover_anchor(&current, &anchor) {
            return recovery;
        }
    }
    // No journal action, but this copy is the staged
    // Airo-new.exe and the installed exe beside it is
    // missing while a marked, plausible previous copy sits
    // at `.old` (journal lost, corrupt or already cleared):
    // put the previous exe back and relaunch it, instead of
    // running the staged copy as if it were installed.
    if running_as_new_exe(&current) {
        let exe = beside(&current, "Airo.exe");
        let backup_waiting = old_backup_candidates(&exe).iter().any(|b| lexists(b));
        if on_disk(&exe) != OnDisk::PlainFile
            && marker_is_ours(&exe)
            && (old_exe_plausible(&exe) || backup_waiting)
        {
            let Some(_lock) = acquire_lock_wait(&exe, Duration::from_secs(10)) else {
                return Recovery::Stranded(lock_held_message(&exe));
            };
            reconcile_old_backup(&exe);
            if on_disk(&exe) == OnDisk::PlainFile {
                return Recovery::Relaunch(exe);
            }
            if marker_is_ours(&exe) && old_exe_plausible(&exe) {
                if lexists(&exe) && on_disk(&exe) == OnDisk::Link {
                    let _ = std::fs::remove_file(&exe);
                }
                return match rename_retry(&old_exe_path(&exe), &exe) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(old_marker_path(&exe));
                        sync_parent_logged(&exe, "recovery restore");
                        log_update(
                            &exe,
                            "update recovery restored the previous exe beside Airo-new.exe",
                        );
                        Recovery::Relaunch(exe)
                    }
                    Err(e) => Recovery::Stranded(format!(
                        "Airo.exe is missing and the previous exe could not be put back ({e}). It is at {}; rename it to {} and open it.",
                        old_exe_path(&exe).display(),
                        exe.display()
                    )),
                };
            }
        }
    }
    Recovery::Run
}

/// Take the update lock, waiting bounded: recovery with the
/// exe missing must not simply run as whatever copy was
/// launched while another copy holds the lock mid-swap.
fn acquire_lock_wait(exe: &Path, timeout: Duration) -> Option<UpdateLock> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = acquire_lock(exe) {
            return Some(lock);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Stranded wording when the update lock outlasts the
/// recovery wait: name the lock and its holder, so the user
/// can close the copy holding it instead of guessing.
fn lock_held_message(exe: &Path) -> String {
    let lock = beside(exe, "airo-update.lock");
    let holder = lock_snapshot(&lock)
        .and_then(|(_, token)| lock_token_pid(&token))
        .map(|pid| format!(" (process {pid})"))
        .unwrap_or_default();
    format!(
        "Airo's update was interrupted and {} is missing, but the update lock {} is still held by another Airo copy{holder} after 10 seconds, so this copy could not put an exe back. Close every Airo copy, then open Airo-new.exe in this folder again.",
        exe.display(),
        lock.display()
    )
}

/// The failed exe a rollback renamed aside, first name only:
/// its presence beside a landed journal is the evidence a
/// rollback was interrupted between its two renames.
fn failed_exe_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".failed");
    PathBuf::from(s)
}

/// Journal, target exe and decided action for one anchor,
/// from the files as they stand right now.
fn recovery_snapshot(anchor: &Path) -> Option<(PathBuf, Journal, RecoveryAction)> {
    let journal = read_journal_at(anchor)?;
    let exe = journal_target(anchor, &journal)?;
    // Install only ever stages beside the exe; a journal
    // naming any other path is not ours to act on, or
    // recovery would move that file into Airo.exe.
    if !journal.staged_path.is_empty()
        && !paths_match(&PathBuf::from(&journal.staged_path), &new_exe_path(&exe))
    {
        return None;
    }
    let staged = new_exe_path(&exe);
    let exe_exists = on_disk(&exe) == OnDisk::PlainFile;
    let action = recovery_action(
        Some(&journal),
        exe_exists,
        exe_exists && file_matches(&exe, &journal.staged_sha256, journal.staged_size),
        file_matches(&staged, &journal.staged_sha256, journal.staged_size),
        marker_is_ours(&exe) && old_exe_plausible(&exe),
        on_disk(&failed_exe_path(&exe)) == OnDisk::PlainFile,
    );
    Some((exe, journal, action))
}

/// Recover at one anchor, or None to try the next anchor.
/// The action is decided, the update lock taken, and the
/// whole snapshot re-decided under the lock before anything
/// moves: acting on the unlocked decision once renamed a
/// staged copy over an exe another copy had just restored,
/// and marked journals landed that no longer said swapping.
fn recover_anchor(current: &Path, anchor: &Path) -> Option<Recovery> {
    let (exe, _, action) = recovery_snapshot(anchor)?;
    if action == RecoveryAction::None {
        return None;
    }
    // Another copy is installing or recovering: it owns the
    // folder state. With the exe present (mark-landed only)
    // running normally is right. With the exe missing,
    // running as whatever copy was launched (Airo-new.exe)
    // strands the folder with no installed exe, so wait
    // bounded for the lock, then re-decide; a lock held past
    // the bound is named, never silently run past.
    let exe_missing = on_disk(&exe) != OnDisk::PlainFile;
    let _lock = match acquire_lock(&exe) {
        Some(lock) => lock,
        None if exe_missing => match acquire_lock_wait(&exe, Duration::from_secs(10)) {
            Some(lock) => lock,
            None => return Some(Recovery::Stranded(lock_held_message(&exe))),
        },
        None => return Some(Recovery::Run),
    };
    // The previous copy may sit under a backup name (a swap
    // crashed after moving it aside); settle it before
    // re-deciding, or `.old` reads missing and recovery
    // strands a folder it could have restored.
    reconcile_old_backup(&exe);
    let relaunch_or_run = |exe: PathBuf| {
        if paths_match(current, &exe) {
            Recovery::Run
        } else {
            Recovery::Relaunch(exe)
        }
    };
    let Some((fresh_exe, journal, action)) = recovery_snapshot(anchor) else {
        // The holder finished and cleared the journal while
        // we waited: run the exe it put back, or say so.
        return Some(if on_disk(&exe) == OnDisk::PlainFile {
            relaunch_or_run(exe)
        } else {
            Recovery::Stranded(format!(
                "Airo's update was interrupted and no verified exe could be put back at {}. Download Airo.exe again into this folder; your settings beside it are untouched.",
                exe.display()
            ))
        });
    };
    if !paths_match(&fresh_exe, &exe) || action == RecoveryAction::None {
        return Some(if on_disk(&exe) == OnDisk::PlainFile {
            relaunch_or_run(exe)
        } else {
            Recovery::Run
        });
    }
    let staged = new_exe_path(&exe);
    Some(match action {
        RecoveryAction::None => Recovery::Run,
        RecoveryAction::MarkLanded => {
            let mut fresh = journal.clone();
            fresh.swap = swap_phase::LANDED;
            if let Err(e) = write_journal_retry(&exe, &fresh) {
                log_update(&exe, &format!("update recovery journal write failed: {e}"));
            }
            // The exe in place is the installed copy; a launch
            // as Airo-new.exe (copy-fallback leftover) or from
            // the staging folder must hand over to it, not run
            // as the staged copy with attempts never counted.
            relaunch_or_run(exe)
        }
        RecoveryAction::InstallStaged => {
            // A dangling link at the exe path is stepped
            // over; a plain file would have been exe_exists.
            if lexists(&exe) && on_disk(&exe) == OnDisk::Link {
                let _ = std::fs::remove_file(&exe);
            }
            let moved = rename_retry(&staged, &exe)
                .map_err(|e| e.to_string())
                .or_else(|_| {
                    copy_verified_into_place(
                        &staged,
                        &exe,
                        &journal.staged_sha256,
                        journal.staged_size,
                    )
                });
            // Verify the exe that actually landed, exactly as
            // the install path does: the snapshot verified the
            // staged copy, but a file swapped between that
            // check and the rename must not land unverified
            // and be marked landed.
            let moved = moved.and_then(|()| {
                verify_file(&exe, &journal.staged_sha256, journal.staged_size)
            });
            match moved {
                Ok(()) => {
                    if !lexists(&staged) {
                        clear_new_marker(&exe);
                    }
                    let mut fresh = journal.clone();
                    fresh.swap = swap_phase::LANDED;
                    fresh.attempts = 0;
                    if let Err(e) = write_journal_retry(&exe, &fresh) {
                        log_update(&exe, &format!("update recovery journal write failed: {e}"));
                    }
                    log_update(
                        &exe,
                        &format!(
                            "update recovery installed staged version {}",
                            journal.to_version
                        ),
                    );
                    relaunch_or_run(exe)
                }
                Err(e) => {
                    // A wrong exe may sit at the exe path (the
                    // landing verify just refused it): move it
                    // back to the staged name when free, else
                    // remove it, then put the previous exe back
                    // when it is marked ours and plausible. The
                    // version is not blocked: it never proved
                    // anything either way.
                    if on_disk(&exe) == OnDisk::PlainFile {
                        if !lexists(&staged) {
                            let _ = rename_retry(&exe, &staged);
                        } else {
                            let _ = std::fs::remove_file(&exe);
                        }
                    }
                    if !lexists(&exe)
                        && marker_is_ours(&exe)
                        && old_exe_plausible(&exe)
                        && rename_retry(&old_exe_path(&exe), &exe).is_ok()
                    {
                        let _ = std::fs::remove_file(old_marker_path(&exe));
                        sync_parent_logged(&exe, "recovery restore");
                        let mut fresh = journal.clone();
                        fresh.pending = false;
                        fresh.swap = swap_phase::PREPARED;
                        fresh.attempts = 0;
                        if let Err(e) = write_journal_retry(&exe, &fresh) {
                            log_update(
                                &exe,
                                &format!("update recovery journal write failed: {e}"),
                            );
                        }
                        log_update(
                            &exe,
                            &format!(
                                "update recovery could not land the staged exe ({e}); previous exe restored"
                            ),
                        );
                        relaunch_or_run(exe)
                    } else {
                        Recovery::Stranded(format!(
                            "Airo's update was interrupted and the new exe could not be put in place ({e}). The previous exe is at {} and the new one at {}; rename one of them to {} and open it.",
                            old_exe_path(&exe).display(),
                            staged.display(),
                            exe.display()
                        ))
                    }
                }
            }
        }
        RecoveryAction::RestoreOld | RecoveryAction::RestoreOldBlocked => {
            if lexists(&exe) && on_disk(&exe) == OnDisk::Link {
                let _ = std::fs::remove_file(&exe);
            }
            match rename_retry(&old_exe_path(&exe), &exe) {
                Ok(()) if !plausible_exe_file(&exe) => {
                    // The copy that landed is not the plausible
                    // exe the snapshot judged (swapped between
                    // check and rename): put it back under
                    // `.old` and strand honestly, never relaunch
                    // an unproven file as Airo.
                    let _ = rename_retry(&exe, &old_exe_path(&exe));
                    Recovery::Stranded(format!(
                        "Airo's update was interrupted and the previous exe at {} is not a usable Airo exe. Download Airo.exe again into this folder; your settings beside it are untouched.",
                        old_exe_path(&exe).display()
                    ))
                }
                Ok(()) => {
                    let _ = std::fs::remove_file(old_marker_path(&exe));
                    sync_parent_logged(&exe, "recovery restore");
                    let mut fresh = journal.clone();
                    fresh.pending = false;
                    fresh.swap = swap_phase::PREPARED;
                    fresh.attempts = 0;
                    if action == RecoveryAction::RestoreOldBlocked {
                        fresh.blocked_version = canonical_version(&fresh.to_version)
                            .unwrap_or_else(|| fresh.to_version.clone());
                    }
                    // A blocked version rides the fallback
                    // marker when the journal write fails.
                    if fresh.blocked_version.is_empty() {
                        if let Err(e) = write_journal_retry(&exe, &fresh) {
                            log_update(
                                &exe,
                                &format!("update recovery journal write failed: {e}"),
                            );
                        }
                    } else {
                        record_blocked(&exe, &fresh);
                    }
                    log_update(
                        &exe,
                        &format!(
                            "update recovery restored the previous exe{}",
                            if action == RecoveryAction::RestoreOldBlocked {
                                format!("; version {} blocked", journal.to_version)
                            } else {
                                String::new()
                            }
                        ),
                    );
                    relaunch_or_run(exe)
                }
                Err(e) => Recovery::Stranded(format!(
                    "Airo's update was interrupted and the previous exe could not be put back ({e}). It is at {}; rename it to {} and open it.",
                    old_exe_path(&exe).display(),
                    exe.display()
                )),
            }
        }
        RecoveryAction::Stranded => Recovery::Stranded(format!(
            "Airo's update was interrupted and no verified exe could be put back at {}. Download Airo.exe again into this folder; your settings beside it are untouched.",
            exe.display()
        )),
    })
}

/// Re-read the journal and fold in the fallback attempt
/// marker's count, so a count the journal never took still
/// decides this launch.
fn journal_with_attempts(exe: &Path) -> Option<Journal> {
    let mut journal = read_journal_at(exe)?;
    let marker = read_attempt_marker(exe);
    journal.attempts = effective_attempts(journal.attempts, &journal.to_version, marker.as_ref());
    Some(journal)
}

/// Record a blocked version in the journal, or in the
/// fallback marker when the journal write keeps failing, so
/// a rolled-back version is never re-offered. Logs either
/// failure; both failing is logged as the serious case it is.
fn record_blocked(exe: &Path, journal: &Journal) {
    match write_journal_retry(exe, journal) {
        Ok(()) => {
            log_update(
                exe,
                &format!(
                    "update version {} blocked from automatic re-offer (manual check can retry it)",
                    journal.blocked_version
                ),
            );
            clear_attempt_marker_if_carried(exe, &journal.blocked_version)
        }
        Err(e) => {
            log_update(
                exe,
                &format!("update blocked-version journal write failed: {e}"),
            );
            let marker = AttemptMarker {
                version: journal.blocked_version.clone(),
                attempts: 0,
                blocked: true,
            };
            if let Err(e) = write_attempt_marker(exe, &marker) {
                log_update(
                    exe,
                    &format!(
                        "update blocked version {} could not be recorded anywhere: {e}",
                        journal.blocked_version
                    ),
                );
            }
        }
    }
}

/// Clear a fallback marker that blocks `version` itself:
/// written ahead of a rollback that never happened, it must
/// not keep blocking a version that has since proven
/// healthy. A marker blocking any other version stays.
fn clear_blocked_marker_for(exe: &Path, version: &str) {
    if let Some(m) = read_attempt_marker(exe) {
        if m.blocked && versions_equal(&m.version, version) {
            clear_attempt_marker(exe);
        }
    }
}

/// Record the rollback in the journal BEFORE its renames:
/// swap back to `swapping` with the staged proof cleared
/// (so recovery restores the old exe instead of reinstalling
/// the failed one) and the failed version already blocked,
/// plus the same block in the fallback marker. A crash
/// between the rollback renames then leaves a journal
/// recovery can finish, instead of a landed journal beside
/// no exe at all. Both writes are best effort and logged:
/// failing to record must not stop the rollback itself, and
/// recovery also finishes a landed journal when the
/// `.failed` copy proves a rollback was interrupted.
fn begin_rollback(exe: &Path, journal: &mut Journal) {
    log_update(
        exe,
        &format!(
            "update version {} did not prove healthy; rolling back to {}",
            journal.to_version, journal.from_version
        ),
    );
    journal.blocked_version =
        canonical_version(&journal.to_version).unwrap_or_else(|| journal.to_version.clone());
    journal.swap = swap_phase::SWAPPING;
    journal.staged_path.clear();
    journal.staged_sha256.clear();
    journal.staged_size = 0;
    if let Err(e) = write_journal_retry(exe, journal) {
        log_update(exe, &format!("update rollback journal write failed: {e}"));
    }
    let marker = AttemptMarker {
        version: journal.blocked_version.clone(),
        attempts: 0,
        blocked: true,
    };
    if let Err(e) = write_attempt_marker(exe, &marker) {
        log_update(exe, &format!("update rollback marker write failed: {e}"));
    }
}

/// Called once per launch, AFTER the single-instance lock is
/// held: only a launch that actually becomes the running
/// copy counts an attempt, and only when it is the new
/// version. Past the limit, restores the previous exe and
/// reports it so the caller relaunches that instead. A count
/// that cannot be persisted is never silently dropped: the
/// fallback marker takes it, and when neither record can be
/// written the start is treated as unproven and rolled back
/// rather than looping a crashing release forever.
pub fn launch_gate() -> LaunchGate {
    let Some(exe) = exe_path() else {
        return LaunchGate::Run;
    };
    let Some(mut journal) = journal_with_attempts(&exe) else {
        return LaunchGate::Run;
    };
    match launch_action(Some(&journal), &exe.to_string_lossy(), current_version()) {
        LaunchAction::Run => LaunchGate::Run,
        LaunchAction::ClearAndRun => {
            // Under the lock and re-judged, like counting: an
            // unlocked clear raced confirm_healthy and could
            // resurrect or drop its record.
            let Some(_lock) = acquire_lock_retry(&exe) else {
                return LaunchGate::Run;
            };
            if let Some(fresh) = journal_with_attempts(&exe) {
                journal = fresh;
            }
            if launch_action(Some(&journal), &exe.to_string_lossy(), current_version())
                != LaunchAction::ClearAndRun
            {
                return LaunchGate::Run;
            }
            journal.pending = false;
            // A block naming this very version was written
            // ahead of a rollback that never happened; the
            // healthy proof that confirmed it clears it.
            if versions_equal(&journal.blocked_version, &journal.to_version) {
                journal.blocked_version.clear();
            }
            let recorded = if journal.blocked_version.is_empty() {
                clear_journal_at(&exe)
            } else {
                write_journal_retry(&exe, &journal).is_ok()
            };
            if recorded {
                log_update(
                    &exe,
                    &format!("update version {} confirmed healthy", journal.to_version),
                );
                cleanup_old(&exe);
                clear_attempt_marker_if_carried(&exe, &journal.blocked_version);
                clear_blocked_marker_for(&exe, &journal.to_version);
            } else {
                log_update(&exe, "confirmed update journal could not be cleared");
            }
            LaunchGate::Run
        }
        LaunchAction::ClearPendingAndRun => {
            // The swap never landed for this old copy: clear
            // the pending state. No attempt counted, and a
            // block recorded only in the fallback marker is
            // carried into the journal before the marker goes.
            match acquire_lock_retry(&exe) {
                Some(_lock) => {
                    if let Some(mut fresh) = read_journal_at(&exe) {
                        // Re-judge under the lock, like every
                        // other gate branch: a newer pending
                        // journal that landed between the first
                        // read and the lock must not have its
                        // pending state cleared by this branch.
                        if launch_action(Some(&fresh), &exe.to_string_lossy(), current_version())
                            != LaunchAction::ClearPendingAndRun
                        {
                            return LaunchGate::Run;
                        }
                        if fresh.blocked_version.is_empty() {
                            if let Some(marker) = read_attempt_marker(&exe) {
                                if marker.blocked {
                                    fresh.blocked_version = marker.version;
                                }
                            }
                        }
                        fresh.pending = false;
                        fresh.swap = swap_phase::PREPARED;
                        fresh.attempts = 0;
                        match write_journal_retry(&exe, &fresh) {
                            Ok(()) => clear_attempt_marker_if_carried(&exe, &fresh.blocked_version),
                            Err(e) => {
                                log_update(&exe, &format!("update pending-state clear failed: {e}"))
                            }
                        }
                    }
                }
                None => log_update(
                    &exe,
                    "update pending state not cleared: the update lock is held",
                ),
            }
            LaunchGate::Run
        }
        LaunchAction::CountAndRun => {
            // Serialize counting across copies. Re-read under
            // the lock and re-judge: confirm_healthy may have
            // landed meanwhile, and it must not be resurrected.
            let lock = acquire_lock_retry(&exe);
            if lock.is_some() {
                if let Some(fresh) = journal_with_attempts(&exe) {
                    journal = fresh;
                }
                if launch_action(Some(&journal), &exe.to_string_lossy(), current_version())
                    != LaunchAction::CountAndRun
                {
                    return LaunchGate::Run;
                }
            } else {
                log_update(
                    &exe,
                    "update attempt counted in the fallback marker: the update lock is held",
                );
            }
            journal.attempts = journal.attempts.saturating_add(1);
            // With the lock, the journal is the record; without
            // it, writing the journal would race the holder, so
            // the marker alone takes the count.
            let journal_ok = lock.is_some()
                && match write_journal_retry(&exe, &journal) {
                    Ok(()) => true,
                    Err(e) => {
                        log_update(&exe, &format!("update attempt journal write failed: {e}"));
                        false
                    }
                };
            if journal_ok {
                log_update(
                    &exe,
                    &format!(
                        "update attempt {} of {} counted for version {}",
                        journal.attempts, MAX_UPDATE_ATTEMPTS, journal.to_version
                    ),
                );
                return LaunchGate::Run;
            }
            let marker = AttemptMarker {
                version: journal.to_version.clone(),
                attempts: journal.attempts,
                blocked: false,
            };
            match write_attempt_marker(&exe, &marker) {
                Ok(()) => {
                    log_update(
                        &exe,
                        &format!(
                            "update attempt {} of {} counted for version {} (fallback marker)",
                            journal.attempts, MAX_UPDATE_ATTEMPTS, journal.to_version
                        ),
                    );
                    LaunchGate::Run
                }
                Err(e) => {
                    log_update(&exe, &format!("update attempt marker write failed: {e}"));
                    // Neither record can persist the count and
                    // we hold the lock: treat this start as
                    // unproven and roll back now, instead of
                    // crashing and recounting from zero forever.
                    let rolled = if lock.is_some() {
                        begin_rollback(&exe, &mut journal);
                        rollback_to_old(&exe)
                    } else {
                        Rollback::Impossible
                    };
                    if rolled == Rollback::ExeMissing {
                        // No exe at the exe path: keep the
                        // pending swapping journal begin_rollback
                        // wrote, so launching the .failed or .old
                        // copy finishes the rollback in recovery.
                        log_update(
                            &exe,
                            "update rollback left no exe in place; the update record was kept for recovery",
                        );
                        LaunchGate::Run
                    } else if rolled == Rollback::Done {
                        journal.pending = false;
                        journal.confirmed = false;
                        journal.attempts = 0;
                        journal.swap = swap_phase::PREPARED;
                        record_blocked(&exe, &journal);
                        log_update(&exe, "update rolled back; previous exe restored");
                        LaunchGate::RolledBack(exe)
                    } else {
                        log_update(
                            &exe,
                            "update attempt could not be recorded and rollback was not possible",
                        );
                        LaunchGate::Run
                    }
                }
            }
        }
        LaunchAction::Rollback => {
            let Some(_lock) = acquire_lock_retry(&exe) else {
                log_update(&exe, "update rollback deferred: the update lock is held");
                return LaunchGate::Run;
            };
            // Re-judge under the lock, like counting.
            if let Some(fresh) = journal_with_attempts(&exe) {
                journal = fresh;
            }
            if launch_action(Some(&journal), &exe.to_string_lossy(), current_version())
                != LaunchAction::Rollback
            {
                return LaunchGate::Run;
            }
            let blocked = canonical_version(&journal.to_version)
                .unwrap_or_else(|| journal.to_version.clone());
            begin_rollback(&exe, &mut journal);
            let rolled = rollback_to_old(&exe);
            if rolled == Rollback::ExeMissing {
                // Keep the pending swapping journal: clearing
                // it here stranded the folder with no exe at
                // the exe path and nothing for recovery to
                // finish when a copy in the folder launches.
                log_update(
                    &exe,
                    "update rollback left no exe in place; the update record was kept for recovery",
                );
                LaunchGate::Run
            } else if rolled == Rollback::Done {
                journal.pending = false;
                journal.confirmed = false;
                journal.attempts = 0;
                journal.swap = swap_phase::PREPARED;
                journal.blocked_version = blocked.clone();
                record_blocked(&exe, &journal);
                log_update(&exe, "update rolled back; previous exe restored");
                LaunchGate::RolledBack(exe)
            } else {
                // Nothing safe to roll back to: stop counting
                // forever, keep the current exe, block the
                // version from re-offer.
                log_update(
                    &exe,
                    "update rollback was not possible; the version is blocked from re-offer",
                );
                journal.pending = false;
                journal.blocked_version = blocked;
                record_blocked(&exe, &journal);
                LaunchGate::Run
            }
        }
    }
}

/// Is the .old copy a plausible Airo exe at all: a plain
/// file, inside the same size window a download must fit,
/// with a real PE header? The journal records the new exe's
/// hash, not the old one's, so this is the minimum proof
/// available — a truncated or replaced .old must never be
/// swapped in as the exe and relaunched.
fn old_exe_plausible(exe: &Path) -> bool {
    plausible_exe_file(&old_exe_path(exe))
}

/// The same plausibility proof for any path: a plain file
/// inside the download size window with a real PE header.
fn plausible_exe_file(path: &Path) -> bool {
    if on_disk(path) != OnDisk::PlainFile {
        return false;
    }
    // Size and header from the checked handle, not a path
    // check a swap can race.
    let Ok(mut file) = open_plain_file(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !(MIN_EXE_BYTES as u64..=MAX_EXE_BYTES as u64).contains(&meta.len()) {
        return false;
    }
    let mut head = vec![0u8; 64 * 1024];
    let mut filled = 0usize;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    is_pe_exe(&head[..filled])
}

/// How a rollback ended. ExeMissing is its own verdict:
/// the current exe was renamed aside and neither copy
/// could be put back, so no exe sits at the exe path.
/// Callers must keep the journal pending/swapping then —
/// clearing it (the old plain-false path) stranded the
/// folder with no exe and no recovery record.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rollback {
    Done,
    Impossible,
    ExeMissing,
}

/// Restore .old as the exe. Ownership first: an unmarked
/// .old is the user's own file and is never moved, and an
/// implausible one (truncated, replaced) is never swapped
/// in. The failed exe is kept as .failed, never deleted
/// blind; blocked names (dangling links included) are
/// stepped over.
fn rollback_to_old(exe: &Path) -> Rollback {
    let old = old_exe_path(exe);
    if !marker_is_ours(exe) || !old_exe_plausible(exe) {
        return Rollback::Impossible;
    }
    let mut failed = None;
    for n in 1..=100u32 {
        let mut candidate = exe.as_os_str().to_os_string();
        if n == 1 {
            candidate.push(".failed");
        } else {
            candidate.push(format!(".failed{n}"));
        }
        let candidate = PathBuf::from(candidate);
        if !lexists(&candidate) {
            failed = Some(candidate);
            break;
        }
    }
    let Some(failed) = failed else {
        return Rollback::Impossible;
    };
    if rename_retry(exe, &failed).is_err() {
        return Rollback::Impossible;
    }
    if rename_retry(&old, exe).is_err() {
        return if rename_retry(&failed, exe).is_ok() {
            Rollback::Impossible
        } else {
            Rollback::ExeMissing
        };
    }
    let _ = std::fs::remove_file(old_marker_path(exe));
    sync_parent_logged(exe, "rollback");
    Rollback::Done
}

fn cleanup_old(exe: &Path) {
    if !marker_is_ours(exe) {
        return;
    }
    // Backup copies of an earlier rollback go with it: the
    // copy they were kept for has proven healthy.
    for backup in old_backup_candidates(exe) {
        if lexists(&backup) && std::fs::remove_file(&backup).is_ok() {
            sync_parent_logged(&backup, "previous copy backup removal");
        }
    }
    let old = old_exe_path(exe);
    // Marker goes only once the old exe is actually gone, so
    // a failed delete never orphans an unmarked .old.
    if !lexists(&old) || std::fs::remove_file(&old).is_ok() {
        let _ = std::fs::remove_file(old_marker_path(exe));
        sync_parent_logged(exe, "previous copy removal");
    }
}

/// The new copy reached a healthy start (window live,
/// sampler ticking): the update works, so the pending journal
/// and the previous exe can go. The blocked-version memory is
/// kept. Runs under the update lock and re-reads the journal
/// there, so it can never resurrect a cleared journal or
/// confirm a version this copy is not. False means "not
/// proven recorded yet, retry": the .old copy is kept until
/// the journal write/clear actually lands.
pub fn confirm_healthy() -> bool {
    let Some(exe) = exe_path() else {
        return false;
    };
    confirm_healthy_at(&exe, current_version())
}

fn confirm_healthy_at(exe: &Path, version: &str) -> bool {
    let Some(_lock) = acquire_lock(exe) else {
        return false;
    };
    let mut journal = match read_journal_state(exe) {
        JournalRead::Ok(journal) => journal,
        // No journal: nothing pending. A marked rollback copy
        // left by an earlier cleanup that failed still goes.
        JournalRead::Missing => {
            cleanup_old(exe);
            clear_blocked_marker_for(exe, version);
            return true;
        }
        // Corrupt: quarantined by the reader, its blocked
        // version salvaged to the marker. Nothing pending
        // can be proven from it, and this copy is healthy.
        JournalRead::Corrupt => {
            cleanup_old(exe);
            // The reader salvaged any blocked version to the
            // marker; a block naming this healthy version was
            // written ahead of a rollback that never happened
            // and must not stay, exactly as in the Missing arm.
            clear_blocked_marker_for(exe, version);
            return true;
        }
        // Unreadable right now (sharing, a link, permission):
        // not recorded, retry. Reporting success here once
        // stopped the retry for good, kept the rollback copy
        // forever, and let attempts keep counting against a
        // healthy copy until it rolled back.
        JournalRead::Transient => {
            log_update(
                exe,
                "healthy update confirmation deferred: journal unreadable",
            );
            return false;
        }
    };
    if !journal.pending || !journal.applies_to(&exe.to_string_lossy()) {
        return true;
    }
    if !versions_equal(version, &journal.to_version) {
        return true; // Not the new copy; nothing to confirm.
    }
    journal.pending = false;
    journal.confirmed = true;
    journal.attempts = 0;
    journal.swap = swap_phase::LANDED;
    // A block naming this version was written ahead of a
    // rollback that never happened; healthy proof clears it.
    if versions_equal(&journal.blocked_version, &journal.to_version) {
        journal.blocked_version.clear();
    }
    let recorded = if journal.blocked_version.is_empty() {
        clear_journal_at(exe)
    } else {
        write_journal_retry(exe, &journal).is_ok()
    };
    if recorded {
        log_update(
            exe,
            &format!("update version {} confirmed healthy", journal.to_version),
        );
        cleanup_old(exe);
        clear_attempt_marker_if_carried(exe, &journal.blocked_version);
        clear_blocked_marker_for(exe, &journal.to_version);
    } else {
        log_update(exe, "healthy update confirmation could not be recorded");
    }
    recorded
}

/// Spawn the freshly installed (or restored) exe. The
/// argument tells it to wait for this copy's single-instance
/// lock instead of signalling it and exiting. The working
/// directory is the exe's own folder, never whatever folder
/// this copy happened to be launched from, and the spawn is
/// logged with its pid so a relaunch that vanishes leaves a
/// trace in airo.log.
pub fn relaunch(exe: &Path) -> Result<(), String> {
    let mut command = std::process::Command::new(exe);
    command.arg(UPDATED_ARG);
    if let Some(dir) = exe.parent() {
        command.current_dir(dir);
    }
    match command.spawn() {
        Ok(child) => {
            log_update(
                exe,
                &format!("relaunched {} (pid {})", exe.display(), child.id()),
            );
            Ok(())
        }
        Err(e) => {
            log_update(exe, &format!("relaunch of {} failed: {e}", exe.display()));
            Err(format!("could not reopen Airo: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "airo-updater-test-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pe_bytes(len: usize, fill: u8) -> Vec<u8> {
        let mut b = vec![fill; len];
        b[0] = b'M';
        b[1] = b'Z';
        b[60..64].copy_from_slice(&128u32.to_le_bytes());
        b[128..132].copy_from_slice(b"PE\0\0");
        b[132..134].copy_from_slice(&[0x64, 0x86]);
        b[134..136].copy_from_slice(&4u16.to_le_bytes());
        b[148..150].copy_from_slice(&240u16.to_le_bytes());
        b[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        b[168..172].copy_from_slice(&0x1000u32.to_le_bytes());
        b[220..222].copy_from_slice(&2u16.to_le_bytes());
        b
    }

    fn staged_in(dir: &Path, bytes: &[u8], version: &str) -> Staged {
        let path = dir.join("staged.exe");
        std::fs::write(&path, bytes).unwrap();
        Staged {
            path,
            version: version.into(),
            sha256: crate::core::sha256::sha256_hex(bytes),
            size: bytes.len() as u64,
            staged_at: Instant::now(),
        }
    }

    #[test]
    fn staging_dir_survives_its_own_sweep() {
        // The install-always-fails bug: a fresh staging folder
        // was swept away and the write probe then failed.
        let dir = temp_dir("staging");
        let staging = dir.join("Airo-update");
        prepare_staging_dir(&staging).unwrap();
        assert!(staging.is_dir(), "folder recreated after the sweep");
        // A second prepare (stale staged exe inside) also works
        // and sweeps the stale download.
        std::fs::write(staging.join("Airo-new-1-0.exe"), b"stale").unwrap();
        prepare_staging_dir(&staging).unwrap();
        assert!(staging.is_dir());
        assert!(!staging.join("Airo-new-1-0.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversize_journal_quarantines_instead_of_stranding() {
        let dir = temp_dir("journal");
        let exe = dir.join("Airo.exe");
        std::fs::write(journal_path(&exe), vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert!(matches!(read_journal_state(&exe), JournalRead::Corrupt));
        assert!(!journal_path(&exe).exists(), "moved aside");
        let mut corrupt = journal_path(&exe).as_os_str().to_os_string();
        corrupt.push(".corrupt");
        assert!(PathBuf::from(corrupt).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_touch_only_for_the_owner() {
        let dir = temp_dir("lock");
        let path = dir.join("airo-update.lock");
        std::fs::write(&path, "123-456-0").unwrap();
        assert_eq!(touch_lock(&path, "123-456-0"), LockTouch::Refreshed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "123-456-0");
        assert_eq!(
            touch_lock(&path, "999-456-0"),
            LockTouch::Lost,
            "not ours, untouched"
        );
        // A missing lock is transient, never proven loss:
        // the heartbeat retries instead of dying.
        assert_eq!(
            touch_lock(&dir.join("gone.lock"), "123-456-0"),
            LockTouch::Transient
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "123-456-0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_verified_removes_partial_copy_on_error() {
        let dir = temp_dir("copy");
        let src = dir.join("src.exe");
        std::fs::write(&src, b"short").unwrap();
        let dst = dir.join("dst.exe");
        assert!(copy_verified(&src, &dst, &"0".repeat(64), 999).is_err());
        assert!(!dst.exists(), "no orphan partial copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prestage_replaces_proven_orphan_never_stranger() {
        let dir = temp_dir("prestage");
        let exe = dir.join("Airo.exe");
        let new_bytes = pe_bytes(600_000, 7);
        let staged = staged_in(&dir, &new_bytes, "0.5.0");
        // A stranger's file at the pre-staged name: refused,
        // left exactly as found.
        std::fs::write(new_exe_path(&exe), b"not ours").unwrap();
        assert!(prestage_new_exe(&exe, &staged).is_err());
        assert_eq!(std::fs::read(new_exe_path(&exe)).unwrap(), b"not ours");
        // A proven-ours older staged copy: replaced.
        let old_bytes = pe_bytes(600_000, 3);
        std::fs::write(new_exe_path(&exe), &old_bytes).unwrap();
        write_new_marker(
            &exe,
            &NewExeMarker {
                version: "0.4.9".into(),
                sha256: crate::core::sha256::sha256_hex(&old_bytes),
                size: old_bytes.len() as u64,
            },
        )
        .unwrap();
        assert!(new_exe_proven_ours(&exe));
        let landed = prestage_new_exe(&exe, &staged).unwrap();
        assert_eq!(std::fs::read(&landed).unwrap(), new_bytes);
        assert!(new_exe_proven_ours(&exe), "marker follows the new copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_anchors_and_journal_target_exact() {
        let dir = temp_dir("recovery");
        // Launched as Airo-new.exe beside the missing exe: the
        // journal beside it names Airo.exe, and that recorded
        // path — not the running copy — is the target.
        let new = dir.join("Airo-new.exe");
        assert_eq!(recovery_journal_anchors(&new), vec![new.clone()]);
        let journal = Journal::new(
            dir.join("Airo.exe").to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        assert_eq!(journal_target(&new, &journal), Some(dir.join("Airo.exe")));
        // A journal naming another folder's exe is not aimed
        // there from here.
        let foreign = Journal::new(
            dir.join("elsewhere")
                .join("Airo.exe")
                .to_string_lossy()
                .into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        assert_eq!(journal_target(&new, &foreign), None);
        // From the staging folder, the parent folder's journal
        // is checked first; from any other subfolder, never.
        let staged = dir.join("Airo-update").join("Airo-new-1-0.exe");
        assert_eq!(
            recovery_journal_anchors(&staged),
            vec![dir.join("Airo.exe"), staged.clone()]
        );
        let nested = dir.join("sub").join("Airo.exe");
        assert_eq!(recovery_journal_anchors(&nested), vec![nested]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_into_place_lands_via_temp_and_cleans_up() {
        let dir = temp_dir("copyplace");
        let bytes = pe_bytes(600_000, 5);
        let src = dir.join("Airo-new.exe");
        std::fs::write(&src, &bytes).unwrap();
        let dst = dir.join("Airo.exe");
        let sha = crate::core::sha256::sha256_hex(&bytes);
        copy_verified_into_place(&src, &dst, &sha, bytes.len() as u64).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), bytes);
        // A failed copy leaves neither a partial exe nor a temp.
        std::fs::remove_file(&dst).unwrap();
        assert!(copy_verified_into_place(&src, &dst, &"0".repeat(64), bytes.len() as u64).is_err());
        assert!(!dst.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert_eq!(leftovers, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_exe_plausible_exact() {
        let dir = temp_dir("old");
        let exe = dir.join("Airo.exe");
        assert!(!old_exe_plausible(&exe), "missing");
        std::fs::write(old_exe_path(&exe), pe_bytes(600_000, 3)).unwrap();
        assert!(old_exe_plausible(&exe));
        std::fs::write(old_exe_path(&exe), vec![0u8; 600_000]).unwrap();
        assert!(!old_exe_plausible(&exe), "not a PE");
        std::fs::write(old_exe_path(&exe), pe_bytes(1_000, 3)).unwrap();
        assert!(!old_exe_plausible(&exe), "below the size floor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn beside_temp_sweep_exact() {
        for ours in [
            "airo-update.txt.tmp-123-0",
            "airo-update.attempts.tmp-123-4",
            "airo-update.new.marker.tmp-123-0",
            "airo-update.offer.tmp-123-0",
            "airo-update.marker.tmp-123",
            "airo-update.lock.stale-123",
            "Airo-new.exe.tmp-123-0",
            "Airo.exe.tmp-123-0",
            ".airo-write-probe-123-0",
        ] {
            assert!(is_own_temp_name(ours), "{ours}");
        }
        for theirs in [
            "airo-update.txt",
            "airo-update.txt.tmp-mine",
            "airo-update.txt.tmp-",
            "Airo.exe",
            "Airo-new.exe",
            "notes.tmp-123",
        ] {
            assert!(!is_own_temp_name(theirs), "{theirs}");
        }
        let dir = temp_dir("sweep");
        let exe = dir.join("Airo.exe");
        std::fs::write(dir.join("airo-update.offer.tmp-123-0"), b"x").unwrap();
        std::fs::write(dir.join("airo-update.txt.tmp-mine"), b"x").unwrap();
        std::fs::write(&exe, b"x").unwrap();
        sweep_beside_temps(&exe);
        assert!(!dir.join("airo-update.offer.tmp-123-0").exists());
        assert!(
            dir.join("airo-update.txt.tmp-mine").exists(),
            "user file kept"
        );
        assert!(exe.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attempt_marker_io_round_trip() {
        let dir = temp_dir("attempts");
        let exe = dir.join("Airo.exe");
        assert_eq!(read_attempt_marker(&exe), None);
        let marker = AttemptMarker {
            version: "0.5.0".into(),
            attempts: 2,
            blocked: false,
        };
        write_attempt_marker(&exe, &marker).unwrap();
        assert_eq!(read_attempt_marker(&exe), Some(marker));
        assert!(clear_attempt_marker(&exe));
        assert_eq!(read_attempt_marker(&exe), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn land_swap_journal_never_deletes_old() {
        let dir = temp_dir("landjournal");
        let exe = dir.join("Airo.exe");
        std::fs::write(&exe, pe_bytes(600_000, 1)).unwrap();
        std::fs::write(old_exe_path(&exe), pe_bytes(600_000, 2)).unwrap();
        write_old_marker(&exe).unwrap();
        // Journal path blocked by a directory: the write
        // fails and the rollback copy must survive.
        std::fs::create_dir(journal_path(&exe)).unwrap();
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        assert!(land_swap_journal(&exe, &mut journal).is_err());
        assert!(
            old_exe_path(&exe).exists(),
            "old copy kept on journal failure"
        );
        // Unblocked: journal lands swapping and the previous
        // copy still sits at `.old` — it is moved to a backup
        // name by the caller and deleted only after the new
        // swap lands, never here.
        std::fs::remove_dir(journal_path(&exe)).unwrap();
        land_swap_journal(&exe, &mut journal).unwrap();
        assert_eq!(journal.swap, swap_phase::SWAPPING);
        assert_eq!(
            read_journal_at(&exe).map(|j| j.swap),
            Some(swap_phase::SWAPPING)
        );
        assert!(
            old_exe_path(&exe).exists(),
            "old copy kept until the swap lands"
        );
        assert!(marker_is_ours(&exe), "marker ready for the rename");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_backup_move_restore_and_reconcile_exact() {
        let dir = temp_dir("oldbackup");
        let exe = dir.join("Airo.exe");
        let old_bytes = pe_bytes(600_000, 2);
        std::fs::write(&exe, pe_bytes(600_000, 1)).unwrap();
        // No previous copy: nothing moves.
        assert_eq!(move_old_to_backup(&exe).unwrap(), None);
        std::fs::write(old_exe_path(&exe), &old_bytes).unwrap();
        write_old_marker(&exe).unwrap();
        // Move aside: `.old` free for the swap rename, copy
        // preserved under the backup name.
        let backup = move_old_to_backup(&exe).unwrap().expect("backup");
        assert!(!old_exe_path(&exe).exists());
        assert_eq!(std::fs::read(&backup).unwrap(), old_bytes);
        // Abort restore puts it back exactly.
        restore_old_backup(&exe, Some(&backup));
        assert_eq!(std::fs::read(old_exe_path(&exe)).unwrap(), old_bytes);
        assert!(!backup.exists());
        // Crash shape: backup left, `.old` missing, journal
        // swapping — reconcile restores the rollback copy.
        let backup = move_old_to_backup(&exe).unwrap().expect("backup");
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::SWAPPING;
        write_journal_at(&exe, &journal).unwrap();
        reconcile_old_backup(&exe);
        assert_eq!(std::fs::read(old_exe_path(&exe)).unwrap(), old_bytes);
        assert!(!backup.exists());
        // Landed shape: the swap the backup was kept for
        // succeeded, so the backup is obsolete and goes,
        // while the new `.old` stays.
        let backup = move_old_to_backup(&exe).unwrap().expect("backup");
        std::fs::write(old_exe_path(&exe), pe_bytes(600_000, 3)).unwrap();
        journal.swap = swap_phase::LANDED;
        write_journal_at(&exe, &journal).unwrap();
        reconcile_old_backup(&exe);
        assert!(!backup.exists(), "obsolete backup removed");
        assert!(old_exe_path(&exe).exists(), "new rollback copy kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_dead_holder_breaks_at_once() {
        let dir = temp_dir("lockdead");
        let exe = dir.join("Airo.exe");
        let path = beside(&exe, "airo-update.lock");
        // Our own pid and junk tokens never read as dead.
        assert!(!lock_holder_dead(&format!(
            "{}-{}-0",
            std::process::id(),
            unix_now_secs()
        )));
        assert!(!lock_holder_dead("junk"));
        // A fresh lock naming a dead holder (a child that
        // already exited) breaks immediately, without
        // waiting out the stale window.
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let now = unix_now_secs();
        std::fs::write(&path, format!("{dead_pid}-{now}-0")).unwrap();
        assert!(lock_holder_dead(&format!("{dead_pid}-{now}-0")));
        let lock = acquire_lock(&exe).expect("dead holder lock broken");
        drop(lock);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirm_healthy_unreadable_journal_is_not_success() {
        let dir = temp_dir("confirm");
        let exe = dir.join("Airo.exe");
        std::fs::write(&exe, pe_bytes(600_000, 1)).unwrap();
        // Nothing pending: success.
        assert!(confirm_healthy_at(&exe, "0.5.0"));
        // Journal unreadable (a directory at its name): not
        // success, so the caller retries instead of keeping
        // the rollback copy and counting attempts forever.
        std::fs::create_dir(journal_path(&exe)).unwrap();
        assert!(!confirm_healthy_at(&exe, "0.5.0"));
        std::fs::remove_dir(journal_path(&exe)).unwrap();
        // Pending journal for this version: recorded, journal
        // and rollback copy cleared.
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::LANDED;
        write_journal_at(&exe, &journal).unwrap();
        std::fs::write(old_exe_path(&exe), pe_bytes(600_000, 2)).unwrap();
        write_old_marker(&exe).unwrap();
        assert!(confirm_healthy_at(&exe, "0.5.0"));
        assert!(!journal_path(&exe).exists());
        assert!(!old_exe_path(&exe).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantine_never_overwrites_and_rechecks_content() {
        let dir = temp_dir("quarantine");
        let exe = dir.join("Airo.exe");
        let path = journal_path(&exe);
        std::fs::write(&path, b"corrupt").unwrap();
        let mut taken = path.as_os_str().to_os_string();
        taken.push(".corrupt");
        let taken = PathBuf::from(taken);
        std::fs::write(&taken, b"user file").unwrap();
        assert!(quarantine(&path, Some(b"corrupt"), 64 * 1024));
        assert_eq!(
            std::fs::read(&taken).unwrap(),
            b"user file",
            "never overwritten"
        );
        assert!(!path.exists());
        // Content changed since the corrupt read (a fresh
        // record landed): quarantine must not move it.
        std::fs::write(&path, b"fresh valid record").unwrap();
        assert!(!quarantine(&path, Some(b"corrupt"), 64 * 1024));
        assert_eq!(std::fs::read(&path).unwrap(), b"fresh valid record");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn salvage_blocked_survives_quarantine() {
        let dir = temp_dir("salvage");
        let exe = dir.join("Airo.exe");
        // Corrupt journal carrying a blocked line.
        std::fs::write(
            journal_path(&exe),
            "airo update journal\nexe zz\nblocked 0.4.9\n",
        )
        .unwrap();
        assert!(matches!(read_journal_state(&exe), JournalRead::Corrupt));
        assert!(!journal_path(&exe).exists(), "quarantined");
        assert_eq!(
            blocked_version_at(&exe),
            "0.4.9",
            "block salvaged to marker"
        );
        // Corrupt marker carrying a block: restored parseable.
        let dir2 = temp_dir("salvage2");
        let exe2 = dir2.join("Airo.exe");
        std::fs::write(
            attempt_marker_path(&exe2),
            "airo update attempts\nversion 0.4.8\nattempts x\nblocked 1\n",
        )
        .unwrap();
        assert_eq!(read_attempt_marker(&exe2), None);
        assert_eq!(blocked_version_at(&exe2), "0.4.8", "marker block restored");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn prestage_refuses_link_at_staged_name() {
        let dir = temp_dir("prestagelink");
        let exe = dir.join("Airo.exe");
        let bytes = pe_bytes(600_000, 7);
        let staged = staged_in(&dir, &bytes, "0.5.0");
        // A hard link at the staged name pointing at matching
        // bytes: never reused (the swap would land the link
        // at the exe path), never deleted, refused plainly.
        std::fs::hard_link(&staged.path, new_exe_path(&exe)).unwrap();
        assert!(!file_matches(
            &new_exe_path(&exe),
            &staged.sha256,
            staged.size
        ));
        assert!(prestage_new_exe(&exe, &staged).is_err());
        assert!(lexists(&new_exe_path(&exe)), "link left exactly as found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_anchor_finishes_interrupted_rollback() {
        let dir = temp_dir("rollbackcrash");
        let exe = dir.join("Airo.exe");
        let old_bytes = pe_bytes(600_000, 2);
        std::fs::write(old_exe_path(&exe), &old_bytes).unwrap();
        write_old_marker(&exe).unwrap();
        // Rollback renamed the failed exe aside, then crashed
        // before renaming the old exe back.
        std::fs::write(failed_exe_path(&exe), pe_bytes(600_000, 9)).unwrap();
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::LANDED;
        journal.attempts = 3;
        write_journal_at(&exe, &journal).unwrap();
        let current = new_exe_path(&exe);
        match recover_anchor(&current, &current) {
            Some(Recovery::Relaunch(path)) => assert_eq!(path, exe),
            _ => panic!("expected relaunch of restored exe"),
        }
        assert_eq!(std::fs::read(&exe).unwrap(), old_bytes);
        let journal = read_journal_at(&exe).unwrap();
        assert!(!journal.pending);
        assert_eq!(journal.blocked_version, "0.5.0", "failed version blocked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_anchor_installs_staged_under_lock() {
        let dir = temp_dir("recoverinstall");
        let exe = dir.join("Airo.exe");
        let new_bytes = pe_bytes(600_000, 7);
        std::fs::write(new_exe_path(&exe), &new_bytes).unwrap();
        std::fs::write(old_exe_path(&exe), pe_bytes(600_000, 2)).unwrap();
        write_old_marker(&exe).unwrap();
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::SWAPPING;
        journal.staged_path = new_exe_path(&exe).to_string_lossy().into_owned();
        journal.staged_sha256 = crate::core::sha256::sha256_hex(&new_bytes);
        journal.staged_size = new_bytes.len() as u64;
        write_journal_at(&exe, &journal).unwrap();
        let current = new_exe_path(&exe);
        match recover_anchor(&current, &current) {
            Some(Recovery::Relaunch(path)) => assert_eq!(path, exe),
            _ => panic!("expected relaunch of installed exe"),
        }
        assert_eq!(std::fs::read(&exe).unwrap(), new_bytes);
        assert_eq!(
            read_journal_at(&exe).map(|j| j.swap),
            Some(swap_phase::LANDED)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn begin_rollback_records_swapping_and_block_first() {
        let dir = temp_dir("beginrollback");
        let exe = dir.join("Airo.exe");
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::LANDED;
        journal.attempts = 3;
        journal.staged_path = new_exe_path(&exe).to_string_lossy().into_owned();
        journal.staged_sha256 = "0".repeat(64);
        journal.staged_size = 600_000;
        write_journal_at(&exe, &journal).unwrap();
        begin_rollback(&exe, &mut journal);
        let on_disk = read_journal_at(&exe).unwrap();
        assert_eq!(on_disk.swap, swap_phase::SWAPPING);
        assert_eq!(on_disk.blocked_version, "0.5.0");
        assert!(
            on_disk.staged_sha256.is_empty(),
            "recovery must not reinstall"
        );
        assert_eq!(blocked_version_at(&exe), "0.5.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_stale_break_and_future_mtime_exact() {
        let dir = temp_dir("lockstale");
        let exe = dir.join("Airo.exe");
        let path = beside(&exe, "airo-update.lock");
        let now = unix_now_secs();
        // Own pid: a live holder by definition. A made-up pid
        // is a dead holder and breaks at once by design, which
        // is not what this test judges.
        let pid = std::process::id();
        let set_mtime = |secs: u64| {
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        // Fresh lock: never broken.
        std::fs::write(&path, format!("{pid}-{now}-0")).unwrap();
        assert!(acquire_lock(&exe).is_none());
        // Plainly old lock: broken and taken; Drop removes
        // only our own lock.
        std::fs::write(&path, format!("{pid}-{}-0", now - 3600)).unwrap();
        set_mtime(now - 3600);
        let lock = acquire_lock(&exe).expect("stale lock broken");
        drop(lock);
        assert!(!path.exists(), "own lock removed on drop");
        // Future mtime with a plainly old token: broken.
        std::fs::write(&path, format!("{pid}-{}-0", now - 3600)).unwrap();
        set_mtime(now + 86_400);
        let lock = acquire_lock(&exe).expect("future-mtime stale lock broken");
        drop(lock);
        // Future mtime with a fresh token (live holder after
        // a clock step): left alone.
        std::fs::write(&path, format!("{pid}-{now}-0")).unwrap();
        set_mtime(now + 86_400);
        assert!(acquire_lock(&exe).is_none());
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_mark_landed_relaunches_installed_exe() {
        // Copy-fallback leftover: the swap landed at the exe
        // path, Airo-new.exe still beside it, journal still
        // swapping. Launching Airo-new.exe must hand over to
        // the installed exe, not run as the staged copy with
        // attempts never counted.
        let dir = temp_dir("marklanded");
        let exe = dir.join("Airo.exe");
        let new_bytes = pe_bytes(600_000, 7);
        std::fs::write(&exe, &new_bytes).unwrap();
        std::fs::write(new_exe_path(&exe), &new_bytes).unwrap();
        let mut journal = Journal::new(
            exe.to_string_lossy().into_owned(),
            "0.4.0".into(),
            "0.5.0".into(),
        );
        journal.swap = swap_phase::SWAPPING;
        journal.staged_path = new_exe_path(&exe).to_string_lossy().into_owned();
        journal.staged_sha256 = crate::core::sha256::sha256_hex(&new_bytes);
        journal.staged_size = new_bytes.len() as u64;
        write_journal_at(&exe, &journal).unwrap();
        let current = new_exe_path(&exe);
        match recover_anchor(&current, &current) {
            Some(Recovery::Relaunch(path)) => assert_eq!(path, exe),
            _ => panic!("expected relaunch of installed exe"),
        }
        assert_eq!(
            read_journal_at(&exe).map(|j| j.swap),
            Some(swap_phase::LANDED)
        );
        // Launching the installed exe itself runs normally.
        write_journal_at(&exe, &journal).unwrap();
        assert!(matches!(recover_anchor(&exe, &exe), Some(Recovery::Run)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_lock_breaks_after_short_window() {
        // Kill between lock create and token write: the empty
        // file must not strand updates for the full stale
        // window, but a just-created empty lock (holder mid
        // write) is never broken.
        let dir = temp_dir("emptylock");
        let exe = dir.join("Airo.exe");
        let path = beside(&exe, "airo-update.lock");
        std::fs::write(&path, b"").unwrap();
        assert!(acquire_lock(&exe).is_none(), "fresh empty lock held");
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(
            std::time::UNIX_EPOCH
                + Duration::from_secs(
                    unix_now_secs() - crate::core::update::UPDATE_LOCK_EMPTY_STALE_SECS - 30,
                ),
        )
        .unwrap();
        drop(file);
        let lock = acquire_lock(&exe).expect("aged empty lock broken");
        drop(lock);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirm_corrupt_journal_clears_own_block_only() {
        // A corrupt journal's salvaged block naming the
        // healthy running version must not stay; a block
        // naming another version is the only record and stays.
        let dir = temp_dir("confirmcorrupt");
        let exe = dir.join("Airo.exe");
        std::fs::write(&exe, pe_bytes(600_000, 1)).unwrap();
        std::fs::write(
            journal_path(&exe),
            "airo update journal\nexe zz\nblocked 0.5.0\n",
        )
        .unwrap();
        assert!(confirm_healthy_at(&exe, "0.5.0"));
        assert_eq!(blocked_version_at(&exe), "", "own block cleared");
        std::fs::write(
            journal_path(&exe),
            "airo update journal\nexe zz\nblocked 0.4.9\n",
        )
        .unwrap();
        assert!(confirm_healthy_at(&exe, "0.5.0"));
        assert_eq!(blocked_version_at(&exe), "0.4.9", "other block kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
