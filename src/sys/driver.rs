//! The packet driver, isolated: embedded bytes, extracted beside
//! the exe (or to the user's local app data when the folder is
//! read-only), loaded dynamically. The whole app runs without
//! it; only rate controls need it. Nothing else in the codebase
//! knows how the driver gets here.
//!
//! The vendor library's own file names are kept on disk because
//! its loader looks them up by name; the signature stays valid.

use std::fs;
use std::path::{Path, PathBuf};

use crate::core::config::{extract_dir_step, extract_step, ExtractDirStep, ExtractStep, OnDisk};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use super::{on_disk, wide};

const DLL_BYTES: &[u8] = include_bytes!("../../vendor/WinDivert.dll");
const SYS_BYTES: &[u8] = include_bytes!("../../vendor/WinDivert64.sys");

// The documented 2.2 ABI, x86_64. Handles are never unloaded,
// so these pointers stay valid for the process lifetime.
pub type OpenFn = unsafe extern "system" fn(*const u8, i32, i16, u64) -> isize;
pub type RecvFn = unsafe extern "system" fn(isize, *mut u8, u32, *mut u32, *mut u8) -> i32;
pub type SendFn = unsafe extern "system" fn(isize, *const u8, u32, *mut u32, *const u8) -> i32;
pub type CloseFn = unsafe extern "system" fn(isize) -> i32;
pub type ShutdownFn = unsafe extern "system" fn(isize, i32) -> i32;
pub type SetParamFn = unsafe extern "system" fn(isize, u32, u64) -> i32;
// Note: WinDivertGetParam is BOOL + out-pointer, NOT a value
// return — a wrong signature here once made a readback check
// refuse to run on a healthy driver. It is not loaded: queue
// tuning is best-effort and nothing gates on it any more.

pub const ADDR_LEN: usize = 80;
pub const LAYER_NETWORK: i32 = 0;
pub const LAYER_FLOW: i32 = 2;
pub const FLAG_SNIFF: u64 = 0x0001;
pub const FLAG_RECV_ONLY: u64 = 0x0004;
pub const SHUTDOWN_RECV: i32 = 0x1;
pub const SHUTDOWN_BOTH: i32 = 0x3;
// The documented 2.2 WINDIVERT_PARAM enum. (Queue length is 0;
// 2 is queue SIZE in bytes — a build that set "length" through
// 2 was silently refused by the driver for being under the
// size minimum, and never knew.)
pub const PARAM_QUEUE_LENGTH: u32 = 0;
pub const PARAM_QUEUE_TIME: u32 = 1;
pub const PARAM_QUEUE_SIZE: u32 = 2;

#[derive(Clone, Copy)]
pub struct Api {
    pub open: OpenFn,
    pub recv: RecvFn,
    pub send: SendFn,
    pub close: CloseFn,
    pub shutdown: ShutdownFn,
    pub set_param: Option<SetParamFn>,
}

/// Where extraction may put the driver, in order: beside
/// the exe when that folder is writable, else the user's
/// local app data — and the other one as fallback. A folder
/// that refuses extraction (a planted file where `engine`
/// belongs, a permission change since the writability
/// probe) used to end rate controls for the session even
/// though the other location was fine.
fn extract_candidates(
    exe_dir: &Path,
    local_app_data: Option<PathBuf>,
    writable: bool,
) -> Vec<(PathBuf, usize)> {
    // Each candidate carries how many trailing components
    // Airo creates there (engine alone beside the exe;
    // Airo/engine under local app data) — exactly the
    // components extraction link-checks.
    let beside = (exe_dir.join("engine"), 1);
    let local = local_app_data.map(|b| (b.join("Airo").join("engine"), 2));
    let ordered = if writable {
        [Some(beside), local]
    } else {
        [local, Some(beside)]
    };
    ordered.into_iter().flatten().collect()
}

