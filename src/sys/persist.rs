//! Portable persistence beside the exe: atomic writes, a small
//! rotating log, a writability probe done once at startup, and
//! the config recovery rules.
//!
//! Config contract: a file that cannot be read as a config is
//! copied aside as airo.cfg.bak before anything overwrites it,
//! and a config this build only partly understands keeps the
//! lines it did not understand. Rules are never lost silently.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::lock;

pub struct Store {
    dir: PathBuf,
    pub writable: bool,
    log: Mutex<()>,
    /// One writer at a time: two threads saving at once shared one
    /// temp file and could rename a half-written one into place.
    write: Mutex<()>,
    /// Lines of airo.cfg this build did not understand, kept so
    /// they are written back untouched.
    pub unknown: Mutex<Vec<String>>,
}

impl Store {
    pub fn new() -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let writable = probe(&dir);
        Self { dir, writable, log: Mutex::new(()), write: Mutex::new(()), unknown: Mutex::new(Vec::new()) }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.path(name)).ok()
    }

    /// tmp + flush + rename: a crash never leaves half a file.
    pub fn write(&self, name: &str, data: &str) -> Result<(), String> {
        if !self.writable {
            return Err("folder is read-only".into());
        }
        let _g = lock(&self.write);
        let tmp = self.path(&format!("{name}.tmp"));
        let final_p = self.path(name);
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, &final_p).map_err(|e| e.to_string())
    }

    /// Copy a file aside before it is replaced, so a bad config
    /// is recoverable. One backup is kept, but it is always the
    /// file about to be replaced: an older .bak must not stop a
    /// later corrupt config from being backed up before the
    /// next save overwrites it.
    pub fn backup(&self, name: &str) {
        let src = self.path(name);
        let dst = self.path(&format!("{name}.bak"));
        if !src.exists() {
            return;
        }
        if dst.exists() {
            let same = match (fs::read(&src), fs::read(&dst)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if same {
                return;
            }
        }
        let _ = fs::copy(&src, &dst);
    }

    /// Fallback copies for files that MUST survive (the tweak
    /// restore points): when the exe folder is read-only they
    /// live in %LOCALAPPDATA%\Airo instead. A tweak whose
    /// snapshot could not be saved anywhere would be
    /// unrecoverable after a crash — applied forever, with no
    /// record it was ever Airo's.
    fn fallback_dir(&self) -> Option<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")?;
        let d = PathBuf::from(base).join("Airo");
        fs::create_dir_all(&d).ok()?;
        Some(d)
    }

    pub fn write_anywhere(&self, name: &str, data: &str) -> Result<(), String> {
        match self.write(name, data) {
            Ok(()) => {
                // The exe-folder copy is now the truth; a stale
                // fallback must not resurrect ancient restore
                // points if the exe copy is later deleted.
                if let Some(d) = self.fallback_dir() {
                    let _ = fs::remove_file(d.join(name));
                }
                Ok(())
            }
            Err(e) => {
                let d = self.fallback_dir().ok_or(e)?;
                let tmp = d.join(format!("{name}.tmp"));
                let fin = d.join(name);
                let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
                f.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
                drop(f);
                fs::rename(&tmp, &fin).map_err(|e| e.to_string())
            }
        }
    }

    pub fn read_anywhere(&self, name: &str) -> Option<String> {
        // Newest copy wins: the exe folder may have been writable
        // once (old snapshots there) and read-only later (new
        // snapshots in the fallback). Preferring the exe folder
        // unconditionally healed from stale restore points.
        let here = self.path(name);
        let there = self.fallback_dir().map(|d| d.join(name));
        let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        match (&there, mtime(&here), there.as_deref().and_then(mtime)) {
            (Some(t), Some(h), Some(f)) if f > h => fs::read_to_string(t).ok().or_else(|| self.read(name)),
            _ => self.read(name).or_else(|| there.and_then(|t| fs::read_to_string(t).ok())),
        }
    }

    pub fn remove_anywhere(&self, name: &str) {
        let _ = fs::remove_file(self.path(name));
        if let Some(d) = self.fallback_dir() {
            let _ = fs::remove_file(d.join(name));
        }
    }

    pub fn append(&self, name: &str, data: &str) -> Result<(), String> {
        if !self.writable {
            return Err("folder is read-only".into());
        }
        let mut f = fs::OpenOptions::new().create(true).append(true).open(self.path(name)).map_err(|e| e.to_string())?;
        f.write_all(data.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn log_line(&self, msg: &str) {
        let _g = lock(&self.log);
        let p = self.path("airo.log");
        if let Ok(meta) = fs::metadata(&p) {
            if meta.len() > 1_000_000 {
                let _ = fs::rename(&p, self.path("airo.log.1"));
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let stamp = crate::core::fmt::utc_stamp(stamp);
        let _ = self.append("airo.log", &format!("{stamp}Z {msg}\n"));
    }
}

fn probe(dir: &Path) -> bool {
    let p = dir.join("airo.probe");
    match fs::write(&p, b"1") {
        Ok(_) => {
            let _ = fs::remove_file(&p);
            true
        }
        Err(_) => false,
    }
}

/// Read and parse the config, applying the recovery rules from
/// core::config: a file that cannot be trusted is copied aside as
/// airo.cfg.bak before anything overwrites it, and lines this
/// build does not understand are kept for the next save.
pub fn load_config(store: &Store) -> (crate::core::settings::State, Option<String>) {
    let bytes = fs::read(store.path("airo.cfg")).ok();
    if let Some(b) = &bytes {
        if let Ok(text) = std::str::from_utf8(b) {
            *lock(&store.unknown) = crate::core::config::unknown_lines(text);
        }
    }
    let loaded = crate::core::config::recover(bytes);
    if loaded.needs_backup() {
        store.backup("airo.cfg");
    }
    let note = loaded.note();
    if let Some(n) = &note {
        store.log_line(n);
    }
    (loaded.state(), note)
}

/// Serialize the state with the unknown lines preserved.
pub fn save_config(store: &Store, state: &crate::core::settings::State) -> Result<(), String> {
    let unknown = lock(&store.unknown).clone();
    let text = crate::core::settings::serialize_with(state, &unknown);
    store.write("airo.cfg", &text)
}

