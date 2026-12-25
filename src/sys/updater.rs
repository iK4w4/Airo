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
    canonical_version, checksum_preflight, effective_attempts, install_guard, launch_action,
    offer_fresh, parse_attempt_marker, parse_new_exe_marker, parse_release_json,
    parse_release_list_json, parse_version, parse_waiting_offer, recovery_action,
    sanitize_retry_after, serialize_attempt_marker, serialize_new_exe_marker,
    serialize_waiting_offer, swap_phase, verify_download_parts, versions_equal, AttemptMarker,
    Journal, LaunchAction, NewExeMarker, RecoveryAction, Release, WaitingOffer, MAX_EXE_BYTES,
    RELEASES_API, RELEASES_LIST_API, STAGED_MAX_AGE_SECS, UPDATED_ARG,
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
/// disk, best effort: Windows allows FlushFileBuffers on a
/// directory handle opened with backup semantics.
fn sync_dir(dir: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    if let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
    {
        let _ = f.sync_all();
    }
}

fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent() {
        sync_dir(dir);
    }
}

/// One line in airo.log beside the exe, same shape and
/// rotation as the store's log. Update failures that used to
/// vanish (a journal write, an attempt count) land here.
fn log_update(exe: &Path, msg: &str) {
    let path = beside(exe, "airo.log");
    if on_disk(&path) == OnDisk::PlainFile
        && std::fs::symlink_metadata(&path).is_ok_and(|m| m.len() > crate::core::config::LOG_LIMIT)
    {
        persist::rotate_log(&path, &beside(exe, "airo.log.1"));
    }
    let stamp = crate::core::fmt::utc_stamp(unix_now_secs());
    let _ = persist::append_plain(&path, format!("{stamp}Z {msg}\n").as_bytes());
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
    let bytes = match persist::read_capped(&path, 64 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalRead::Missing,
        // Oversize is corrupt, not transient: a journal past
        // the cap will never become readable, and treating it
        // as transient stranded every update decision forever.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            if on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path);
                log_update(exe, "update journal was oversize; quarantined");
            }
            return JournalRead::Corrupt;
        }
        Err(_) => return JournalRead::Transient,
    };
    match std::str::from_utf8(&bytes).ok().and_then(Journal::parse) {
        Some(j) => JournalRead::Ok(j),
        None => {
            // Only parse-corrupt plain files are quarantined,
            // stepping over blocked names (a dangling symlink
            // or directory at .corrupt must not strand it).
            if on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path);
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

fn quarantine(path: &Path) {
    for n in 0..100u32 {
        let mut dest = path.as_os_str().to_os_string();
        if n == 0 {
            dest.push(".corrupt");
        } else {
            dest.push(format!(".corrupt{n}"));
        }
        let dest = PathBuf::from(dest);
        if !lexists(&dest) && std::fs::rename(path, &dest).is_ok() {
            sync_parent(path);
            return;
        }
    }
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
    sync_parent(&path);
    Ok(())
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
    if gone {
        sync_parent(&path);
    }
    gone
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
    let bytes = match persist::read_capped(&path, 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log_update(exe, &format!("update attempt marker unreadable: {e}"));
            if e.kind() == std::io::ErrorKind::InvalidData && on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path);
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
                quarantine(&path);
                log_update(exe, "update attempt marker was corrupt; quarantined");
            }
            None
        }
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
    sync_parent(&path);
    Ok(())
}

fn clear_attempt_marker(exe: &Path) -> bool {
    let path = attempt_marker_path(exe);
    let gone = std::fs::remove_file(&path).is_ok() || !lexists(&path);
    if gone {
        sync_parent(&path);
    }
    gone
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
    let bytes = persist::read_capped(&path, 1024).ok()?;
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
    sync_parent(&path);
    Ok(())
}