/// Extract once (content-checked), then load. Extraction
/// refusal in the first location falls back to the other;
/// a library that extracted fine but will not load is a
/// load failure, reported as itself.
pub fn load(exe_dir: &std::path::Path, writable: bool) -> Result<Api, String> {
    let local = super::persist::local_app_data();
    let candidates = extract_candidates(exe_dir, local, writable);
    if candidates.is_empty() {
        return Err("no local app data".to_string());
    }
    let mut last_err = String::new();
    let mut dll = PathBuf::new();
    for (dir, created) in &candidates {
        match extract_to(dir, *created) {
            Ok(d) => {
                dll = d;
                break;
            }
            Err(e) => last_err = e,
        }
    }
    if dll.as_os_str().is_empty() {
        return Err(last_err);
    }
    let module = unsafe { LoadLibraryW(wide(&dll.to_string_lossy()).as_ptr()) };
    if module.is_null() {
        return Err(format!("driver library would not load ({})", unsafe {
            GetLastError()
        }));
    }
    unsafe {
        let get = |name: &str| -> Result<usize, String> {
            let mut n = name.as_bytes().to_vec();
            n.push(0);
            let p = GetProcAddress(module, n.as_ptr());
            match p {
                Some(f) => Ok(f as usize),
                None => Err(format!("driver library lacks {name}")),
            }
        };
        Ok(Api {
            open: std::mem::transmute::<usize, OpenFn>(get("WinDivertOpen")?),
            recv: std::mem::transmute::<usize, RecvFn>(get("WinDivertRecv")?),
            send: std::mem::transmute::<usize, SendFn>(get("WinDivertSend")?),
            close: std::mem::transmute::<usize, CloseFn>(get("WinDivertClose")?),
            shutdown: std::mem::transmute::<usize, ShutdownFn>(get("WinDivertShutdown")?),
            set_param: get("WinDivertSetParam")
                .ok()
                .map(|p| std::mem::transmute::<usize, SetParamFn>(p)),
        })
    }
}

/// Extract both driver files into `dir`, returning the DLL
/// path. Every component of `dir` that Airo creates is
/// link-checked on the way down: a junction planted at
/// %LOCALAPPDATA%\\Airo (not just at `engine` inside it)
/// would otherwise extract and load the driver from
/// wherever it points, elevated. Components above the ones
/// Airo creates (the exe folder, LOCALAPPDATA itself) are
/// the user's own and are not second-guessed.
fn extract_to(dir: &Path, created: usize) -> Result<PathBuf, String> {
    // Check the created components from the topmost down:
    // a junction at `Airo` must be caught before `engine`
    // is created through it.
    let mut chain: Vec<&Path> = dir.ancestors().take(created).collect();
    chain.reverse();
    for component in chain {
        ensure_dir(component)?;
    }
    let dll = dir.join("WinDivert.dll");
    let sys = dir.join("WinDivert64.sys");
    ensure_file(&dll, DLL_BYTES)?;
    ensure_file(&sys, SYS_BYTES)?;
    Ok(dll)
}

/// One created folder component: a junction or symlink
/// there would extract and load the driver from wherever
/// it points; remove the link itself (target untouched)
/// and make a real folder. A plain file there is refused,
/// and the caller falls back to the other location.
fn ensure_dir(d: &Path) -> Result<(), String> {
    match extract_dir_step(on_disk(d)) {
        ExtractDirStep::Use => Ok(()),
        ExtractDirStep::Create => fs::create_dir_all(d).map_err(|e| e.to_string()),
        ExtractDirStep::RemoveLinkThenCreate => {
            fs::remove_dir(d).map_err(|e| format!("remove linked {}: {e}", d.display()))?;
            fs::create_dir_all(d).map_err(|e| e.to_string())
        }
        ExtractDirStep::Refuse => Err(format!("{} is not a folder", d.display())),
    }
}

