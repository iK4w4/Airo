//! Process identity, icons, priority and kill. PID reuse is
//! handled everywhere by pairing the pid with its create time.

use std::collections::HashMap;
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INSUFFICIENT_BUFFER, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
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
        let t = create_time_of(h);
        CloseHandle(h);
        t
    }
}

/// Create time of the process a handle refers to. A handle
/// stays bound to its process object until closed, even after
/// that process terminates; a pid does not — it is valid only
/// until termination and can then be handed to another app.
unsafe fn create_time_of(h: HANDLE) -> Option<u64> {
    let mut c = std::mem::zeroed();
    let mut e = std::mem::zeroed();
    let mut k = std::mem::zeroed();
    let mut u = std::mem::zeroed();
    if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) == 0 {
        return None;
    }
    Some(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
}

/// Open `pid` and prove, on that same handle, that it is the
/// process created at `created`. Checking the pid first and
/// opening it second leaves a window where the pid is recycled
/// and the action lands on a different app; verifying on the
/// handle that will be acted on closes it. Caller closes.
unsafe fn open_verified(pid: u32, created: u64, access: u32) -> Option<HANDLE> {
    let h = OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if h.is_null() {
        return None;
    }
    if crate::core::attrib::may_act(created, create_time_of(h)) {
        Some(h)
    } else {
        CloseHandle(h);
        None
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
        let path = path_of_handle(h);
        CloseHandle(h);
        path
    }
}

/// Image path of the process a handle refers to. A path too
/// long for the first buffer grows it once to the maximum
/// instead of failing: an unidentified process gets no row,
/// no usage and no rules, which is worse than one retry.
unsafe fn path_of_handle(h: HANDLE) -> Option<String> {
    let mut size = crate::core::attrib::PATH_BUF_FIRST;
    loop {
        let mut buf = vec![0u16; size];
        let mut n = size as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) != 0 {
            return Some(String::from_utf16_lossy(&buf[..n as usize]));
        }
        if GetLastError() != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        size = crate::core::attrib::next_path_buf(size)?;
    }
}

/// Identity of `pid`, read from ONE handle: create time and
/// image path of the same process object. Reading them
/// through two opens pairs the dead app's create time with
/// the recycled pid's new path, and every check downstream
/// then proves the wrong identity very convincingly.
pub fn identity_of(pid: u32) -> Option<Identity> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let created = create_time_of(h);
        let path = path_of_handle(h);
        CloseHandle(h);
        let created = created?;
        let path = path?;
        if path.is_empty() {
            return None;
        }
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
        Some(Identity {
            name,
            path: path.to_lowercase(),
            created,
        })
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
            return Some(Identity {
                name: "System".into(),
                path: SYSTEM_PATH.into(),
                created: 0,
            });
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
        let id = identity_of(pid)?;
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

/// Processes that must never be killed from here; the list
/// itself lives in core so the menu can grey End process out
/// with the same rule the kill path enforces.
fn protected(name: &str) -> bool {
    crate::core::attrib::never_kill(name)
}

/// One process snapshot: pid -> (parent pid, exe name). A
/// snapshot entry carries no path and no create time, so it
/// names a child only by those three values together.
fn snapshot_processes() -> Option<HashMap<u32, (u32, String)>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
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
        Some(all)
    }
}

/// Whether a snapshot child may join the kill set: never
/// the kernel/system pids, never Airo itself, never a
/// protected name. Roots get the same checks plus the
/// target guard in kill_tree; child expansion used to skip
/// the pid floor, so a child claim on pid 4 was only
/// stopped by its name.
fn child_killable(pid: u32, self_pid: u32, name: &str) -> bool {
    pid > 4 && pid != self_pid && !protected(name)
}

