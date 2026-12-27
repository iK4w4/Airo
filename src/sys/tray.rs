//! Tray icon: notify icon (no GUID identity — see below),
//! left-click
//! toggle, right-click menu, TaskbarCreated re-add.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, POINT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;

pub const WM_TRAY: u32 = 0x8001; // WM_APP + 1
                                 // NIN_SELECT | NINF_KEY: the icon chosen with the keyboard.
const NIN_KEYSELECT: u32 = 0x0401;
const ID_OPEN: usize = 1;
const ID_QUIT: usize = 2;
const ID_TRAY: usize = 3;
const ID_REMOVE: usize = 4;

static ICON_ADDED: AtomicBool = AtomicBool::new(false);

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    // No NIF_GUID: Windows binds a tray GUID to the exe's path,
    // so a portable exe that was moved lost its tray icon.
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = tray_icon();
    let tip = wide("Airo");
    nid.szTip[..tip.len().min(128)].copy_from_slice(&tip[..tip.len().min(128)]);
    nid
}

/// The tray icon, loaded once for the process.
fn tray_icon() -> HICON {
    static ICON: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *ICON.get_or_init(|| load_icon() as usize) as HICON
}

fn load_icon() -> HICON {
    unsafe {
        let inst: HINSTANCE =
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        // The embedded resource icon (first icon in the exe).
        let h = LoadImageW(
            inst,
            std::ptr::null::<u16>().wrapping_add(1),
            IMAGE_ICON,
            32,
            32,
            0,
        );
        if !h.is_null() {
            return h as HICON;
        }
        // Fallback: build from embedded raw pixels.
        raw_icon()
    }
}

/// Icon from the embedded raw pixels: the fallback used by both
/// the tray and the window when the exe carries no icon resource.
pub fn raw_icon() -> HICON {
    const PX: &[u8] = include_bytes!("../../assets/airo32.rgba");
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = 32;
        bmi.bmiHeader.biHeight = -32; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = 0; // BI_RGB
        let mut bits: *mut u8 = std::ptr::null_mut();
        let hdc = GetDC(std::ptr::null_mut());
        let color = CreateDIBSection(
            hdc,
            &bmi,
            0,
            &mut bits as *mut _ as *mut _,
            std::ptr::null_mut(),
            0,
        );
        ReleaseDC(std::ptr::null_mut(), hdc);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        // RGBA -> BGRA.
        for i in 0..32 * 32 {
            *bits.add(i * 4) = PX[i * 4 + 2];
            *bits.add(i * 4 + 1) = PX[i * 4 + 1];
            *bits.add(i * 4 + 2) = PX[i * 4];
            *bits.add(i * 4 + 3) = PX[i * 4 + 3];
        }
        let mask = CreateBitmap(32, 32, 1, 1, std::ptr::null());
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let h = CreateIconIndirect(&ii);
        DeleteObject(mask);
        DeleteObject(color);
        h
    }
}

/// Whether the icon is in the tray after an add attempt:
/// the add landed, or a stale icon from an Explorer restart
/// was already there and the modify landed on it.
fn tray_add_ok(add_rc: i32, modify_rc: Option<i32>) -> bool {
    add_rc != 0 || modify_rc.is_some_and(|rc| rc != 0)
}