fn ensure_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let kind = on_disk(path);
    // Only a plain file's bytes are even read for the keep
    // check; bytes behind a link are never trusted.
    let matches = kind == OnDisk::PlainFile
        && super::persist::read_capped(path, bytes.len() as u64)
            .map(|cur| cur == bytes)
            .unwrap_or(false);
    match extract_step(kind, matches) {
        ExtractStep::Keep => Ok(()),
        ExtractStep::WriteFresh => write_fresh(path, bytes),
        ExtractStep::RemoveLinkThenWrite => {
            fs::remove_file(path).map_err(|e| format!("remove linked {}: {e}", path.display()))?;
            write_fresh(path, bytes)
        }
        ExtractStep::Refuse => Err(format!("{} is not a file", path.display())),
    }
}

/// Embedded bytes to a fresh temp file beside the target,
/// flushed, then renamed over it — the same atomic write as
/// every portable save, so a planted link at the temp name
/// is removed, never written through, a directory there is
/// stepped over, and the rename replaces the directory entry
/// instead of truncating a file another name (hard link)
/// still points at.
fn write_fresh(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    super::persist::write_atomic(&tmp, path, bytes)
        .map_err(|e| format!("extract {}: {e}", path.display()))
}

/// Human sentence for a failed driver open.
pub fn open_error(code: u32) -> String {
    let hint = match code {
        2 => "the driver file is missing",
        5 => "Windows refused - run Airo as administrator",
        577 => "Windows rejected the driver's signature",
        654 => "an incompatible packet driver is already loaded - restart Windows",
        1275 => "the driver was blocked by antivirus or memory integrity",
        _ => "the driver would not start",
    };
    format!("Rate controls are off: {hint} (error {code}).")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_candidates_exact_order_and_depth() {
        let exe = Path::new("C:\\apps\\airo");
        let local = Some(PathBuf::from("C:\\Users\\u\\AppData\\Local"));
        // Writable exe folder: beside first, local fallback.
        assert_eq!(
            extract_candidates(exe, local.clone(), true),
            vec![
                (PathBuf::from("C:\\apps\\airo\\engine"), 1),
                (
                    PathBuf::from("C:\\Users\\u\\AppData\\Local\\Airo\\engine"),
                    2
                ),
            ]
        );
        // Read-only exe folder: local first, beside fallback.
        assert_eq!(
            extract_candidates(exe, local, false),
            vec![
                (
                    PathBuf::from("C:\\Users\\u\\AppData\\Local\\Airo\\engine"),
                    2
                ),
                (PathBuf::from("C:\\apps\\airo\\engine"), 1),
            ]
        );
        // No local app data: only the beside candidate.
        assert_eq!(
            extract_candidates(exe, None, false),
            vec![(PathBuf::from("C:\\apps\\airo\\engine"), 1)]
        );
    }

    #[test]
    fn ensure_dir_chain_creates_and_refuses_file() {
        let base = std::env::temp_dir().join(format!("airo-driver-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // Missing Airo/engine chain is created component by
        // component and then reused as-is.
        let dir = base.join("Airo").join("engine");
        let dll = extract_to(&dir, 2).unwrap();
        assert_eq!(dll, dir.join("WinDivert.dll"));
        assert_eq!(fs::read(&dll).unwrap(), DLL_BYTES);
        assert_eq!(fs::read(dir.join("WinDivert64.sys")).unwrap(), SYS_BYTES);
        assert!(extract_to(&dir, 2).is_ok());
        // A plain file where the parent component belongs is
        // refused (the caller then falls back), never removed.
        let blocked = base.join("blocked");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("Airo"), b"planted").unwrap();
        let err = extract_to(&blocked.join("Airo").join("engine"), 2).unwrap_err();
        assert!(err.contains("is not a folder"), "{err}");
        assert_eq!(fs::read(blocked.join("Airo")).unwrap(), b"planted");
        let _ = fs::remove_dir_all(&base);
    }
}