/// Kill every process of `path` and their children, deepest
/// first. Returns how many were terminated.
pub fn kill_tree(path: &str, self_pid: u32) -> usize {
    // The target itself is guarded first: a protected path
    // (every svchost shares one) ends nothing, however the
    // caller reached here. The per-root name check below
    // stays as the second line.
    if protected(path) {
        return 0;
    }
    let target = path.to_lowercase();
    unsafe {
        let Some(all) = snapshot_processes() else {
            return 0;
        };
        // Roots: processes whose image path matches. Each
        // root's create time is captured AT the match: a pid
        // alone is not an identity, (pid, create time) is.
        // A child also carries its snapshot claim (parent pid,
        // parent create time, exe name) so a second snapshot
        // and the live parent identity can re-check it; roots
        // carry None — path + create time already prove them
        // on the handle that will be terminated.
        // (pid, create time, claim: parent pid + time + name)
        type KillSet = Vec<(u32, u64, Option<(u32, u64, String)>)>;
        let mut set: KillSet = Vec::new();
        for (&pid, (_, name)) in &all {
            if pid == self_pid || pid <= 4 || protected(name) {
                continue;
            }
            // Path and create time from one handle: matching
            // the path, then reading the time through a
            // second open, can capture a recycled pid's new
            // owner and verify it as the target.
            if let Some(id) = identity_of(pid) {
                // The live identity's own name, not just the
                // snapshot's: a snapshot name is a claim, the
                // identity is the process that would end.
                if id.path == target && !protected(&id.name) {
                    set.push((pid, id.created, None));
                }
            }
        }
        // Expand to children (parent pid + create-time check).
        // Never from the shell: explorer.exe created nearly
        // every app the user opened, so its children are the
        // session's independent apps, not parts of Explorer.
        while crate::core::attrib::kill_expands_to_children(&target) {
            let before = set.len();
            for (&pid, (parent, name)) in &all {
                if set.iter().any(|&(p, _, _)| p == pid) || !child_killable(pid, self_pid, name) {
                    continue;
                }
                if let Some(&(_, ptime, _)) = set.iter().find(|&&(p, _, _)| p == *parent) {
                    // Parent pid alone can be reused; require the
                    // child to have been born after the parent,
                    // and to still wear the name the snapshot
                    // gave it. That still cannot tell the child
                    // from a same-named app in another folder
                    // that took the recycled pid, so the claim
                    // is kept for the second-snapshot check
                    // below, which places the stranger under
                    // whoever launched it instead.
                    if let Some(id) = identity_of(pid) {
                        if crate::core::attrib::is_snapshot_child(ptime, id.created, name, &id.name)
                        {
                            set.push((pid, id.created, Some((*parent, ptime, name.clone()))));
                        }
                    }
                }
            }
            if set.len() == before {
                break;
            }
        }
        // Re-check every claimed child against a fresh
        // snapshot before ending anything: a same-named
        // stranger on a recycled pid passed the name+age claim
        // above, but the fresh snapshot names its real parent.
        // Roots need no re-check (path + create time on the
        // terminating handle). A failed snapshot keeps roots
        // only: ending one process too few is the safe side.
        if set.iter().any(|(_, _, claim)| claim.is_some()) {
            let second = snapshot_processes();
            set.retain(|(pid, _, claim)| match claim {
                None => true,
                Some((parent, ptime, name)) => {
                    // The parent pid must still be the recorded
                    // parent (or exited): both pids reused in
                    // the window put a same-named stranger under
                    // a replacement parent, and the name check
                    // alone called it the target's child.
                    crate::core::attrib::claim_parent_ok(*ptime, create_time(*parent))
                        && crate::core::attrib::snapshot_still_names_child(
                            *parent,
                            name,
                            second
                                .as_ref()
                                .and_then(|s| s.get(pid))
                                .map(|(p, n)| (*p, n.as_str())),
                        )
                }
            });
        }
        // Deepest first: youngest first.
        set.sort_by_key(|x| std::cmp::Reverse(x.1));
        let mut killed = 0;
        for (pid, t, _) in set {
            // Verify identity on the handle that will be
            // terminated: if the pid was recycled since the
            // match, the handle holds a different app and the
            // kill does not happen.
            if let Some(h) = open_verified(pid, t, PROCESS_TERMINATE) {
                if TerminateProcess(h, 1) != 0 {
                    killed += 1;
                }
                CloseHandle(h);
            }
        }
        killed
    }
}

/// Set an exact priority class on the process created at
/// `created` (used to raise boosted apps and restore
/// originals); a recycled pid is left alone. True only when
/// the class reads back exact on the same handle: the set
/// used to be fire-and-forget, so a refused raise read as
/// boosted and a refused restore dropped its record while
/// the process stayed high.
pub fn set_priority_class(pid: u32, created: u64, class: u32) -> bool {
    unsafe {
        let Some(h) = open_verified(pid, created, PROCESS_SET_INFORMATION) else {
            return false;
        };
        let ok = SetPriorityClass(h, class) != 0 && GetPriorityClass(h) == class;
        CloseHandle(h);
        ok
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_guards_exact() {
        // Protected targets end nothing, by name or by path.
        assert_eq!(kill_tree("svchost.exe", 9999), 0);
        assert_eq!(kill_tree("C:\\Windows\\System32\\svchost.exe", 9999), 0);
        assert_eq!(kill_tree("system", 9999), 0);
        assert_eq!(kill_tree("C:\\Windows\\System32\\lsass.exe", 9999), 0);
        // Child expansion floor: pid 4 and below never join,
        // nor Airo itself, nor a protected name at any pid.
        assert!(!child_killable(0, 9999, "chrome.exe"));
        assert!(!child_killable(4, 9999, "chrome.exe"));
        assert!(child_killable(5, 9999, "chrome.exe"));
        assert!(!child_killable(9999, 9999, "chrome.exe"));
        assert!(!child_killable(1234, 9999, "svchost.exe"));
        assert!(child_killable(1234, 9999, "chrome.exe"));
    }
}
