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
        let m = CreateMutexW(std::ptr::null(), 0, wide("Local\\Airo").as_ptr());
        if m.is_null() {
            return Err(()); // fail closed
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let e = OpenEventW(EVENT_MODIFY_STATE, 0, wide("Local\\Airo.Show").as_ptr());
            if !e.is_null() {
                SetEvent(e);
                CloseHandle(e);
            }
            CloseHandle(m);
            return Err(());
        }
        let e = CreateEventW(std::ptr::null(), 0, 0, wide("Local\\Airo.Show").as_ptr());
        if e.is_null() {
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