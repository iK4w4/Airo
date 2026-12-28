//! One Airo at a time. A second launch signals the first to
//! show its window, then exits.
//!
//! The named objects live in the session namespace, where
//! unelevated software can pre-create Local\Airo and
//! Local\Airo.Show before elevated Airo starts. Trusting
//! ALREADY_EXISTS blindly let that squatter make every Airo
//! launch exit silently, believing another Airo was running.
//! An existing object is therefore verified before it is
//! believed: owned by this user AND labelled at least High
//! integrity, which only an elevated creator stamps. Owner
//! alone cannot separate a same-user unelevated squatter
//! from the elevated instance (same SID either way); the
//! mandatory label can. A squatted name fails loudly instead
//! of exiting silently, and the unelevated signal path
//! treats a squatted event as "nothing running", so it
//! relaunches elevated and the loud failure happens there.

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DUPLICATE_SAME_ACCESS, HANDLE,
};
use windows_sys::Win32::Security::{
    GetKernelObjectSecurity, GetTokenInformation, TokenUser, LABEL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

use super::wide;
use crate::core::config::{
    descriptor_owner_and_label, instance_object_trusted, instance_wait_step, InstanceWait,
};

const ERROR_ALREADY_EXISTS: u32 = 183;
/// READ_CONTROL: reading an object's security descriptor
/// needs it, on top of the access the object is used with.
const READ_CONTROL: u32 = 0x0002_0000;

pub struct Instance {
    mutex: HANDLE,
    show: HANDLE,
    /// Set once shutdown begins, so a second launch that
    /// lands during it waits for the lock and becomes the
    /// running copy instead of signalling a dying window
    /// and exiting — the launch used to be swallowed whole.
    /// Null when the name was squatted: that alone must not
    /// block startup, it only disables this handoff.
    shutting: HANDLE,
}

/// An owned duplicate of the shutting-down event handle,
/// for the watcher thread that marks shutdown the moment
/// stop or window-gone flips (main is inside the message
/// loop then). Duplicated, never a bare copy of the
/// Instance's handle value: the watcher can wake after the
/// Instance was dropped on an install/rollback relaunch
/// path, and SetEvent on the closed value could then land
/// on an unrelated handle the process had since reused.
pub struct ShutdownMarker {
    handle: HANDLE,
}

// The duplicated handle is owned by the marker alone and
// SetEvent/CloseHandle on it are thread-safe, so the
// watcher thread may own it.
unsafe impl Send for ShutdownMarker {}

impl ShutdownMarker {
    pub fn mark(&self) {
        if !self.handle.is_null() {
            unsafe { SetEvent(self.handle) };
        }
    }
}

impl Drop for ShutdownMarker {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// Signal the running copy to show itself, handing it this
/// launch's foreground permission first: the running copy
/// did not receive the user's input, so its
/// SetForegroundWindow is refused by the foreground lock
/// (taskbar flash only, window stays behind) unless the
/// launch the user actually made passes the permission on.
/// ASFW_ANY because the running copy's pid is not known
/// here; the permission is spent by the next input event.
fn signal_show(show: HANDLE) {
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
        SetEvent(show);
    }
}

/// SYNCHRONIZE: waiting on an event needs it.
const SYNCHRONIZE: u32 = 0x0010_0000;
/// After signalling, a second launch re-checks for shutdown
/// this long later. Quit marks shutdown within about 50 ms
/// of stop/window-gone (the watcher in main), so a launch
/// that signalled a window already on its way out still
/// sees the mark and waits instead of exiting.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

/// Why acquire() did not take the instance.
pub enum AcquireError {
    /// A verified Airo is already running; it was signalled.
    AlreadyRunning,
    /// A duplicate waiter proved another copy won the
    /// takeover and signalled it to show: exit quietly,
    /// no error box — Airo is running.
    ShownExisting,
    /// The name is held by something that is not elevated
    /// Airo, or could not be created at all. The caller
    /// fails loudly with this message.
    Blocked(String),
}

/// Whether a signal counts as answered: a verified instance
/// was signalled and was not shutting down before or just
/// after the signal. Shutting down either side means the
/// caller must wait for the lock instead of exiting.
fn signal_answered(trusted: bool, shutting_before: bool, shutting_after: bool) -> bool {
    trusted && !shutting_before && !shutting_after
}

/// Whether the running copy has marked itself shutting down.
/// Only a verified (elevated, this user) event counts, the
/// same trust rule as the other named objects.
pub fn shutting_down() -> bool {
    unsafe {
        let e = OpenEventW(
            SYNCHRONIZE | READ_CONTROL,
            0,
            wide("Local\\Airo.ShuttingDown").as_ptr(),
        );
        if e.is_null() {
            return false;
        }
        let down = object_trusted(e) && WaitForSingleObject(e, 0) == 0;
        CloseHandle(e);
        down
    }
}

/// shutting_down, with the grace re-check: shutdown may be
/// marked just after a second launch looked.
pub fn shutting_down_or_soon() -> bool {
    if shutting_down() {
        return true;
    }
    std::thread::sleep(SHUTDOWN_GRACE);
    shutting_down()
}

/// Ask a running Airo to show itself. True when a verified
/// one answered.
///
/// Open only, never create: the non-elevated launch path reads
/// "false" as "nothing is running, relaunch elevated". Creating
/// the event here would make that path believe an Airo answered
/// and exit without running anything. The startup race this
/// cannot cover (second launch before the first created the
/// event) is closed on the other side: acquire() creates the
/// event before the mutex, and its ALREADY_EXISTS branch signals.
///
/// A squatted event (pre-created unelevated) is not an
/// answer: false sends the launch to relaunch elevated,
/// where acquire() reports the squat loudly.
pub fn signal_existing() -> bool {
    if shutting_down() {
        // The running copy is on its way out: do not signal
        // its dying window. False sends this launch to
        // relaunch elevated, where it waits for the lock.
        return false;
    }
    let trusted = unsafe {
        let e = OpenEventW(
            EVENT_MODIFY_STATE | READ_CONTROL,
            0,
            wide("Local\\Airo.Show").as_ptr(),
        );
        if e.is_null() {
            return false;
        }
        let trusted = object_trusted(e);
        if trusted {
            signal_show(e);
        }
        CloseHandle(e);
        trusted
    };
    if !trusted {
        return false;
    }
    // The signal may have landed on a window already closing
    // (quit began before the mark): give the mark its grace
    // window, and only then call the launch answered.
    std::thread::sleep(SHUTDOWN_GRACE);
    signal_answered(trusted, false, shutting_down())
}

pub fn acquire() -> Result<Instance, AcquireError> {
    acquire_inner(true)
}

/// Wait for the running copy to free the lock, with a
/// bound, and never signal a copy that is merely running —
/// signalling the old window and exiting is the "already
/// open" dead end an update must never land in. But a
/// waiter that saw shutdown, then sees an instance that is
/// not shutting down, is looking at the winner of a
/// duplicate takeover: signal it to show and exit quietly
/// (ShownExisting) instead of waiting out the bound and
/// erroring falsely. `shutting_seen` seeds that proof for
/// a caller that already observed shutdown before waiting.
/// `AlreadyRunning` after the bound means another Airo
/// really is running and never shut down.
pub fn acquire_wait(
    timeout: std::time::Duration,
    mut shutting_seen: bool,
) -> Result<Instance, AcquireError> {
    let start = std::time::Instant::now();
    loop {
        match acquire_inner(false) {
            Err(AcquireError::AlreadyRunning) => {
                let shutting = shutting_down();
                shutting_seen |= shutting;
                match instance_wait_step(shutting, shutting_seen, start.elapsed() < timeout) {
                    InstanceWait::KeepWaiting => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    InstanceWait::SignalWinnerAndExit => {
                        // Answered: the winner shows, this
                        // launch exits quietly. Not answered
                        // (the winner itself began shutting
                        // down): keep waiting for the lock
                        // inside the same bound.
                        if signal_existing() {
                            return Err(AcquireError::ShownExisting);
                        }
                        shutting_seen = true;
                        if start.elapsed() >= timeout {
                            return Err(AcquireError::AlreadyRunning);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    InstanceWait::GiveUp => return Err(AcquireError::AlreadyRunning),
                }
            }
            other => return other,
        }
    }
}

fn acquire_inner(signal: bool) -> Result<Instance, AcquireError> {
    unsafe {
        // The show event is created BEFORE the mutex: a second
        // launch that lands between the two creations must
        // still find the event to signal. (With the mutex
        // first, that launch saw ALREADY_EXISTS, failed to open
        // a not-yet-created event, and exited silently.)
        let e = CreateEventW(std::ptr::null(), 0, 0, wide("Local\\Airo.Show").as_ptr());
        if e.is_null() {
            return Err(blocked("Local\\Airo.Show"));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let trusted = object_trusted(e);
            if trusted && signal {
                signal_show(e);
            }
            CloseHandle(e);
            return Err(if trusted {
                AcquireError::AlreadyRunning
            } else {
                blocked("Local\\Airo.Show")
            });
        }
        // The shutting-down event, manual-reset and unset.
        // An existing verified one is stale — held open by a
        // waiter from the previous copy's shutdown — so it is
        // reset: this copy is not shutting down. A squatted
        // one is dropped, never trusted, and never blocks
        // startup on its own.
        let shutting = CreateEventW(
            std::ptr::null(),
            1,
            0,
            wide("Local\\Airo.ShuttingDown").as_ptr(),
        );
        let shutting = if shutting.is_null() {
            std::ptr::null_mut()
        } else if GetLastError() == ERROR_ALREADY_EXISTS {
            if object_trusted(shutting) {
                ResetEvent(shutting);
                shutting
            } else {
                CloseHandle(shutting);
                std::ptr::null_mut()
            }
        } else {
            shutting
        };
        let m = CreateMutexW(std::ptr::null(), 0, wide("Local\\Airo").as_ptr());
        if m.is_null() {
            CloseHandle(e);
            if !shutting.is_null() {
                CloseHandle(shutting);
            }
            return Err(blocked("Local\\Airo"));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let trusted = object_trusted(m);
            if trusted && signal {
                signal_show(e);
            }
            CloseHandle(e);
            CloseHandle(m);
            if !shutting.is_null() {
                CloseHandle(shutting);
            }
            return Err(if trusted {
                AcquireError::AlreadyRunning
            } else {
                blocked("Local\\Airo")
            });
        }
        Ok(Instance {
            mutex: m,
            show: e,
            shutting,
        })
    }
}

fn blocked(name: &str) -> AcquireError {
    AcquireError::Blocked(format!(
        "Airo cannot start: the single-instance name {name} is held by another program that is not Airo running as administrator. Close that program, then start Airo again."
    ))
}

/// Whether an existing named object is elevated Airo's own:
/// its owner is this process's user and its mandatory label
/// is at least High integrity. Any failure to read the
/// descriptor is untrusted, never assumed Airo.
fn object_trusted(handle: HANDLE) -> bool {
    let Some((owner, label)) = object_owner_and_label(handle) else {
        return false;
    };
    let Some(user) = token_user_sid() else {
        return false;
    };
    instance_object_trusted(owner == user, label)
}

fn object_owner_and_label(handle: HANDLE) -> Option<(Vec<u8>, Option<u32>)> {
    unsafe {
        let want = OWNER_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
        let mut needed = 0u32;
        GetKernelObjectSecurity(handle, want, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 || needed > 65_536 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetKernelObjectSecurity(
            handle,
            want,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        );
        if ok == 0 {
            return None;
        }
        buf.truncate(needed as usize);
        descriptor_owner_and_label(&buf)
    }
}

/// This process token's user SID, as raw bytes.
fn token_user_sid() -> Option<Vec<u8>> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 || needed > 65_536 {
            CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid = user.User.Sid as *const u8;
        if sid.is_null() {
            return None;
        }
        // SID: revision, subauthority count, authority, then
        // that many u32 subauthorities.
        let count = *sid.add(1) as usize;
        let len = 8 + 4 * count;
        if len > buf.len() {
            return None;
        }
        Some(std::slice::from_raw_parts(sid, len).to_vec())
    }
}

impl Instance {
    pub fn handle(&self) -> HANDLE {
        self.show
    }

    pub fn shutdown_marker(&self) -> ShutdownMarker {
        let mut handle: HANDLE = std::ptr::null_mut();
        if !self.shutting.is_null() {
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    self.shutting,
                    GetCurrentProcess(),
                    &mut handle,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 {
                handle = std::ptr::null_mut();
            }
        }
        ShutdownMarker { handle }
    }

    pub fn mark_shutting_down(&self) {
        if !self.shutting.is_null() {
            unsafe { SetEvent(self.shutting) };
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.show);
            CloseHandle(self.mutex);
            if !self.shutting.is_null() {
                CloseHandle(self.shutting);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_into_shutdown_is_not_answered() {
        // Running normally: answered.
        assert!(signal_answered(true, false, false));
        // Already shutting down, or marked just after the
        // signal: the launch must wait for the lock instead
        // of exiting into nothing.
        assert!(!signal_answered(true, true, false));
        assert!(!signal_answered(true, false, true));
        // Unverified object: never an answer.
        assert!(!signal_answered(false, false, false));
    }
}