fn clear_new_marker(exe: &Path) {
    let path = new_marker_path(exe);
    if std::fs::remove_file(&path).is_ok() {
        sync_parent(&path);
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
        Ok(()) => sync_parent(&path),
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
    let bytes = match persist::read_capped(&path, 256 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log_update(&exe, &format!("saved update offer unreadable: {e}"));
            if e.kind() == std::io::ErrorKind::InvalidData && on_disk(&path) == OnDisk::PlainFile {
                quarantine(&path);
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
                quarantine(&path);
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
        sync_parent(&path);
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
    match persist::read_capped(&old_marker_path(exe), 1024) {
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
    sync_parent(&path);
    Ok(())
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
    heartbeat: Option<std::thread::JoinHandle<()>>,
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        self.stop_heartbeat.store(true, Ordering::Relaxed);
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
        let ours = persist::read_capped(&self.path, 1024)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .is_some_and(|t| t.trim() == self.token);
        if ours {
            let _ = std::fs::remove_file(&self.path);
            sync_parent(&self.path);
        }
    }
}

/// Refresh the lock's mtime, only while the token in it is
/// still ours. False means the lock is no longer ours and
/// must not be touched again.
fn touch_lock(path: &Path, token: &str) -> bool {
    let ours = persist::read_capped(path, 1024)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .is_some_and(|t| t.trim() == token);
    if !ours {
        return false;
    }
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(mut file) => {
            let _ = file.set_len(0);
            let _ = write!(file, "{token}");
            let _ = file.sync_all();
            true
        }
        Err(_) => false,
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
                let _ = write!(file, "{token}");
                let _ = file.sync_all();
                drop(file);
                sync_parent(&path);
                let stop_heartbeat = std::sync::Arc::new(AtomicBool::new(false));
                let heartbeat = {
                    let stop = stop_heartbeat.clone();
                    let path = path.clone();
                    let token = token.clone();
                    std::thread::spawn(move || {
                        // Refresh well inside the stale window,
                        // sleeping in slices so Drop joins fast.
                        let mut waited_ms = 0u64;
                        while !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                            waited_ms += 100;
                            if waited_ms >= 30_000 {
                                waited_ms = 0;
                                if !touch_lock(&path, &token) {
                                    return;
                                }
                            }
                        }
                    })
                };
                return Some(UpdateLock {
                    path,
                    token,
                    stop_heartbeat,
                    heartbeat: Some(heartbeat),
                });
            }
            Err(_) => {
                // Stale lock from a crashed holder: break it
                // only when it is a plain file and plainly old
                // (a live holder's heartbeat keeps it fresh),
                // by renaming it aside first — exactly one
                // breaker wins the rename, the rest see the
                // fresh lock and back off.
                let stale = on_disk(&path) == OnDisk::PlainFile
                    && std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() > 180);
                if !stale {
                    return None;
                }
                let trash = beside(
                    exe,
                    &format!("airo-update.lock.stale-{}", std::process::id()),
                );
                if std::fs::rename(&path, &trash).is_err() {
                    return None;
                }
                let _ = std::fs::remove_file(&trash);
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

/// Fetch the release this copy may be offered: `latest` for a
/// stable copy, the list for a prerelease copy (latest never
/// names a prerelease).
pub fn check_latest(
    cancel: &AtomicBool,
    blocked_version: &str,
    dismissed_version: &str,
) -> Result<Release, String> {
    let current = current_version();
    let is_pre = parse_version(current).is_some_and(|(_, pre)| pre);
    let url = if is_pre {
        RELEASES_LIST_API
    } else {
        RELEASES_API
    };
    let mut body: Vec<u8> = Vec::new();
    let outcome = fetch_allowed(
        url,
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
    if is_pre {
        parse_release_list_json(&text, current, blocked_version, dismissed_version)
    } else {
        parse_release_json(&text)
    }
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
                sync_parent(&new);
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
/// whole exe in memory.
fn verify_file(path: &Path, sha256: &str, size: u64) -> Result<(), String> {
    let file = std::fs::File::open(path)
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

pub fn download_and_stage(
    release: &Release,
    dismissed_version: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Staged, UpdateFailure> {
    install_guard(
        release,
        current_version(),
        &blocked_version(),
        dismissed_version,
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
        sync_dir(&dir);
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
/// not fail the whole update.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..4 {
        match std::fs::rename(from, to) {
            Ok(()) => {
                sync_parent(to);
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
        std::fs::File::open(from).map_err(|e| format!("could not read {}: {e}", from.display()))?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("could not write {}: {e}", to.display()))?;
    let result = (|| -> Result<(), String> {
        let copied = std::io::copy(&mut src, &mut dst)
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
    sync_parent(to);
    if let Err(e) = verify_file(to, sha256, size) {
        let _ = std::fs::remove_file(to);
        sync_parent(to);
        return Err(e);
    }
    Ok(())
}

/// Pre-stage the verified download beside the exe as
/// Airo-new.exe, with the ownership marker written before the
/// copy lands so a crash at any point leaves a proven-ours
/// file the sweep can remove. An existing file there is
/// reused when it already matches the expected hash, replaced
/// when the marker proves an older staged copy is ours, and
/// otherwise never overwritten.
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
            sync_parent(&new);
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

/// Swap a staged, verified update in and write the pending
/// journal. Returns the exe to spawn. Called on the shutdown
/// path, after settings/usage are saved, the engine has
/// handed its packets back and tweaks are restored, so a
/// failure here leaves a whole old Airo to reopen. A
/// transient failure keeps the staged copy for a retry.
pub fn install_staged(staged: &Staged) -> Result<PathBuf, String> {
    let exe = exe_path().ok_or("could not find this program's own file")?;
    let _lock = acquire_lock(&exe)
        .ok_or("another Airo copy is updating right now; wait for it to finish, then retry")?;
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
    if lexists(&old) {
        std::fs::remove_file(&old)
            .map_err(|e| format!("could not remove the previous update copy: {e}"))?;
        sync_parent(&old);
    }
    // Marker first: a crash after the rename still proves the
    // .old file is ours.
    write_old_marker(&exe)?;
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
    journal.swap = swap_phase::PREPARED;
    write_journal_retry(&exe, &journal)?;
    // From here a crash is recoverable from the journal.
    journal.swap = swap_phase::SWAPPING;
    write_journal_retry(&exe, &journal)?;
    // A fresh attempt cycle: the old count (and a block the
    // journal now carries) must not count against this swap.
    clear_attempt_marker_if_carried(&exe, &journal.blocked_version);

    let abort = |journal: &Journal, message: String| -> String {
        // Swap refused or undone: the journal must not count
        // attempts against the old exe. The staged copies are
        // kept for a retry; the startup sweep cleans them if
        // no retry comes.
        let mut kept = journal.clone();
        kept.pending = false;
        kept.swap = swap_phase::PREPARED;
        if let Err(e) = write_journal_retry(&exe, &kept) {
            log_update(&exe, &format!("update abort journal write failed: {e}"));
        }
        message
    };

    if let Err(e) = rename_retry(&exe, &old) {
        if !ours {
            let _ = std::fs::remove_file(old_marker_path(&exe));
        }
        return Err(abort(
            &journal,
            format!(
                "could not move the current exe aside ({e}). The current Airo was not replaced"
            ),
        ));
    }
    // The gap: no exe at the exe path until the next rename
    // lands. Everything it needs is already beside it.
    let landed = rename_retry(&new, &exe)
        .map_err(|e| e.to_string())
        .or_else(|_| {
            // Rename refused (sharing): copy instead, synced and
            // verified before it counts as landed.
            copy_verified(&new, &exe, &staged.sha256, staged.size)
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
                let _ = std::fs::remove_file(old_marker_path(&exe));
                abort(
                    &journal,
                    format!("could not install the new exe, original restored: {e}"),
                )
            }
            Err(restore) => format!(
                "could not install the new exe ({e}) and could not restore the original ({restore}); the previous exe is at {} and the new one at {} - rename one of them back to {}",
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
    // The download staging copy has served its purpose.
    discard_staged(staged);
    if lexists(&new) {
        // Copy-fallback path left the pre-staged copy behind.
        let _ = std::fs::remove_file(&new);
        sync_parent(&new);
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

pub fn recover_interrupted_swap() -> Recovery {
    let Some(current) = exe_path() else {
        return Recovery::Run;
    };
    // Candidate journal locations: beside this exe, and one
    // folder up (launched from the Airo-update staging folder).
    let mut candidates = vec![current.clone()];
    if let Some(parent) = current.parent().and_then(|p| p.parent()) {
        candidates.push(parent.join("Airo.exe"));
    }
    for exe in candidates {
        let Some(journal) = read_journal_at(&exe) else {
            continue;
        };
        if !journal.applies_to(&exe.to_string_lossy()) {
            continue;
        }
        let staged = if journal.staged_path.is_empty() {
            new_exe_path(&exe)
        } else {
            PathBuf::from(&journal.staged_path)
        };
        let exe_exists = on_disk(&exe) == OnDisk::PlainFile;
        let action = recovery_action(
            Some(&journal),
            exe_exists,
            exe_exists && file_matches(&exe, &journal.staged_sha256, journal.staged_size),
            file_matches(&staged, &journal.staged_sha256, journal.staged_size),
            marker_is_ours(&exe) && lexists(&old_exe_path(&exe)),
        );
        match action {
            RecoveryAction::None => continue,
            RecoveryAction::MarkLanded => {
                if let Some(_lock) = acquire_lock(&exe) {
                    if let Some(mut fresh) = read_journal_at(&exe) {
                        fresh.swap = swap_phase::LANDED;
                        if let Err(e) = write_journal_retry(&exe, &fresh) {
                            log_update(&exe, &format!("update recovery journal write failed: {e}"));
                        }
                    }
                }
                return Recovery::Run;
            }
            RecoveryAction::InstallStaged => {
                let Some(_lock) = acquire_lock(&exe) else {
                    return Recovery::Run;
                };
                // A dangling link at the exe path is stepped
                // over; a plain file would have been exe_exists.
                if lexists(&exe) && on_disk(&exe) == OnDisk::Link {
                    let _ = std::fs::remove_file(&exe);
                }
                let moved = rename_retry(&staged, &exe)
                    .map_err(|e| e.to_string())
                    .or_else(|_| {
                        copy_verified(&staged, &exe, &journal.staged_sha256, journal.staged_size)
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
                        return if paths_match(&current, &exe) {
                            Recovery::Run
                        } else {
                            Recovery::Relaunch(exe)
                        };
                    }
                    Err(e) => {
                        return Recovery::Stranded(format!(
                            "Airo's update was interrupted and the new exe could not be put in place ({e}). The previous exe is at {} and the new one at {}; rename one of them to {} and open it.",
                            old_exe_path(&exe).display(),
                            staged.display(),
                            exe.display()
                        ));
                    }
                }
            }
            RecoveryAction::RestoreOld => {
                let Some(_lock) = acquire_lock(&exe) else {
                    return Recovery::Run;
                };
                if lexists(&exe) && on_disk(&exe) == OnDisk::Link {
                    let _ = std::fs::remove_file(&exe);
                }
                match rename_retry(&old_exe_path(&exe), &exe) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(old_marker_path(&exe));
                        let mut fresh = journal.clone();
                        fresh.pending = false;
                        fresh.swap = swap_phase::PREPARED;
                        if let Err(e) = write_journal_retry(&exe, &fresh) {
                            log_update(&exe, &format!("update recovery journal write failed: {e}"));
                        }
                        return if paths_match(&current, &exe) {
                            Recovery::Run
                        } else {
                            Recovery::Relaunch(exe)
                        };
                    }
                    Err(e) => {
                        return Recovery::Stranded(format!(
                            "Airo's update was interrupted and the previous exe could not be put back ({e}). It is at {}; rename it to {} and open it.",
                            old_exe_path(&exe).display(),
                            exe.display()
                        ));
                    }
                }
            }
            RecoveryAction::Stranded => {
                return Recovery::Stranded(format!(
                    "Airo's update was interrupted and no verified exe could be put back at {}. Download Airo.exe again into this folder; your settings beside it are untouched.",
                    exe.display()
                ));
            }
        }
    }
    Recovery::Run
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
        Ok(()) => clear_attempt_marker_if_carried(exe, &journal.blocked_version),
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
            journal.pending = false;
            let recorded = if journal.blocked_version.is_empty() {
                clear_journal_at(&exe)
            } else {
                write_journal_retry(&exe, &journal).is_ok()
            };
            if recorded {
                cleanup_old(&exe);
                clear_attempt_marker_if_carried(&exe, &journal.blocked_version);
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
                return LaunchGate::Run;
            }
            let marker = AttemptMarker {
                version: journal.to_version.clone(),
                attempts: journal.attempts,
                blocked: false,
            };
            match write_attempt_marker(&exe, &marker) {
                Ok(()) => LaunchGate::Run,
                Err(e) => {
                    log_update(&exe, &format!("update attempt marker write failed: {e}"));
                    // Neither record can persist the count and
                    // we hold the lock: treat this start as
                    // unproven and roll back now, instead of
                    // crashing and recounting from zero forever.
                    if lock.is_some() && rollback_to_old(&exe) {
                        journal.pending = false;
                        journal.confirmed = false;
                        journal.attempts = 0;
                        journal.swap = swap_phase::PREPARED;
                        journal.blocked_version = canonical_version(&journal.to_version)
                            .unwrap_or_else(|| journal.to_version.clone());
                        record_blocked(&exe, &journal);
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
            if rollback_to_old(&exe) {
                journal.pending = false;
                journal.confirmed = false;
                journal.attempts = 0;
                journal.swap = swap_phase::PREPARED;
                journal.blocked_version = blocked;
                record_blocked(&exe, &journal);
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

/// Restore .old as the exe. Ownership first: an unmarked
/// .old is the user's own file and is never moved. The
/// failed exe is kept as .failed, never deleted blind;
/// blocked names (dangling links included) are stepped over.
fn rollback_to_old(exe: &Path) -> bool {
    let old = old_exe_path(exe);
    if !marker_is_ours(exe) || !lexists(&old) {
        return false;
    }
    let mut failed = None;
    for n in 1..1000u32 {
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
        return false;
    };
    if rename_retry(exe, &failed).is_err() {
        return false;
    }
    if rename_retry(&old, exe).is_err() {
        let _ = rename_retry(&failed, exe);
        return false;
    }
    let _ = std::fs::remove_file(old_marker_path(exe));
    sync_parent(exe);
    true
}

fn cleanup_old(exe: &Path) {
    if !marker_is_ours(exe) {
        return;
    }
    let old = old_exe_path(exe);
    // Marker goes only once the old exe is actually gone, so
    // a failed delete never orphans an unmarked .old.
    if !lexists(&old) || std::fs::remove_file(&old).is_ok() {
        let _ = std::fs::remove_file(old_marker_path(exe));
        sync_parent(exe);
    }
}

/// The new copy reached a healthy start (window painted,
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
    let Some(_lock) = acquire_lock(&exe) else {
        return false;
    };
    let Some(mut journal) = read_journal_at(&exe) else {
        return true; // Nothing pending to confirm.
    };
    if !journal.pending || !journal.applies_to(&exe.to_string_lossy()) {
        return true;
    }
    if !versions_equal(current_version(), &journal.to_version) {
        return true; // Not the new copy; nothing to confirm.
    }
    journal.pending = false;
    journal.confirmed = true;
    journal.attempts = 0;
    journal.swap = swap_phase::LANDED;
    let recorded = if journal.blocked_version.is_empty() {
        clear_journal_at(&exe)
    } else {
        write_journal_retry(&exe, &journal).is_ok()
    };
    if recorded {
        cleanup_old(&exe);
        clear_attempt_marker_if_carried(&exe, &journal.blocked_version);
    } else {
        log_update(&exe, "healthy update confirmation could not be recorded");
    }
    recorded
}

/// Spawn the freshly installed (or restored) exe. The
/// argument tells it to wait for this copy's single-instance
/// lock instead of signalling it and exiting.
pub fn relaunch(exe: &Path) -> Result<(), String> {
    std::process::Command::new(exe)
        .arg(UPDATED_ARG)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not reopen Airo: {e}"))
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
        assert!(touch_lock(&path, "123-456-0"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "123-456-0");
        assert!(!touch_lock(&path, "999-456-0"), "not ours, untouched");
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
}