/// Put the icon in the tray; true only when it is provably
/// there. The result used to be recorded as success either
/// way, so a refused add left no icon, no retry, and a
/// window that could hide to a tray that held nothing.
/// Callers that hide the window must check this (and retry
/// the add) instead of hiding on a false.
fn try_add(hwnd: HWND) -> bool {
    let mut nid = icon_data(hwnd);
    let ok = unsafe {
        // A stale icon from an Explorer restart may still exist.
        let add_rc = Shell_NotifyIconW(NIM_ADD, &nid);
        let modify_rc = if add_rc == 0 {
            Some(Shell_NotifyIconW(NIM_MODIFY, &nid))
        } else {
            None
        };
        let ok = tray_add_ok(add_rc, modify_rc);
        if ok {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
        ok
    };
    if ok {
        ICON_ADDED.store(true, Ordering::Relaxed);
    }
    ok
}

/// Retry state for a refused add: the window that wants the
/// icon, and a generation bumped by every new request and by
/// remove(), so a stale retry never re-adds after quit.
static RETRY_HWND: AtomicUsize = AtomicUsize::new(0);
static RETRY_GEN: AtomicU64 = AtomicU64::new(0);
static RETRYING: AtomicBool = AtomicBool::new(false);

/// How many retry attempts, and how far apart: about fifteen
/// seconds of Explorer coming back, then give up until the
/// next add (hide, or the next TaskbarCreated).
fn retry_attempts() -> u32 {
    30
}

pub fn add(hwnd: HWND) -> bool {
    if try_add(hwnd) {
        return true;
    }
    ICON_ADDED.store(false, Ordering::Relaxed);
    // One attempt used to be all there was: TaskbarCreated
    // fires while Explorer is still coming back, a refused
    // re-add then lost the icon for the whole session — and
    // a hidden window with no icon is stranded. Retry on a
    // side thread, bounded, so the UI never blocks on it.
    // The caller still sees this attempt's false (hide()
    // stays open), and the icon lands when Explorer accepts
    // it.
    RETRY_HWND.store(hwnd as usize, Ordering::Relaxed);
    RETRY_GEN.fetch_add(1, Ordering::Relaxed);
    if RETRYING.swap(true, Ordering::Relaxed) {
        return false; // The running retry picks the new request up.
    }
    std::thread::spawn(move || {
        let mut seen_gen = RETRY_GEN.load(Ordering::Relaxed);
        'retry: loop {
            let mut attempts = 0u32;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let gen = RETRY_GEN.load(Ordering::Relaxed);
                if gen != seen_gen {
                    // A newer request (or a remove) superseded
                    // this one: restart the budget for it.
                    seen_gen = gen;
                    attempts = 0;
                }
                let hwnd = RETRY_HWND.load(Ordering::Relaxed);
                if hwnd == 0 || attempts >= retry_attempts() {
                    break;
                }
                if unsafe { IsWindow(hwnd as HWND) } == 0 {
                    break;
                }
                // Re-check after IsWindow, immediately before
                // the add: remove() (quit) bumps the
                // generation and clears the hwnd, and a retry
                // that had already passed its checks re-added
                // the icon behind the quit, pointing at a
                // destroyed (possibly reused) window.
                if RETRY_GEN.load(Ordering::Relaxed) != seen_gen
                    || RETRY_HWND.load(Ordering::Relaxed) != hwnd
                {
                    seen_gen = RETRY_GEN.load(Ordering::Relaxed);
                    attempts = 0;
                    continue;
                }
                attempts += 1;
                if try_add(hwnd as HWND) {
                    // Quit landed during the add itself: its
                    // delete ran before the icon existed, so
                    // take the icon back down here.
                    if RETRY_GEN.load(Ordering::Relaxed) != seen_gen
                        || RETRY_HWND.load(Ordering::Relaxed) != hwnd
                    {
                        remove(hwnd as HWND);
                    }
                    break;
                }
            }
            // A request that landed while this thread was on
            // its way out saw RETRYING still set and spawned
            // nothing: pick it up instead of dropping it.
            if RETRY_HWND.load(Ordering::Relaxed) != 0
                && !ICON_ADDED.load(Ordering::Relaxed)
                && RETRY_GEN.load(Ordering::Relaxed) != seen_gen
            {
                seen_gen = RETRY_GEN.load(Ordering::Relaxed);
                continue 'retry;
            }
            break;
        }
        RETRYING.store(false, Ordering::Relaxed);
    });
    false
}

/// Whether the icon is provably in the tray right now.
/// Close-to-tray checks this first: with no icon there is
/// nothing to reopen from, so a close must quit for real
/// instead of hiding the window into the void.
pub fn is_added() -> bool {
    ICON_ADDED.load(Ordering::Relaxed)
}

pub fn remove(hwnd: HWND) {
    // Cancel any retry first: it must never re-add the icon
    // behind a quit.
    RETRY_HWND.store(0, Ordering::Relaxed);
    RETRY_GEN.fetch_add(1, Ordering::Relaxed);
    if ICON_ADDED.swap(false, Ordering::Relaxed) {
        let nid = icon_data(hwnd);
        unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    }
}

/// Handle WM_TRAY; returns true when the window should show.
pub fn on_message(lparam: LPARAM) -> TrayEvent {
    let event = (lparam as u32) & 0xffff;
    match event {
        // Version 4 sends both WM_RBUTTONUP and WM_CONTEXTMENU
        // for one right click; answering both opened the menu
        // twice in a row.
        WM_LBUTTONUP | NIN_KEYSELECT => TrayEvent::Toggle,
        WM_CONTEXTMENU => TrayEvent::Menu,
        _ => TrayEvent::None,
    }
}

pub enum TrayEvent {
    None,
    Toggle,
    Menu,
}

/// Show the tray menu at the cursor; returns the chosen command.
pub fn menu(hwnd: HWND, tray_on: bool) -> Option<u32> {
    unsafe {
        let m = CreatePopupMenu();
        if m.is_null() {
            return None;
        }
        AppendMenuW(m, MF_STRING, ID_OPEN, wide("Open Airo").as_ptr());
        AppendMenuW(
            m,
            MF_STRING | if tray_on { MF_CHECKED } else { MF_UNCHECKED },
            ID_TRAY,
            wide("Keep running in the tray when closed").as_ptr(),
        );
        AppendMenuW(m, MF_STRING, ID_REMOVE, wide("Remove all rules").as_ptr());
        AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(m, MF_STRING, ID_QUIT, wide("Quit").as_ptr());
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            m,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(m);
        // Documented requirement so the menu closes properly.
        PostMessageW(hwnd, WM_NULL, 0, 0);
        match cmd as usize {
            ID_OPEN => Some(1),
            ID_QUIT => Some(2),
            ID_TRAY => Some(3),
            ID_REMOVE => Some(4),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_add_is_not_recorded_as_success() {
        // Add landed: no modify needed.
        assert!(tray_add_ok(1, None));
        // Add refused, modify landed on the stale icon.
        assert!(tray_add_ok(0, Some(1)));
        // Both refused: no icon, whatever the caller hoped.
        assert!(!tray_add_ok(0, Some(0)));
        assert!(!tray_add_ok(0, None));
    }

    #[test]
    fn a_refused_add_retries_bounded_not_forever() {
        // About fifteen seconds of 500 ms retries: long
        // enough for Explorer to come back after a restart,
        // never an unbounded thread.
        assert_eq!(retry_attempts(), 30);
    }
}
