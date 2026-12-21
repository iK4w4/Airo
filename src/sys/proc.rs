//! Process identity, icons, priority and kill. PID reuse is
//! handled everywhere by pairing the pid with its create time.

use std::collections::HashMap;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Controls::{ImageList_GetIcon, HIMAGELIST, ILD_TRANSPARENT};
use windows_sys::Win32::UI::Shell::{
    ExtractIconExW, SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_SYSICONINDEX,
    SHIL_EXTRALARGE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::HICON;

use super::wide;

#[derive(Clone)]
pub struct Identity {
    pub name: String,
    pub path: String,
    pub created: u64,
}

#[derive(Default)]
pub struct ProcCache {
    map: HashMap<u32, (Identity, Instant)>,
}

pub const SYSTEM_PID: u32 = 4;
/// Pseudo path for the kernel; not a file, so no rules apply.
pub const SYSTEM_PATH: &str = "system";

pub fn create_time(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut c = std::mem::zeroed();
        let mut e = std::mem::zeroed();
        let mut k = std::mem::zeroed();
        let mut u = std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
    }
}

/// The full image path of a process, as Windows reports it.
pub fn path_of(pid: u32) -> Option<String> {
    query_path(pid)
}

fn query_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

impl ProcCache {
    /// Resolve pid -> identity, re-verifying at most every 10 s.
    pub fn get(&mut self, pid: u32) -> Option<Identity> {
        // The kernel's own traffic (file sharing, Windows Update
        // delivery, some drivers) is charged to pid 4, which has no
        // image path. It is listed as "System" so the per-app rows
        // add up to the header totals.
        if pid == SYSTEM_PID {
            return Some(Identity { name: "System".into(), path: SYSTEM_PATH.into(), created: 0 });
        }
        if let Some((id, _at)) = self.map.get(&pid) {
            // Verify identity on every hit: a recycled pid inside
            // a blind-trust window gets the dead app's traffic
            // shaped, limited or blocked. One OpenProcess is
            // cheap insurance next to shaping the wrong app.
            if create_time(pid) == Some(id.created) {
                return Some(id.clone());
            }
            self.map.remove(&pid);
        }
        let created = create_time(pid)?;
        let path = query_path(pid).unwrap_or_default();
        if path.is_empty() {
            return None;
        }
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
        let id = Identity { name, path: path.to_lowercase(), created };
        self.map.insert(pid, (id.clone(), Instant::now()));
        Some(id)
    }

    pub fn prune(&mut self, live: &std::collections::HashSet<u32>) {
        self.map.retain(|p, _| live.contains(p));
    }
}

/// Best icon the shell has for a path: extra-large (48x48)
/// from the system image list first, then the exe's large
/// (32x32), then its small (16x16).
pub fn extract_icon(path: &str) -> HICON {
    const IID_IIMAGE_LIST: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
    let w = wide(path);
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let got = SHGetFileInfoW(
            w.as_ptr(),
            std::mem::zeroed(),
            &mut info,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX,
        );
        if got != 0 {
            let mut list: *mut std::ffi::c_void = std::ptr::null_mut();
            if SHGetImageList(SHIL_EXTRALARGE as i32, &IID_IIMAGE_LIST, &mut list) >= 0
                && !list.is_null()
            {
                let h = ImageList_GetIcon(list as HIMAGELIST, info.iIcon, ILD_TRANSPARENT);
                // Release the IImageList reference SHGetImageList
                // handed us (IUnknown vtable slot 2); leaking it
                // per icon lookup grew COM state all session.
                let vtbl = *(list as *const *const usize);
                let release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(2));
                release(list);
                if !h.is_null() {
                    return h;
                }
            }
        }
        let mut large: HICON = std::ptr::null_mut();
        let n = ExtractIconExW(w.as_ptr(), 0, &mut large, std::ptr::null_mut(), 1);
        if n > 0 && !large.is_null() {
            return large;
        }
        let mut small: HICON = std::ptr::null_mut();
        let n = ExtractIconExW(w.as_ptr(), 0, std::ptr::null_mut(), &mut small, 1);
        if n > 0 && !small.is_null() {
            return small;
        }
        std::ptr::null_mut()
    }
}

/// Processes that must never be killed from here.
fn protected(name: &str) -> bool {
    const LIST: [&str; 10] = [
        "system", "registry", "csrss.exe", "wininit.exe", "winlogon.exe", "services.exe",
        "lsass.exe", "smss.exe", "memory compression", "secure system",
    ];
    let n = name.to_lowercase();
    LIST.iter().any(|p| n == *p)
}

/// Kill every process of `path` and their children, deepest
/// first. Returns how many were terminated.
pub fn kill_tree(path: &str, self_pid: u32) -> usize {
    let target = path.to_lowercase();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        // pid -> (parent, exe name)
        let mut all: HashMap<u32, (u32, String)> = HashMap::new();
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name = super::from_wide(&entry.szExeFile);
                all.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        // Roots: processes whose image path matches. Each
        // root's create time is captured AT the match: a pid
        // alone is not an identity, (pid, create time) is.
        let mut set: Vec<(u32, u64)> = Vec::new();
        for (&pid, (_, name)) in &all {
            if pid == self_pid || pid <= 4 || protected(name) {
                continue;
            }
            if let Some(p) = query_path(pid) {
                if p.to_lowercase() == target {
                    if let Some(t) = create_time(pid) {
                        set.push((pid, t));
                    }
                }
            }
        }
        // Expand to children (parent pid + create-time check).
        loop {
            let before = set.len();
            for (&pid, (parent, name)) in &all {
                if set.iter().any(|&(p, _)| p == pid) || protected(name) || pid == self_pid {
                    continue;
                }
                if let Some(&(_, ptime)) = set.iter().find(|&&(p, _)| p == *parent) {
                    // Parent pid alone can be reused; require the
                    // child to have been born after the parent.
                    if let Some(c) = create_time(pid) {
                        if c >= ptime {
                            set.push((pid, c));
                        }
                    }
                }
            }
            if set.len() == before {
                break;
            }
        }
        // Deepest first: youngest first.
        set.sort_by_key(|x| std::cmp::Reverse(x.1));
        let mut killed = 0;
        for (pid, t) in set {
            // Re-verify identity at the moment of the kill: if
            // the pid was recycled since the match, its create
            // time differs and it is NOT the app the user picked.
            if create_time(pid) != Some(t) {
                continue;
            }
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                if TerminateProcess(h, 1) != 0 {
                    killed += 1;
                }
                CloseHandle(h);
            }
        }
        killed
    }
}

/// Set CPU priority class; returns the previous class.
pub fn set_priority(pid: u32, high: bool) -> Option<u32> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let old = GetPriorityClass(h);
        let want = if high { HIGH_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
        let ok = if old != 0 && old != want { SetPriorityClass(h, want) != 0 } else { true };
        CloseHandle(h);
        if ok && old != 0 {
            Some(old)
        } else {
            None
        }
    }
}

/// Set an exact priority class (used to restore originals).
pub fn set_priority_class(pid: u32, class: u32) {
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !h.is_null() {
            SetPriorityClass(h, class);
            CloseHandle(h);
        }
    }
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

pub fn self_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}
