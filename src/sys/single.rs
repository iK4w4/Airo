//! One Airo at a time. A second launch signals the first to
//! show its window, then exits.

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::*;

use super::wide;

const ERROR_ALREADY_EXISTS: u32 = 183;

pub struct Instance {
    mutex: HANDLE,
    show: HANDLE,
}

/// Ask a running Airo to show itself. True when one answered.
///
/// Open only, never create: the non-elevated launch path reads
/// "false" as "nothing is running, relaunch elevated". Creating
/// the event here would make that path believe an Airo answered
/// and exit without running anything. The startup race this
/// cannot cover (second launch before the first created the
/// event) is closed on the other side: acquire() creates the
/// event before the mutex, and its ALREADY_EXISTS branch signals.
pub fn signal_existing() -> bool {
    unsafe {
        let e = OpenEventW(EVENT_MODIFY_STATE, 0, wide("Local\\Airo.Show").as_ptr());
        if e.is_null() {
            return false;
        }
        SetEvent(e);
        CloseHandle(e);
        true
    }
}

pub fn acquire() -> Result<Instance, ()> {
    unsafe {
        // The show event is created BEFORE the mutex: a second
        // launch that lands between the two creations must
        // still find the event to signal. (With the mutex
        // first, that launch saw ALREADY_EXISTS, failed to open
        // a not-yet-created event, and exited silently.)
        let e = CreateEventW(std::ptr::null(), 0, 0, wide("Local\\Airo.Show").as_ptr());
        if e.is_null() {
            return Err(()); // fail closed
        }
        let m = CreateMutexW(std::ptr::null(), 0, wide("Local\\Airo").as_ptr());
        if m.is_null() {
            CloseHandle(e);
            return Err(());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            SetEvent(e);
            CloseHandle(e);
            CloseHandle(m);
            return Err(());
        }
        Ok(Instance { mutex: m, show: e })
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