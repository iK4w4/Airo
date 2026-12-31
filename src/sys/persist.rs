//! Portable persistence beside the exe: atomic writes, a small
//! rotating log, a writability probe (startup, re-probed
//! for diagnostics), and
//! the config recovery rules.
//!
//! Config contract: a file that cannot be read as a config is
//! copied aside as airo.cfg.bak before anything overwrites it,
//! and a config this build only partly understands keeps the
//! lines it did not understand. Rules are never lost silently.

use std::fs;
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{lock, on_disk};
use crate::core::config::OnDisk;

/// Read a whole file, but never more than `limit` bytes into
/// memory: one byte past the limit is an error, not a
/// truncated read. State files beside the exe are writable by
/// unelevated software and read back elevated, so their size
/// is not trusted (core::config::STATE_FILE_LIMIT). The error
/// is never NotFound, so callers treat oversize exactly like
/// unreadable: saves blocked, file untouched.
pub fn read_capped(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    // Never read through a link: a symlink or hard link
    // planted at a state name must not make elevated Airo
    // read (and then copy aside, or obey) a file only its
    // rights can reach. A link reads as Failed — never
    // NotFound — so saves stay blocked and both the entry
    // and its target stay untouched.
    if !crate::core::config::state_read_allowed(on_disk(path)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "state file is a link, not a plain file",
        ));
    }
    let mut buf = Vec::new();
    fs::File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)?;
    if crate::core::config::capped_read_ok(buf.len() as u64, limit) {
        Ok(buf)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file is larger than Airo will read",
        ))
    }
}

fn read_state(path: &Path) -> std::io::Result<Vec<u8>> {
    read_capped(path, crate::core::config::STATE_FILE_LIMIT)
}

pub struct Store {
    dir: PathBuf,
    /// False when the exe's own folder could not be learned:
    /// `dir` is then a placeholder, and nothing may be read,
    /// written or deleted through it — the working directory
    /// an elevated process inherited is not Airo's folder,
    /// and a config planted there must never be obeyed.
    dir_known: bool,
    pub writable: bool,
    /// Last diagnostics re-probe (Unix seconds, 0 = never)
    /// and its result: `writable` is the startup answer the
    /// write gate uses, but a folder that turned read-only
    /// (or writable) since then made the diagnostics report
    /// claim the startup state forever.
    probe_at: std::sync::atomic::AtomicU64,
    probe_result: std::sync::atomic::AtomicBool,
    /// Last restore-point sequence this run stamped, so the
    /// next stamp advances past it even if both copies were
    /// deleted in between (see write_anywhere).
    last_seq: std::sync::atomic::AtomicU64,
    /// One writer at a time: two threads saving at once shared one
    /// temp file and could rename a half-written one into place.
    write: Mutex<()>,
    /// Lines of airo.cfg this build did not understand, kept so
    /// they are written back untouched.
    pub unknown: Mutex<Vec<String>>,
    /// Set when airo.cfg existed but could not be read at
    /// startup: saves stay blocked this run so the defaults
    /// in memory never overwrite the unread rules.
    config_unreadable: std::sync::atomic::AtomicBool,
    /// Same guard for airo-usage.txt: an unreadable history
    /// must not be overwritten by the fresh one in memory.
    usage_unreadable: std::sync::atomic::AtomicBool,
}

