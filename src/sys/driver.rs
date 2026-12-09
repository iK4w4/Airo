//! The packet driver, isolated: embedded bytes, extracted beside
//! the exe (or to the user's local app data when the folder is
//! read-only), loaded dynamically. The whole app runs without
//! it; only rate controls need it. Nothing else in the codebase
//! knows how the driver gets here.
//!
//! The vendor library's own file names are kept on disk because
//! its loader looks them up by name; the signature stays valid.

use std::fs;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::{LoadLibraryW, GetProcAddress};

use super::wide;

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

/// Extract once (content-checked), then load.
pub fn load(exe_dir: &std::path::Path, writable: bool) -> Result<Api, String> {
    let dir = extract_dir(exe_dir, writable)?;
    let dll = dir.join("WinDivert.dll");
    let sys = dir.join("WinDivert64.sys");
    ensure_file(&dll, DLL_BYTES)?;
    ensure_file(&sys, SYS_BYTES)?;
    let module = unsafe { LoadLibraryW(wide(&dll.to_string_lossy()).as_ptr()) };
    if module.is_null() {
        return Err(format!("driver library would not load ({})", unsafe { GetLastError() }));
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
            set_param: get("WinDivertSetParam").ok().map(|p| std::mem::transmute::<usize, SetParamFn>(p)),
        })
    }
}

fn extract_dir(exe_dir: &std::path::Path, writable: bool) -> Result<PathBuf, String> {
    if writable {
        let d = exe_dir.join("engine");
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        return Ok(d);
    }
    let base = std::env::var("LOCALAPPDATA").map_err(|_| "no local app data".to_string())?;
    let d = PathBuf::from(base).join("Airo").join("engine");
    fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    Ok(d)
}

fn ensure_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    if let Ok(cur) = fs::read(path) {
        if cur == bytes {
            return Ok(());
        }
    }
    fs::write(path, bytes).map_err(|e| format!("extract {}: {e}", path.display()))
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