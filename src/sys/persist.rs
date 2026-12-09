//! Portable persistence beside the exe: atomic writes, a small
//! rotating log, and a writability probe done once at startup.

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
}

impl Store {
    pub fn new() -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let writable = probe(&dir);
        Self { dir, writable, log: Mutex::new(()), write: Mutex::new(()) }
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
            Ok(()) => Ok(()),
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
        self.read(name).or_else(|| {
            let d = self.fallback_dir()?;
            fs::read_to_string(d.join(name)).ok()
        })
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