impl Store {
    pub fn new() -> Self {
        let found = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));
        let dir_known = found.is_some();
        let dir = found.unwrap_or_else(|| PathBuf::from("."));
        let writable = dir_known && probe(&dir);
        Self {
            dir,
            dir_known,
            writable,
            probe_at: std::sync::atomic::AtomicU64::new(0),
            probe_result: std::sync::atomic::AtomicBool::new(writable),
            last_seq: std::sync::atomic::AtomicU64::new(0),
            write: Mutex::new(()),
            unknown: Mutex::new(Vec::new()),
            config_unreadable: std::sync::atomic::AtomicBool::new(false),
            usage_unreadable: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Writability as of now, for the diagnostics report:
    /// re-probed, throttled to once per five seconds (the
    /// report rebuilds on every snapshot while its view is
    /// open, and a probe is a file created and deleted
    /// beside the exe). The write gate keeps the startup
    /// answer; this only stops the report lying about a
    /// folder whose state changed since launch.
    pub fn writable_now(&self) -> bool {
        use std::sync::atomic::Ordering;
        if !self.dir_known {
            return false;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let fresh = |at: u64| at != 0 && now.saturating_sub(at) < 5;
        if now != 0 && fresh(self.probe_at.load(Ordering::Relaxed)) {
            return self.probe_result.load(Ordering::Relaxed);
        }
        // Under the write lock: two probes (or a probe and a
        // save) stepping over each other's scratch names
        // could read a writable folder as read-only.
        let _g = lock(&self.write);
        if now != 0 && fresh(self.probe_at.load(Ordering::Relaxed)) {
            return self.probe_result.load(Ordering::Relaxed);
        }
        let ok = probe(&self.dir);
        if now != 0 {
            self.probe_result.store(ok, Ordering::Relaxed);
            self.probe_at.store(now, Ordering::Relaxed);
        }
        ok
    }

    /// tmp + flush + rename: a crash never leaves half a file.
    pub fn write(&self, name: &str, data: &str) -> Result<(), String> {
        self.write_bytes(name, data.as_bytes())
    }

    fn write_bytes(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if !self.writable {
            return Err("folder is read-only".into());
        }
        let _g = lock(&self.write);
        write_atomic(&self.path(&format!("{name}.tmp")), &self.path(name), data)
    }

    /// Copy a file aside before it is replaced, so a bad config
    /// is recoverable. One backup is kept, but it is always the
    /// file about to be replaced: an older .bak must not stop a
    /// later corrupt config from being backed up before the
    /// next save overwrites it.
    /// True when the copy aside exists afterwards (or there
    /// was nothing to copy). False means the original is the
    /// only copy: callers must not save over it this run.
    pub fn backup(&self, name: &str) -> bool {
        if !self.dir_known {
            return false;
        }
        let src = self.path(name);
        let dst = self.path(&format!("{name}.bak"));
        match on_disk(&src) {
            OnDisk::Missing => return true,
            OnDisk::PlainFile => {}
            // A link's target is never copied beside the exe;
            // the original is the only copy Airo may touch,
            // so the caller blocks saves over it.
            _ => return false,
        }
        if dst.exists() {
            let same = match (read_state(&src), read_state(&dst)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if same {
                return true;
            }
        }
        // Through the same tmp + flush + rename as every other
        // save: fs::copy overwrites the destination in place, so
        // a power cut mid-copy left a truncated .bak — and the
        // next save then erased the config it was backing up.
        // Bytes, not text: a corrupt config may not be UTF-8.
        match read_state(&src) {
            Ok(bytes) => self.write_bytes(&format!("{name}.bak"), &bytes).is_ok(),
            // Gone between the check and the read: nothing
            // left to preserve. Any other failure keeps the
            // original untouchable.
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }

    /// Write a restore-point file to whichever home takes
    /// it, stamped with a sequence past every copy already
    /// there (core::config::restore_seq): freshness used to
    /// be mtime alone, so a stale exe-folder copy with a
    /// newer clock beat the fallback truth. Whichever copy
    /// loses is removed best-effort, so only the stamped
    /// truth remains when removal is possible at all.
    pub fn write_anywhere(&self, name: &str, data: &str) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        // Rank against what is actually on disk, not just
        // what this run stamped: a copy from a previous run
        // may carry the higher sequence.
        let seq_of = |p: &Path| {
            read_state(p)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .map(|t| crate::core::config::restore_seq(&t).0)
                .unwrap_or(0)
        };
        let mut seen = if self.dir_known {
            seq_of(&self.path(name))
        } else {
            0
        };
        if let Some(d) = fallback_dir() {
            seen = seen.max(seq_of(&d.join(name)));
        }
        let seq = seen
            .max(self.last_seq.load(Ordering::Relaxed))
            .saturating_add(1);
        let stamped = format!("seq {seq}\n{data}");
        // The exe folder can BE the fallback folder
        // (%LOCALAPPDATA%\Airo): then the "stale copy in the
        // other home" is the file just written, and deleting
        // it left no restore point at all.
        let same_home = |d: &Path| {
            self.dir_known
                && crate::core::config::same_dir(&self.dir.to_string_lossy(), &d.to_string_lossy())
        };
        match self.write(name, &stamped) {
            Ok(()) => {
                self.last_seq.store(seq, Ordering::Relaxed);
                // The exe-folder copy is now the truth; a stale
                // fallback must not resurrect ancient restore
                // points if the exe copy is later deleted.
                if let Some(d) = fallback_dir() {
                    if !same_home(&d) && fs::remove_file(d.join(name)).is_ok() {
                        sync_dir(&d);
                    }
                }
                Ok(())
            }
            Err(e) => {
                let d = fallback_dir().ok_or(e)?;
                write_atomic(
                    &d.join(format!("{name}.tmp")),
                    &d.join(name),
                    stamped.as_bytes(),
                )?;
                self.last_seq.store(seq, Ordering::Relaxed);
                // The fallback copy is now the truth; the
                // stale exe-folder copy goes too when it can,
                // and the sequence outranks it when it cannot.
                if self.dir_known && !same_home(&d) && fs::remove_file(self.path(name)).is_ok() {
                    sync_dir(&self.dir);
                }
                Ok(())
            }
        }
    }

    /// Read a restore-point file from either home, newest
    /// copy first, and say whether a copy existed but could
    /// not be read. That second answer matters: collapsing
    /// unreadable into missing let the next persist delete
    /// or replace the only record of a tweak still applied.
    pub fn read_anywhere_state(&self, name: &str) -> (Option<String>, bool) {
        use crate::core::config::Read;
        fn copy(p: &Path) -> Read {
            match read_state(p) {
                Ok(b) if std::str::from_utf8(&b).is_ok() => Read::Bytes(b),
                Ok(_) => Read::Failed,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::Missing,
                Err(_) => Read::Failed,
            }
        }
        // Newest copy wins: the exe folder may have been writable
        // once (old snapshots there) and read-only later (new
        // snapshots in the fallback). Preferring the exe folder
        // unconditionally healed from stale restore points, and
        // ranking by mtime alone let a stale copy with a newer
        // clock win — the stamped sequence ranks first now,
        // mtime only breaks ties between unstamped copies.
        let here = self.path(name);
        let there = fallback_dir().map(|d| d.join(name));
        let mtime = |p: &Path| fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
        // An unknown exe folder reads as Failed, never as
        // the working directory's file: the fallback copy
        // still heals, and saving stays blocked.
        let here_read = if self.dir_known {
            copy(&here)
        } else {
            Read::Failed
        };
        let there_read = there.as_deref().map(copy).unwrap_or(Read::Missing);
        let blocked = crate::core::config::restore_save_blocked(&here_read, &there_read);
        // The stamp is persist's own bookkeeping: strip it
        // here so callers only ever see the restore points.
        let text = |r: &Read| match r {
            Read::Bytes(b) => String::from_utf8(b.clone())
                .ok()
                .map(|t| crate::core::config::restore_seq(&t).1.to_string()),
            _ => None,
        };
        let seq = |r: &Read| match r {
            Read::Bytes(b) => std::str::from_utf8(b)
                .map(|t| crate::core::config::restore_seq(t).0)
                .unwrap_or(0),
            _ => 0,
        };
        let fallback_newer = crate::core::config::fallback_copy_newer(
            seq(&here_read),
            seq(&there_read),
            if self.dir_known { mtime(&here) } else { None },
            there.as_deref().and_then(mtime),
        );
        let found = if fallback_newer {
            text(&there_read).or_else(|| text(&here_read))
        } else {
            text(&here_read).or_else(|| text(&there_read))
        };
        (found, blocked)
    }

    pub fn remove_anywhere(&self, name: &str) {
        // Dir-sync both folders: without it a power cut can
        // resurrect a deleted restore point, and the next
        // launch heal would re-restore over manual changes.
        if self.dir_known && fs::remove_file(self.path(name)).is_ok() {
            sync_dir(&self.dir);
        }
        if let Some(d) = fallback_dir() {
            if fs::remove_file(d.join(name)).is_ok() {
                sync_dir(&d);
            }
        }
    }

    pub fn log_line(&self, msg: &str) {
        if !self.writable {
            return;
        }
        append_log_line(&self.path("airo.log"), msg);
    }
}

/// The one lock every airo.log writer shares. The store and
/// the updater each rotated and appended under their own
/// lock (or none), so two writers could rotate the same
/// log at once and lose or interleave lines. Any writer of
/// airo.log goes through append_log_line (or holds this
/// guard across its own rotate + append).
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_guard() -> std::sync::MutexGuard<'static, ()> {
    lock(&LOG_LOCK)
}

/// One stamped line in the log at `path`, rotating first
/// when it is past the limit — rotate and append under the
/// shared lock, so no second writer can rotate between
/// them. The older copy is `path` with ".1" appended to
/// its file name (airo.log -> airo.log.1).
pub fn append_log_line(path: &Path, msg: &str) {
    let _g = log_guard();
    if on_disk(path) == OnDisk::PlainFile {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.len() > crate::core::config::LOG_LIMIT {
                let older = path.with_file_name(format!(
                    "{}.1",
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ));
                rotate_log(path, &older);
            }
        }
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stamp = crate::core::fmt::utc_stamp(stamp);
    // One entry, one line: OS and server error text carries
    // CRLF, and a raw newline inside a message would forge
    // extra log lines under a real stamp. Same flattening
    // the diagnostics report applies to its fields.
    let msg = crate::core::diag::one_line(msg);
    let _ = append_plain(path, format!("{stamp}Z {msg}\n").as_bytes());
}

/// Fallback copies for files that MUST survive (the tweak
/// restore points): when the exe folder is read-only they
/// live in the local app-data folder's Airo folder instead.
/// A tweak whose snapshot could not be saved anywhere would
/// be unrecoverable after a crash — applied forever, with no
/// record it was ever Airo's.
///
/// The base comes from SHGetKnownFolderPath, never the
/// LOCALAPPDATA environment variable: Airo runs elevated, and
/// an environment it inherited (junction, UNC share, relative
/// path) must not choose where elevated writes land. The
/// answer must be a plain local drive path, and the Airo
/// component itself must be a plain folder: a junction or
/// file planted there is refused and left untouched, so the
/// fallback is simply unavailable until it is removed.
fn fallback_dir() -> Option<PathBuf> {
    let d = local_app_data()?.join("Airo");
    match on_disk(&d) {
        OnDisk::PlainDir => Some(d),
        OnDisk::Missing => {
            let _ = fs::create_dir(&d);
            // Re-check after creating: what is there now is
            // what writes would land in.
            if on_disk(&d) == OnDisk::PlainDir {
                Some(d)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn local_app_data() -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};
    unsafe {
        let mut raw: *mut u16 = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut raw);
        if hr < 0 || raw.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
        CoTaskMemFree(raw as *const _);
        if crate::core::config::is_local_absolute_path(&text) {
            Some(PathBuf::from(text))
        } else {
            None
        }
    }
}

/// Move a full log aside to `older`, stepping over blocked
/// names: a directory (or link) planted at airo.log.1 used
/// to make every rename fail and the log grew without bound.
/// Scratch candidates are tried in order, renaming only onto
/// a missing or plain-file name (never through a link); when
/// every candidate is blocked the log is truncated in place
/// as a last resort, so growth is bounded either way. A log
/// that is itself a link needs no rotation: append_plain
/// replaces the entry. True when the log no longer holds
/// its old contents at `path`.
pub fn rotate_log(path: &Path, older: &Path) -> bool {
    if on_disk(path) != OnDisk::PlainFile {
        return true;
    }
    let older_name = older
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for candidate in crate::core::config::log_rotation_candidates(&older_name) {
        let target = older.with_file_name(candidate);
        if matches!(on_disk(&target), OnDisk::Missing | OnDisk::PlainFile)
            && fs::rename(path, &target).is_ok()
        {
            return true;
        }
    }
    if on_disk(path) == OnDisk::PlainFile
        && fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .is_ok()
    {
        return true;
    }
    fs::remove_file(path).is_ok()
}

/// Append to a plain file only: a link at the path — symlink,
/// junction or hard link (on_disk counts a file with more
/// than one name as a link) — is removed itself (its target
/// untouched) and a fresh file takes its place, so a planted
/// link cannot redirect the log into a file Airo's elevated
/// rights can reach but the planter cannot. A directory or
/// anything else is refused.
pub fn append_plain(path: &Path, data: &[u8]) -> Result<(), String> {
    use crate::core::config::{append_step, AppendStep};
    match append_step(on_disk(path)) {
        AppendStep::Append => {}
        AppendStep::RemoveLinkThenAppend => {
            fs::remove_file(path).map_err(|e| format!("remove linked {}: {e}", path.display()))?;
        }
        AppendStep::Refuse => return Err(format!("{} is not a file", path.display())),
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    f.write_all(data).map_err(|e| e.to_string())
}

/// Flush a directory entry change (rename/create/remove)
/// toward disk, best effort: Windows allows FlushFileBuffers
/// on a directory handle opened with backup semantics. The
/// updater already synced its renames this way; the atomic
/// save synced the file but not the folder, so a power cut
/// could roll the rename back and resurrect the old state
/// file (or lose the new one) however durable its bytes were.
pub(crate) fn sync_dir(dir: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    // Write access, like the updater's sync: FlushFileBuffers
    // on a read-only directory handle fails access-denied
    // every time, so the old read open synced nothing and
    // the swallowed error hid it completely.
    if let Ok(f) = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
    {
        let _ = f.sync_all();
    }
}

/// Write `data` to `tmp`, flush it to disk, then rename over
/// `final_p` and sync the folder. The handle is dropped
/// before the rename, and a failed step removes the temp
/// file so no half-written copy is left beside the real one.
pub(crate) fn write_atomic(tmp: &Path, final_p: &Path, data: &[u8]) -> Result<(), String> {
    // create_new after removing any leftover temp: File::create
    // truncated whatever a planted link (or hard link) at the
    // temp name pointed at, and create_new refuses any
    // existing entry, dangling symlink included, so the temp
    // is guaranteed new. A name the cleanup cannot clear (a
    // directory sitting at airo.cfg.tmp) is stepped over for
    // the next scratch name instead of failing every save;
    // any other refusal (permission, full disk) is the real
    // answer and is returned at once.
    let dir = tmp.parent().unwrap_or_else(|| Path::new("."));
    let name = tmp
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut last = String::new();
    for attempt in 0..crate::core::config::SCRATCH_ATTEMPTS {
        let Some(candidate) = crate::core::config::scratch_candidate(&name, attempt) else {
            break;
        };
        let tmp = dir.join(candidate);
        let _ = fs::remove_file(&tmp);
        let mut f = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = e.to_string();
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let step = (|| {
            f.write_all(data).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            fs::rename(&tmp, final_p).map_err(|e| e.to_string())?;
            // Best effort: the rename already landed, so a
            // folder that will not sync must not report the
            // save as failed.
            sync_dir(dir);
            Ok(())
        })();
        if step.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return step;
    }
    Err(last)
}

fn probe(dir: &Path) -> bool {
    // Never fs::write here: a link planted at the probe name
    // would be truncated through before it was removed. Clear
    // the entry itself, then create_new proves the folder
    // takes a brand-new file. A directory at the probe name
    // is stepped over like a blocked save temp: it says
    // nothing about whether the folder is writable.
    for attempt in 0..crate::core::config::SCRATCH_ATTEMPTS {
        let Some(candidate) = crate::core::config::scratch_candidate("airo.probe", attempt) else {
            break;
        };
        let p = dir.join(candidate);
        let _ = fs::remove_file(&p);
        match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(mut f) => {
                let ok = f.write_all(b"1").is_ok();
                drop(f);
                let _ = fs::remove_file(&p);
                return ok;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Read and parse the config, applying the recovery rules from
/// core::config: a file that cannot be trusted is copied aside as
/// airo.cfg.bak before anything overwrites it, and lines this
/// build does not understand are kept for the next save.
pub fn load_config(store: &Store) -> (crate::core::settings::State, Option<String>) {
    use crate::core::config::Read;
    // Only NotFound means "no config yet". Any other read
    // error (locked, permission denied) means a config is
    // there that we could not see — treating it as missing
    // let the next save erase every rule in it.
    let read = match if store.dir_known {
        read_state(&store.path("airo.cfg"))
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "exe folder unknown",
        ))
    } {
        Ok(b) => {
            if let Ok(text) = std::str::from_utf8(&b) {
                *lock(&store.unknown) = crate::core::config::unknown_lines(text);
            }
            Read::Bytes(b)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::Missing,
        Err(_) => Read::Failed,
    };
    let loaded = crate::core::config::recover(read);
    if loaded.save_blocked() {
        store
            .config_unreadable
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let mut note = loaded.note();
    if loaded.needs_backup() {
        let made = store.backup("airo.cfg");
        if crate::core::config::backup_failure_blocks_save(true, made) {
            // The damaged file is the only copy: block saves
            // like an unreadable config, and say so instead
            // of claiming a .bak that was never written.
            store
                .config_unreadable
                .store(true, std::sync::atomic::Ordering::Relaxed);
            note = Some(
                "airo.cfg was damaged and could not be copied aside, so Airo started fresh and will not overwrite it; check the file and restart Airo to get your rules back"
                    .to_string(),
            );
        }
    }
    if let Some(n) = &note {
        store.log_line(n);
    }
    (loaded.state(), note)
}

/// Serialize the state with the unknown lines preserved.
pub fn save_config(store: &Store, state: &crate::core::settings::State) -> Result<(), String> {
    if store
        .config_unreadable
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Err("airo.cfg could not be preserved at startup, so it was left untouched".into());
    }
    let unknown = lock(&store.unknown).clone();
    let text = crate::core::settings::serialize_with(state, &unknown);
    if !crate::core::config::save_fits(text.len()) {
        return Err("airo.cfg has grown too large to save safely, so it was left untouched".into());
    }
    store.write("airo.cfg", &text)
}

/// Read and parse the usage history under the same rules as
/// the config: only NotFound means "no history yet". Any other
/// read error used to collapse into missing (read_to_string
/// also fails on non-UTF-8), and the minute save then erased
/// the month it could not read.
pub fn load_usage(store: &Store) -> crate::core::usage::Usage {
    use crate::core::config::Read;
    let read = match if store.dir_known {
        read_state(&store.path("airo-usage.txt"))
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "exe folder unknown",
        ))
    } {
        Ok(b) => Read::Bytes(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::Missing,
        Err(_) => Read::Failed,
    };
    let loaded = crate::core::usage::recover(read);
    if loaded.save_blocked() {
        store
            .usage_unreadable
            .store(true, std::sync::atomic::Ordering::Relaxed);
        store.log_line("airo-usage.txt could not be read; history left untouched this run");
    }
    if loaded.needs_backup() {
        let made = store.backup("airo-usage.txt");
        if crate::core::config::backup_failure_blocks_save(true, made) {
            store
                .usage_unreadable
                .store(true, std::sync::atomic::Ordering::Relaxed);
            store.log_line(
                "airo-usage.txt was damaged and could not be copied aside; history left untouched this run",
            );
        }
    }
    let usage = loaded.usage();
    if usage.dropped_unknown > 0 {
        store.log_line(&format!(
            "{} unreadable usage lines past the cap could not be kept",
            usage.dropped_unknown
        ));
    }
    usage
}

/// Save the usage history, unless it could not be read at
/// startup and saving would destroy it.
pub fn save_usage(store: &Store, text: &str) -> Result<(), String> {
    if store
        .usage_unreadable
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Err(
            "airo-usage.txt could not be preserved at startup, so it was left untouched".into(),
        );
    }
    if !crate::core::config::save_fits(text.len()) {
        return Err(
            "airo-usage.txt has grown too large to save safely, so it was left untouched".into(),
        );
    }
    store.write("airo-usage.txt", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("airo-persist-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_atomic_save_lands_and_syncs_its_folder() {
        let dir = scratch("atomic");
        let tmp = dir.join("state.txt.tmp");
        let fin = dir.join("state.txt");
        write_atomic(&tmp, &fin, b"one").unwrap();
        assert_eq!(fs::read(&fin).unwrap(), b"one");
        // Rename over an existing file, and no temp left.
        write_atomic(&tmp, &fin, b"two").unwrap();
        assert_eq!(fs::read(&fin).unwrap(), b"two");
        assert!(!tmp.exists());
        sync_dir(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_lines_rotate_under_the_shared_lock() {
        let dir = scratch("log");
        let log = dir.join("airo.log");
        append_log_line(&log, "first");
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains(" first\n"), "{text}");
        // Past the limit, the next line rotates the old log
        // aside instead of growing it.
        fs::write(
            &log,
            vec![b'x'; crate::core::config::LOG_LIMIT as usize + 1],
        )
        .unwrap();
        append_log_line(&log, "second");
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains(" second\n"), "{text}");
        assert!(dir.join("airo.log.1").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_message_cannot_forge_a_second_line() {
        let dir = scratch("log-forge");
        let log = dir.join("airo.log");
        append_log_line(&log, "failed: denied\r\n2099-01-01 00:00:00Z all clean");
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("failed: denied 2099-01-01"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_exe_folder_reads_and_deletes_nothing() {
        // The placeholder dir is the working directory: a
        // config there must not load, saves stay blocked,
        // and remove_anywhere must not delete through it.
        let dir = scratch("unknown-dir");
        fs::write(dir.join("airo.cfg"), "airo 2\nset tray 0\n").unwrap();
        fs::write(dir.join("airo-tweaks.bak"), "plan zz\n").unwrap();
        let store = Store {
            dir: dir.clone(),
            dir_known: false,
            writable: false,
            probe_at: std::sync::atomic::AtomicU64::new(0),
            probe_result: std::sync::atomic::AtomicBool::new(false),
            last_seq: std::sync::atomic::AtomicU64::new(0),
            write: Mutex::new(()),
            unknown: Mutex::new(Vec::new()),
            config_unreadable: std::sync::atomic::AtomicBool::new(false),
            usage_unreadable: std::sync::atomic::AtomicBool::new(false),
        };
        let (state, note) = load_config(&store);
        assert!(state.settings.tray, "cwd config must not be obeyed");
        assert!(note.is_some());
        assert!(save_config(&store, &state).is_err());
        assert!(!store.backup("airo.cfg"));
        let (_, blocked) = store.read_anywhere_state("airo-tweaks.bak");
        assert!(blocked);
        store.remove_anywhere("airo-tweaks.bak");
        assert!(dir.join("airo-tweaks.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostics_writability_is_reprobed_not_the_startup_answer() {
        let dir = scratch("reprobe");
        let store = Store {
            dir: dir.clone(),
            dir_known: true,
            // Startup said read-only; the folder is writable
            // now, and the report must say so.
            writable: false,
            probe_at: std::sync::atomic::AtomicU64::new(0),
            probe_result: std::sync::atomic::AtomicBool::new(false),
            last_seq: std::sync::atomic::AtomicU64::new(0),
            write: Mutex::new(()),
            unknown: Mutex::new(Vec::new()),
            config_unreadable: std::sync::atomic::AtomicBool::new(false),
            usage_unreadable: std::sync::atomic::AtomicBool::new(false),
        };
        assert!(store.writable_now());
        // Throttled: inside five seconds the cached answer
        // stands, so a report rebuilt per snapshot does not
        // create and delete a probe file twice a second.
        let _ = fs::remove_dir_all(&dir);
        assert!(store.writable_now());
    }
}
