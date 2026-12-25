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

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::Security::{
    GetKernelObjectSecurity, GetTokenInformation, TokenUser, LABEL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::*;

use super::wide;
use crate::core::config::{descriptor_owner_and_label, instance_object_trusted};

const ERROR_ALREADY_EXISTS: u32 = 183;
/// READ_CONTROL: reading an object's security descriptor
/// needs it, on top of the access the object is used with.
const READ_CONTROL: u32 = 0x0002_0000;

pub struct Instance {
    mutex: HANDLE,
    show: HANDLE,
}

/// Why acquire() did not take the instance.
pub enum AcquireError {
    /// A verified Airo is already running; it was signalled.
    AlreadyRunning,
    /// The name is held by something that is not elevated
    /// Airo, or could not be created at all. The caller
    /// fails loudly with this message.
    Blocked(String),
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
    unsafe {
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
            SetEvent(e);
        }
        CloseHandle(e);
        trusted
    }
}

pub fn acquire() -> Result<Instance, AcquireError> {
    acquire_inner(true)
}

/// The freshly updated copy: wait for the old copy to free
/// the lock, with a bound, and never signal it — signalling
/// would show the old window and exit, the "already open"
/// dead end an update must never land in. `AlreadyRunning`
/// after the bound means another Airo really is running.
pub fn acquire_wait(timeout: std::time::Duration) -> Result<Instance, AcquireError> {
    let start = std::time::Instant::now();
    loop {
        match acquire_inner(false) {
            Err(AcquireError::AlreadyRunning) if start.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(100));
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
                SetEvent(e);
            }
            CloseHandle(e);
            return Err(if trusted {
                AcquireError::AlreadyRunning
            } else {
                blocked("Local\\Airo.Show")
            });
        }
        let m = CreateMutexW(std::ptr::null(), 0, wide("Local\\Airo").as_ptr());
        if m.is_null() {
            CloseHandle(e);
            return Err(blocked("Local\\Airo"));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let trusted = object_trusted(m);
            if trusted && signal {
                SetEvent(e);
            }
            CloseHandle(e);
            CloseHandle(m);
            return Err(if trusted {
                AcquireError::AlreadyRunning
            } else {
                blocked("Local\\Airo")
            });
        }
        Ok(Instance { mutex: m, show: e })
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
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.show);
            CloseHandle(self.mutex);
        }
    }
}
