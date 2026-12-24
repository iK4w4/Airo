//! Tray icon: notify icon (no GUID identity — see below),
//! left-click
//! toggle, right-click menu, TaskbarCreated re-add.

use std::sync::atomic::{AtomicBool, Ordering};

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

pub fn add(hwnd: HWND) {
    let mut nid = icon_data(hwnd);
    unsafe {
        // A stale icon from an Explorer restart may still exist.
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }
    ICON_ADDED.store(true, Ordering::Relaxed);
}

pub fn remove(hwnd: HWND) {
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
            wide("Minimize to tray").as_ptr(),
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
