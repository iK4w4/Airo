//! The window: creation, the message loop, double-buffered
//! painting, and dispatch. System work never happens here —
//! clicks become commands for the control thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{App, Cmd, UpdatePhase};
use crate::core::config::explorer_exe;
use crate::core::confirm::{Confirm, ConfirmAction};
use crate::core::diag::Report;
use crate::core::layout::{self, Rect};
use crate::core::settings::Mode;
use crate::core::textedit::{self, TextEdit};
use crate::model::{EngineState, Snapshot, TweakPhase};
use crate::sys::{single, tray, wide};

use super::chrome;
use super::state::{ring_rect, Act, FieldKind, LayerKind, Prompt, Tab, TextAct, UiState};
use super::theme::{self, Fonts};
use super::views;

const WM_SHOWAPP: u32 = 0x8002; // WM_APP + 2
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_TICK: usize = 1;
const TIMER_TIP: usize = 2;
const TIMER_CARET: usize = 3;
// DWM: prefer rounded window corners on Windows 11 (attribute
// is ignored on Windows 10).
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: i32 = 2;
const VK_CONTROL: i32 = 0x11;
const VK_SHIFT: i32 = 0x10;

const RATE_PRESETS: [u32; 8] = [50, 100, 250, 500, 1000, 2500, 5000, 10000];

struct Ctx {
    app: Arc<App>,
    ui: UiState,
    fonts: Fonts,
    mem: HDC,
    bmp: HBITMAP,
    old_bmp: HBITMAP,
    w: i32,
    h: i32,
    tracking_leave: bool,
    taskbar_created: u32,
    /// Hidden to the tray by hide(), cleared by show(). A
    /// WM_CLOSE that arrives while already hidden must quit
    /// for real, never re-hide into a tray the user may
    /// have no way back from.
    hidden_to_tray: bool,
    /// Last WM_SIZE state (SIZE_RESTORED/MINIMIZED/
    /// MAXIMIZED): restoring from minimized/maximized is
    /// when a stale off-screen normal rect surfaces, so
    /// that transition re-checks the window is on-screen.
    last_size_state: u32,
    /// Snapshot sequence of the last paint.
    painted_seq: u64,
    /// The diagnostics report, rebuilt when the snapshot changes.
    report: Report,
}

impl Ctx {
    fn new(app: Arc<App>, hwnd: HWND) -> Self {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let mut ui = UiState::new();
        ui.dpi = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        {
            let st = crate::sys::lock(&app.state);
            ui.zoom = st.settings.zoom.clamp(80, 200) as f32 / 100.0;
            ui.sort = st.settings.sort;
            ui.sort_desc = st.settings.sort_desc;
        }
        ui.rescale();
        // The system caret blink interval: 0 and INFINITE
        // mean the caret never blinks.
        ui.caret_blink_ms = textedit::blink_ms(unsafe { GetCaretBlinkTime() });
        let scale = ui.scale;
        let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        Self {
            app,
            ui,
            fonts: Fonts::new(scale),
            mem: std::ptr::null_mut(),
            bmp: std::ptr::null_mut(),
            old_bmp: std::ptr::null_mut(),
            w: 0,
            h: 0,
            tracking_leave: false,
            taskbar_created,
            hidden_to_tray: false,
            last_size_state: SIZE_RESTORED,
            painted_seq: u64::MAX,
            report: Report::default(),
        }
    }

    fn resize(&mut self, hdc: HDC, w: i32, h: i32) {
        if w == self.w && h == self.h && !self.mem.is_null() {
            return;
        }
        unsafe {
            if !self.mem.is_null() {
                SelectObject(self.mem, self.old_bmp);
                DeleteObject(self.bmp);
                DeleteDC(self.mem);
            }
            self.mem = CreateCompatibleDC(hdc);
            self.bmp = CreateCompatibleBitmap(hdc, w.max(1), h.max(1));
            self.old_bmp = SelectObject(self.mem, self.bmp);
        }
        self.w = w;
        self.h = h;
    }

    fn snap(&self) -> Arc<Snapshot> {
        crate::sys::lock(&self.app.snap).clone()
    }
}

pub fn run(app: Arc<App>, instance: &single::Instance) -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide("AiroWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            // No CS_DBLCLKS: a quick second click is a second
            // click (Block twice = unblocked), never a different
            // action on the row underneath.
            style: 0,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszClassName: class.as_ptr(),
            hIcon: load_exe_icon(hinst),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        let app_ptr = Box::into_raw(Box::new(app.clone()));
        // Open at the logical size times the real scale (screen
        // DPI x saved zoom), never larger than the work area,
        // centred in the primary work area at an explicit
        // position. CW_USEDEFAULT discarded the origin: the
        // size was clamped but Windows chose where, and after
        // an in-app update that left a live process with its
        // window off-screen and unclosable.
        let zoom = crate::sys::lock(&app.state).settings.zoom as f32 / 100.0;
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0;
        let scale0 = if dpi > 0.0 { dpi * zoom } else { zoom };
        let work = primary_work_rect();
        let placed =
            layout::centered_window_rect((1040.0 * scale0) as i32, (680.0 * scale0) as i32, work);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Airo").as_ptr(),
            WS_OVERLAPPEDWINDOW,
            placed.x,
            placed.y,
            placed.w,
            placed.h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            app_ptr as *const _,
        );
        if hwnd.is_null() {
            // Never silent: a windowless process with no word
            // is the stranded state every rescue above exists
            // to prevent. Log it and say it in the foreground;
            // main's shutdown then restores and exits cleanly.
            let err = windows_sys::Win32::Foundation::GetLastError();
            app.store
                .log_line(&format!("window creation failed (error {err})"));
            drop(Box::from_raw(app_ptr));
            let text = wide(
                "Airo could not create its window, so it will close. Your settings and rules are saved; open Airo again to continue.",
            );
            let caption = wide("Airo");
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
            );
            return std::ptr::null_mut();
        }
        // Dark title bar and rounded corners where supported.
        let on: i32 = 1;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &on as *const _ as *const _,
            4,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const _,
            4,
        );
        app.hwnd.store(hwnd as usize, Ordering::Relaxed);
        app.store.log_line(&format!(
            "window placed at ({}, {}) {}x{} in work area ({}, {}) {}x{}",
            placed.x, placed.y, placed.w, placed.h, work.x, work.y, work.w, work.h
        ));
        // Show (and paint) before the tray icon: a tray add
        // that stalls or fails must never be what stands
        // between a started process and a visible window.
        ShowWindow(hwnd, SW_SHOW);
        ensure_on_screen(hwnd, Some(&app));
        // Foreground too, like show(): a relaunched copy
        // (update, rollback, recovery) whose parent lost the
        // foreground during shutdown otherwise opens behind
        // whatever the user clicked meanwhile — on-screen
        // but unseen, the stranded feeling again.
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }
        UpdateWindow(hwnd);
        tray::add(hwnd);
        SetTimer(hwnd, TIMER_TICK, 500, None);

        // Second-launch show requests arrive on this event.
        let show_handle = instance.handle() as usize;
        let hwnd_usize = hwnd as usize;
        let show_app = app.clone();
        std::thread::spawn(move || loop {
            // A bounded wait so the thread can notice the window
            // is gone: a second launch after quit used to post to
            // a destroyed handle forever. The quit flags are
            // checked again after IsWindow, immediately before
            // the post: every destroy path sets window_gone
            // first, so a handle destroyed (and possibly reused
            // by a stranger window) between the check and the
            // post is never posted to.
            let r = windows_sys::Win32::System::Threading::WaitForSingleObject(
                show_handle as *mut _,
                500,
            );
            if show_app.window_gone.load(Ordering::Relaxed) || show_app.stop.load(Ordering::Relaxed)
            {
                break;
            }
            if r != 0 {
                continue;
            }
            if IsWindow(hwnd_usize as *mut _) == 0
                || show_app.window_gone.load(Ordering::Relaxed)
                || show_app.stop.load(Ordering::Relaxed)
            {
                break;
            }
            PostMessageW(hwnd_usize as *mut _, WM_SHOWAPP, 0, 0);
        });

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        hwnd
    }
}

/// The primary monitor's work area, origin included: a
/// taskbar on the top or left offsets it, and placement
/// that ignores the offset parks the title bar under it.
fn primary_work_rect() -> Rect {
    unsafe {
        let mut wa: RECT = std::mem::zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut _ as *mut _, 0) == 0
            || wa.right <= wa.left
            || wa.bottom <= wa.top
        {
            return Rect::new(0, 0, 1024, 768);
        }
        Rect::new(wa.left, wa.top, wa.right - wa.left, wa.bottom - wa.top)
    }
}

/// The work area of the monitor the window is actually on
/// (nearest when it straddles), for the min-track and zoom
/// clamps: clamping against the primary alone shrank the
/// window to a smaller primary while it sat on a larger
/// side monitor, and let it outgrow a smaller one.
fn work_area_for(hwnd: HWND) -> (i32, i32) {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            if let Some((work, _)) = monitor_work(hmon) {
                return (work.w.max(320), work.h.max(240));
            }
        }
    }
    let wa = primary_work_rect();
    (wa.w.max(320), wa.h.max(240))
}

fn rect_of(rc: RECT) -> Rect {
    Rect::new(rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
}

fn rect_win(r: Rect) -> RECT {
    RECT {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}

/// The window's rect: the placement's normal rect while
/// minimized (GetWindowRect then reports the minimized
/// parking spot near -32000, not where it will restore).
fn window_rect(hwnd: HWND) -> Option<Rect> {
    unsafe {
        if IsIconic(hwnd) != 0 {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0 {
                return Some(rect_of(wp.rcNormalPosition));
            }
            return None;
        }
        let mut rc: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rc) != 0 {
            Some(rect_of(rc))
        } else {
            None
        }
    }
}

/// One monitor's work area and whether it is the primary.
fn monitor_work(hmon: HMONITOR) -> Option<(Rect, bool)> {
    unsafe {
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        // MONITORINFOF_PRIMARY.
        Some((rect_of(mi.rcWork), mi.dwFlags & 1 != 0))
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rc: *mut RECT,
    data: LPARAM,
) -> i32 {
    unsafe {
        let list = &mut *(data as *mut Vec<(usize, Rect, bool)>);
        if let Some((work, primary)) = monitor_work(hmon) {
            list.push((hmon as usize, work, primary));
        }
        1
    }
}

/// Every monitor's work area, the one nearest `win` first
/// and the primary next, so the pure clamp's ties land on
/// the nearest/primary screen. Falls back to the nearest
/// monitor alone, then the primary work area, when
/// enumeration comes back empty.
fn work_rects_for(win: Rect) -> Vec<Rect> {
    unsafe {
        let rc = rect_win(win);
        let nearest = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let mut monitors: Vec<(usize, Rect, bool)> = Vec::new();
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_monitor_proc),
            &mut monitors as *mut _ as LPARAM,
        );
        if monitors.is_empty() {
            if !nearest.is_null() {
                if let Some((work, _)) = monitor_work(nearest) {
                    return vec![work];
                }
            }
            return vec![primary_work_rect()];
        }
        let rank = |(hmon, _, primary): &(usize, Rect, bool)| {
            if *hmon == nearest as usize {
                0
            } else if *primary {
                1
            } else {
                2
            }
        };
        monitors.sort_by_key(rank);
        monitors.into_iter().map(|(_, work, _)| work).collect()
    }
}

/// Whether the title strip is grabbable on some screen
/// (the pure core's criterion). An unreadable rect counts
/// as off-screen: rescue (show and clamp) beats hiding a
/// window nobody can find.
fn window_on_screen(hwnd: HWND) -> bool {
    match window_rect(hwnd) {
        // A maximized window overhangs its work area by the
        // frame border: judged by the normal strip rule it
        // always read off-screen, so a tray click "rescued"
        // (un-maximized) it instead of hiding it.
        Some(win) if unsafe { IsZoomed(hwnd) } != 0 => {
            layout::maximized_on_screen(win, &work_rects_for(win))
        }
        Some(win) => layout::title_strip_visible(win, &work_rects_for(win)),
        None => false,
    }
}

/// Pull the window back on-screen when it is not: partial
/// clamps inside, oversized shrinks, fully off centres on
/// the nearest monitor (layout::clamp_window_rect decides;
/// this only reads geometry and applies the verdict).
/// Minimized windows are left alone — show() restores
/// first, then calls this, so the restored rect is what
/// gets clamped. Maximized windows are left alone while
/// their title strip is visible (the maximized rect
/// overhangs the work area by its frame borders on
/// purpose); a maximized window with no visible title
/// strip is restored and clamped like any other.
fn ensure_on_screen(hwnd: HWND, app: Option<&App>) {
    unsafe {
        if IsIconic(hwnd) != 0 {
            return;
        }
        // A hidden window is never shown by a rescue: the
        // maximized branch below restores, and SW_RESTORE on
        // a tray-hidden window surfaces it unprompted (a
        // display change while hidden did exactly that).
        // show() unhides first and calls this after, so the
        // clamp is only deferred to the moment it is wanted.
        if IsWindowVisible(hwnd) == 0 {
            return;
        }
        let Some(mut win) = window_rect(hwnd) else {
            return;
        };
        let mut works = work_rects_for(win);
        if IsZoomed(hwnd) != 0 {
            if layout::maximized_on_screen(win, &works) {
                return;
            }
            ShowWindow(hwnd, SW_RESTORE);
            let Some(restored) = window_rect(hwnd) else {
                return;
            };
            win = restored;
            works = work_rects_for(win);
        }
        let fixed = layout::clamp_window_rect(win, &works);
        if fixed != win {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                fixed.x,
                fixed.y,
                fixed.w,
                fixed.h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if let Some(app) = app {
                app.store.log_line(&format!(
                    "window rescued on-screen: ({}, {}) {}x{} -> ({}, {}) {}x{}",
                    win.x, win.y, win.w, win.h, fixed.x, fixed.y, fixed.w, fixed.h
                ));
            }
        }
    }
}

fn load_exe_icon(hinst: windows_sys::Win32::Foundation::HINSTANCE) -> HICON {
    // The embedded resource icon (first icon in the exe); when
    // the build had no resource compiler, fall back to the raw
    // pixels the tray already uses, so the title bar is never
    // blank.
    unsafe {
        let h = LoadImageW(
            hinst,
            std::ptr::null::<u16>().wrapping_add(1),
            IMAGE_ICON,
            32,
            32,
            0,
        ) as HICON;
        if !h.is_null() {
            h
        } else {
            tray::raw_icon()
        }
    }
}

fn xy(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam as u32 & 0xffff) as i16 as i32,
        ((lparam as u32 >> 16) & 0xffff) as i16 as i32,
    )
}

fn invalidate(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// Set once a wndproc panic has been caught: every later
/// message takes the minimal path below, so the destroy
/// the panic handler starts cannot re-enter the code that
/// just panicked.
static WNDPROC_PANICKED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if WNDPROC_PANICKED.load(Ordering::Relaxed) {
            if msg == WM_DESTROY {
                tray::remove(hwnd);
                KillTimer(hwnd, TIMER_TICK);
                PostQuitMessage(0);
                return 0;
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        // A panic unwinding out of a wndproc aborts the
        // process: the normal shutdown (save, restore
        // tweaks, remove rules) never ran. Catch it, log,
        // and close the window so the message loop ends
        // and main shuts down the ordinary way.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wndproc_inner(hwnd, msg, wparam, lparam)
        })) {
            Ok(r) => r,
            Err(_) => {
                WNDPROC_PANICKED.store(true, Ordering::Relaxed);
                if msg != WM_NCCREATE && msg != WM_DESTROY {
                    // Best effort only, itself guarded: the
                    // ctx may be mid-mutation, and a second
                    // panic here would abort after all.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Ctx;
                        if !ctx_ptr.is_null() {
                            let ctx = &*ctx_ptr;
                            ctx.app.window_gone.store(true, Ordering::Relaxed);
                            ctx.app.store.log_line(
                                "window handler panicked; closing so rules save and restore",
                            );
                        }
                    }));
                }
                if msg == WM_NCCREATE || msg == WM_DESTROY || IsWindow(hwnd) == 0 {
                    // Creation/destruction already half-done:
                    // destroying again would re-enter (and a
                    // failed CreateWindow must not see its
                    // create-params box dropped twice). Quit
                    // the loop; main's shutdown destroys the
                    // window through the minimal path above.
                    PostQuitMessage(0);
                } else {
                    // Sends WM_DESTROY, which the panicked
                    // branch answers with PostQuitMessage.
                    DestroyWindow(hwnd);
                }
                0
            }
        }
    }
}

unsafe extern "system" fn wndproc_inner(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lparam as *const CREATESTRUCTW);
            let app = Box::from_raw(cs.lpCreateParams as *mut Arc<App>);
            let ctx = Box::new(Ctx::new((*app).clone(), hwnd));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(ctx) as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Ctx;
        if ctx_ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ctx = &mut *ctx_ptr;
        if msg == ctx.taskbar_created && msg != 0 {
            // Explorer restarted: the tray icon must be re-added.
            tray::add(hwnd);
            return 0;
        }
        match msg {
            WM_PAINT => {
                paint(ctx, hwnd);
                0
            }
            WM_ERASEBKGND => 1,
            WM_SIZE => {
                // Restored/maximized counts as visible again
                // only if actually shown; minimized never does.
                if wparam as u32 == SIZE_MINIMIZED {
                    ctx.app.visible.store(false, Ordering::Relaxed);
                } else if IsWindowVisible(hwnd) != 0 {
                    ctx.app.visible.store(true, Ordering::Relaxed);
                }
                // Restoring from minimized/maximized (taskbar
                // click, restore button) surfaces the normal
                // rect, which may point at a monitor that is
                // gone: rescue it now. Plain resizes keep the
                // state, so dragging an edge off-screen is
                // never fought. State updates before the
                // rescue, whose SetWindowPos re-enters here.
                let prev_size_state = ctx.last_size_state;
                ctx.last_size_state = wparam as u32;
                if wparam as u32 == SIZE_RESTORED
                    && matches!(prev_size_state, SIZE_MINIMIZED | SIZE_MAXIMIZED)
                {
                    ensure_on_screen(hwnd, Some(&ctx.app));
                }
                let (w, h) = xy(lparam);
                let hdc = GetDC(hwnd);
                ctx.resize(hdc, w as u16 as i32, h as u16 as i32);
                ReleaseDC(hwnd, hdc);
                // The notes box changed size with the window:
                // re-clamp the stored scroll to the range the
                // last paint measured, so Page Up after a
                // grow does not jump from a stale offset past
                // the end. The next paint measures the new
                // range and scroll_update clamps again.
                if let Some(Prompt::Update { scroll }) = &mut ctx.ui.prompt {
                    *scroll = (*scroll).clamp(0, ctx.ui.update_max_scroll.max(0));
                }
                invalidate(hwnd);
                0
            }
            WM_GETMINMAXINFO => {
                // The designed minimum, but never more than the
                // screen: at high zoom the scaled minimum used to
                // exceed the monitor and the window could not fit.
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                let s = ctx.ui.scale;
                let (ww, wh) = work_area_for(hwnd);
                mmi.ptMinTrackSize.x = ((layout::MIN_W as f32 * s) as i32).min(ww);
                mmi.ptMinTrackSize.y = ((layout::MIN_H as f32 * s) as i32).min(wh);
                0
            }
            WM_DPICHANGED => {
                let dpi = (wparam as u32) & 0xffff;
                ctx.ui.dpi = dpi as f32 / 96.0;
                ctx.ui.rescale();
                ctx.fonts = Fonts::new(ctx.ui.scale);
                let rc = &*(lparam as *const RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    rc.left,
                    rc.top,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                // The suggested rect is scaled for the new
                // DPI, not promised on-screen: on a smaller
                // monitor it can overflow past the edge.
                ensure_on_screen(hwnd, Some(&ctx.app));
                0
            }
            WM_DISPLAYCHANGE => {
                // A monitor went away or the resolution
                // changed: the window may now sit where no
                // screen is. Rescue it (hidden windows too —
                // the next show then lands on-screen).
                ensure_on_screen(hwnd, Some(&ctx.app));
                0
            }
            WM_TIMER => {
                if wparam == TIMER_TICK {
                    if !ctx.ui.caret_timer_on && field_active(ctx) {
                        caret_poke(ctx, hwnd);
                    }
                    // Repaint only when there is something new.
                    if ctx.snap().seq != ctx.painted_seq {
                        invalidate(hwnd);
                    }
                } else if wparam == TIMER_TIP {
                    KillTimer(hwnd, TIMER_TIP);
                    invalidate(hwnd);
                } else if wparam == TIMER_CARET {
                    if field_active(ctx) {
                        ctx.ui.caret_on = !ctx.ui.caret_on;
                        invalidate(hwnd);
                    } else {
                        KillTimer(hwnd, TIMER_CARET);
                        ctx.ui.caret_timer_on = false;
                        ctx.ui.caret_on = true;
                    }
                }
                0
            }
            WM_SETCURSOR => {
                // Hand over anything clickable, I-beam over text
                // fields, arrow elsewhere. The class cursor alone
                // gave no affordance at all.
                if (lparam & 0xffff) as u32 == HTCLIENT {
                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    ScreenToClient(hwnd, &mut pt);
                    let cur = match ctx
                        .ui
                        .hit_top(pt.x, pt.y)
                        .and_then(|i| ctx.ui.regions.get(i))
                    {
                        Some(r) => match r.act {
                            Act::SearchFocus | Act::RateEdit | Act::PromptField => IDC_IBEAM,
                            Act::None | Act::Info(_) | Act::InfoDay(_) => IDC_ARROW,
                            _ => IDC_HAND,
                        },
                        None => IDC_ARROW,
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), cur));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_MOUSEMOVE => {
                let (x, y) = xy(lparam);
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    ctx.tracking_leave = true;
                }
                let moved = ctx.ui.mouse != Some((x, y));
                ctx.ui.mouse = Some((x, y));
                if let Some(kind) = ctx.ui.field_drag {
                    drag_caret_to(ctx, kind, x);
                    ctx.ui.caret_on = true;
                    invalidate(hwnd);
                    return 0;
                }
                if ctx.ui.update_drag.is_some() {
                    update_drag_to(ctx, y);
                    invalidate(hwnd);
                    return 0;
                }
                if ctx.ui.drag_scroll.is_some() {
                    drag_to(ctx, y);
                    invalidate(hwnd);
                    return 0;
                }
                // No hover or tooltips for controls buried
                // under an overlay: only the topmost open
                // layer's regions may light up (the detail
                // buttons stay dark behind the schedule
                // editor, the editor's behind the prompt).
                let h = ctx.ui.hit_top(x, y);
                if ctx.ui.set_hover(h) {
                    invalidate(hwnd);
                    SetTimer(
                        hwnd,
                        TIMER_TIP,
                        (super::state::TIP_DELAY.as_millis() + 50) as u32,
                        None,
                    );
                } else if moved && ctx.ui.active_tip().is_some() {
                    invalidate(hwnd); // the bubble follows the pointer
                }
                0
            }
            WM_MOUSELEAVE => {
                ctx.tracking_leave = false;
                ctx.ui.mouse = None;
                if ctx.ui.set_hover(None) {
                    invalidate(hwnd);
                }
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = xy(lparam);
                // Update notes scrollbar first: thumb drag,
                // track click jumps, like the list scrollbar.
                if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
                    if let Some((track, thumb, grab, total_h, view_h)) = ctx.ui.update_scrollbar {
                        if grab.contains(x, y) {
                            let grab_dy = if thumb.contains(x, y) {
                                y - thumb.y
                            } else {
                                thumb.h / 2
                            };
                            ctx.ui.update_drag = Some((grab_dy, track, total_h, view_h));
                            update_drag_to(ctx, y);
                            SetCapture(hwnd);
                            invalidate(hwnd);
                            return 0;
                        }
                    }
                }
                // Scrollbar first: thumb drag, track click jumps.
                if !ctx.ui.modal() && ctx.ui.sched_edit.is_none() && ctx.ui.detail.is_none() {
                    if let Some((track, thumb, grab, total_h, list_h, slot)) = ctx.ui.scrollbar {
                        // The grab strip is clamped to the
                        // gutter when painted: it never eats
                        // into the rows beside it.
                        if grab.contains(x, y) {
                            let grab_dy = if thumb.contains(x, y) {
                                y - thumb.y
                            } else {
                                thumb.h / 2
                            };
                            ctx.ui.drag_scroll = Some((slot, grab_dy, track, total_h, list_h));
                            drag_to(ctx, y);
                            SetCapture(hwnd);
                            invalidate(hwnd);
                            return 0;
                        }
                    }
                }
                click(ctx, hwnd, x, y);
                caret_poke(ctx, hwnd);
                0
            }
            WM_LBUTTONUP => {
                if ctx.ui.drag_scroll.take().is_some()
                    || ctx.ui.update_drag.take().is_some()
                    || ctx.ui.field_drag.take().is_some()
                {
                    ReleaseCapture();
                    invalidate(hwnd);
                }
                0
            }
            // Capture lost mid-drag (Alt+Tab, tray hide): the
            // drag ends here, or the next plain mousemove would
            // scroll with no button held.
            WM_CAPTURECHANGED => {
                ctx.ui.drag_scroll = None;
                ctx.ui.update_drag = None;
                ctx.ui.field_drag = None;
                0
            }
            WM_RBUTTONUP => {
                // A modal prompt or the schedule editor owns the
                // mouse; a right-click must not open a context
                // menu behind it (or replace the pending confirm).
                if ctx.ui.modal() || ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some() {
                    return 0;
                }
                let (x, y) = xy(lparam);
                let hit = ctx.ui.hit(x, y);
                // Focus follows the right-click like a left
                // click, ring hidden: the menu acts on this
                // row, so Enter afterwards must not re-fire
                // whatever Tab last touched elsewhere. Empty
                // space clears focus, as a left click does.
                let row_act = hit
                    .map(|i| ctx.ui.regions[i].act.clone())
                    .unwrap_or(Act::None);
                ctx.ui.focus_from_click(hit, &row_act);
                if let Some(i) = hit {
                    if let Some(act) = ctx.ui.regions[i].ctx.clone() {
                        ctx.ui.menu_at = Some((x, y));
                        dispatch(ctx, hwnd, act);
                    }
                }
                invalidate(hwnd);
                0
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam >> 16) & 0xffff) as i16 as i32;
                if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
                    if GetKeyState(VK_CONTROL) >= 0 {
                        let step = -delta * layout::row_height(ctx.ui.scale) * 3 / 2 / 120;
                        scroll_update(ctx, step);
                        invalidate(hwnd);
                    }
                    return 0;
                }
                if ctx.ui.modal() || ctx.ui.detail.is_some() {
                    return 0;
                }
                if ctx.ui.sched_edit.is_some() && GetKeyState(VK_CONTROL) >= 0 {
                    return 0;
                }
                if GetKeyState(VK_CONTROL) < 0 {
                    let step = if delta > 0 { 0.1 } else { -0.1 };
                    apply_zoom(ctx, hwnd, ctx.ui.zoom + step);
                    return 0;
                }
                // Proportional, so touchpads that send small
                // deltas scroll too (integer division by 120
                // used to round them away to nothing).
                let rh = layout::row_height(ctx.ui.scale);
                let step = -delta * rh * 3 / 2 / 120;
                scroll_by(ctx, hwnd, step);
                0
            }
            WM_CHAR => {
                char_input(ctx, hwnd, wparam as u32);
                caret_poke(ctx, hwnd);
                0
            }
            WM_KEYDOWN => {
                key_down(ctx, hwnd, wparam as u32, lparam & (1 << 30) != 0);
                caret_poke(ctx, hwnd);
                0
            }
            // F10 arrives as a system key; only Shift+F10 (and
            // the Menu key, if it lands here) is ours. Alt+F4
            // and friends keep their default handling.
            WM_SYSKEYDOWN if layout::is_context_menu_key(wparam as u32, GetKeyState(0x10) < 0) => {
                key_down(ctx, hwnd, wparam as u32, lparam & (1 << 30) != 0);
                0
            }
            WM_SYSCOMMAND => {
                if (wparam & 0xfff0) == SC_MINIMIZE as usize {
                    let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                    // Same guard as WM_CLOSE: hide only when
                    // the icon provably exists, else minimize
                    // normally — hiding with no tray icon
                    // strands a live process with no way back.
                    if tray_on && tray::is_added() {
                        hide(ctx, hwnd);
                        return 0;
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION => {
                // Windows is ending the session: restore and
                // save now, inside the handler. Once it
                // returns the process may be terminated at
                // any moment, so posting a quit and cleaning
                // up in main would race the kill — the power
                // plan and NIC tweaks would stay applied
                // across the reboot. wParam FALSE means the
                // shutdown was cancelled: carry on untouched.
                if crate::core::policy::session_end_step(false, wparam)
                    == crate::core::policy::SessionEnd::CleanupNow
                {
                    ctx.app.cancel_update_for_quit();
                    if ctx.app.healthy_proof() {
                        let _ = crate::sys::updater::confirm_healthy();
                    }
                    ctx.app.stop.store(true, Ordering::Relaxed);
                    // Stop the rate engine too, the same way
                    // normal shutdown does (main): flag plus
                    // wake, without publishing an empty
                    // policy, so held packets hand back under
                    // the real rules and the capture closes
                    // fail-open. No join here — the window
                    // owns no engine handle, and session end
                    // has a time budget; the restore below
                    // runs while the engine flushes, then a
                    // short bounded wait checks it landed.
                    ctx.app.engine.stop.store(true, Ordering::Relaxed);
                    {
                        let g = crate::sys::lock(&ctx.app.engine.wake_m);
                        ctx.app.engine.wake.notify_all();
                        drop(g);
                    }
                    let failures = crate::app::save_and_restore(&ctx.app);
                    // Bounded: at most about a second past the
                    // restore, waiting on the capture itself
                    // (session_live, set before open) — applied/
                    // state can read "down" mid-restart while a
                    // capture is still opening. A wedged engine
                    // must not eat the whole session-end budget;
                    // Windows ending the session closes the
                    // capture either way.
                    if !ctx
                        .app
                        .engine
                        .stop_and_wait(std::time::Duration::from_secs(1))
                    {
                        ctx.app
                            .store
                            .log_line("traffic engine still stopping at session end; continuing");
                    }
                    for failure in &failures {
                        ctx.app.store.log_line(&format!(
                            "Game Boost tweak not restored at session end: {failure}"
                        ));
                    }
                    ctx.app.store.log_line(if failures.is_empty() {
                        "Windows session ending; restored and saved"
                    } else {
                        "Windows session ending; saved, some tweaks not restored (above)"
                    });
                }
                0
            }
            WM_CLOSE => {
                if wparam != 0 {
                    // Install close: only the live generation
                    // token closes for real, claimed by CAS so
                    // the abort path cannot also win and
                    // discard the staged update under main's
                    // shutdown. A stale token (the close timed
                    // out and aborted) is ignored, so the
                    // window never vanishes later.
                    let token = wparam as u64;
                    if ctx
                        .app
                        .install_close_gen
                        .compare_exchange(
                            token,
                            token | crate::app::INSTALL_CLOSE_CLAIMED,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                    {
                        ctx.app.window_closed_cleanly.store(true, Ordering::Relaxed);
                        ctx.app.window_gone.store(true, Ordering::Relaxed);
                        DestroyWindow(hwnd);
                    }
                    return 0;
                }
                let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                // Close hides to the tray only when there is
                // a tray to come back from and the window is
                // not already hidden there. Already hidden,
                // or no icon in the tray: this close quits
                // for real — re-hiding would strand a live
                // process with no window and no way back,
                // which is how an updated copy ended up
                // killed and rolled back.
                if tray_on
                    && !ctx.app.stop.load(Ordering::Relaxed)
                    && !ctx.hidden_to_tray
                    && tray::is_added()
                {
                    hide(ctx, hwnd);
                } else {
                    ctx.app.cancel_update_for_quit();
                    ctx.app.window_closed_cleanly.store(true, Ordering::Relaxed);
                    ctx.app.window_gone.store(true, Ordering::Relaxed);
                    DestroyWindow(hwnd);
                }
                0
            }
            tray::WM_TRAY => {
                match tray::on_message(wparam, lparam) {
                    tray::TrayEvent::Toggle => {
                        // Hide only a window the user can see:
                        // visible but off-screen must show
                        // (and clamp back), never hide further
                        // into the void.
                        if IsWindowVisible(hwnd) != 0
                            && IsIconic(hwnd) == 0
                            && window_on_screen(hwnd)
                        {
                            hide(ctx, hwnd);
                        } else {
                            show(ctx, hwnd);
                        }
                    }
                    tray::TrayEvent::Menu(anchor) => {
                        let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                        match tray::menu(hwnd, tray_on, anchor) {
                            Some(1) => show(ctx, hwnd),
                            Some(2) => quit(ctx, hwnd),
                            Some(3) => ctx.app.send(Cmd::Tray(!tray_on)),
                            Some(4) => {
                                // The confirm is drawn in the window,
                                // so the window has to be visible.
                                show(ctx, hwnd);
                                remove_all(ctx, hwnd);
                            }
                            _ => {}
                        }
                    }
                    tray::TrayEvent::None => {}
                }
                0
            }
            WM_SHOWAPP => {
                show(ctx, hwnd);
                0
            }
            WM_DESTROY => {
                ctx.app.window_gone.store(true, Ordering::Relaxed);
                tray::remove(hwnd);
                KillTimer(hwnd, TIMER_TICK);
                let ctx_box = Box::from_raw(ctx_ptr);
                if !ctx_box.mem.is_null() {
                    SelectObject(ctx_box.mem, ctx_box.old_bmp);
                    DeleteObject(ctx_box.bmp);
                    DeleteDC(ctx_box.mem);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// One scroll step, clamped at the top. Saturating: End
/// steps by i32::MAX / 4 and key repeat fires it again and
/// again while held, so plain addition wrapped past
/// i32::MAX into a negative scroll the views then clamped
/// to the top — holding End jumped back to the start.
fn scroll_add(current: i32, dy: i32) -> i32 {
    current.saturating_add(dy).max(0)
}

fn scroll_by(ctx: &mut Ctx, hwnd: HWND, dy: i32) {
    let ti = ctx.ui.tab_index();
    // Views clamp to their own maximum when they paint.
    ctx.ui.scroll[ti] = scroll_add(ctx.ui.scroll[ti], dy);
    invalidate(hwnd);
}

/// Drop keyboard focus identity when a layer closes, so a
/// later Enter cannot resolve a dead layer's control.
fn clear_focus(ui: &mut UiState) {
    ui.focus = None;
    ui.focus_act = None;
    ui.focus_visible = false;
}

/// Enter the search box, by click, Ctrl+F, type-to-search
/// or paste: keyboard focus identity moves with it. It
/// used to stay on whatever Tab last touched, so the ring
/// sat on that control while typing, and Enter after
/// leaving the search re-fired it blind.
fn focus_search(ui: &mut UiState) {
    ui.search_focus = true;
    ui.focus = None;
    ui.focus_act = Some(Act::SearchFocus);
    // Entering the search selects the query whole, like
    // Explorer's: typing replaces it, an arrow collapses
    // to an end to tweak it. A click places the caret
    // after this and overrides the selection.
    ui.search_edit().select_all();
}

/// Which field has the keyboard right now, honoring the
/// layers: a prompt field (unless its buttons have focus),
/// else the rate box, else the search. A buried field
/// under the schedule editor or detail panel has nothing.
fn active_field(ctx: &Ctx) -> Option<FieldKind> {
    match &ctx.ui.prompt {
        Some(Prompt::Text { .. }) | Some(Prompt::Confirm(_)) => {
            if matches!(
                ctx.ui.focus_act,
                Some(Act::ConfirmAccept) | Some(Act::ConfirmCancel)
            ) {
                None
            } else {
                Some(FieldKind::Prompt)
            }
        }
        Some(Prompt::Update { .. }) => None,
        None => {
            if ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some() {
                None
            } else if ctx.ui.rate_edit.is_some() {
                Some(FieldKind::Rate)
            } else if ctx.ui.search_focus {
                Some(FieldKind::Search)
            } else {
                None
            }
        }
    }
}

fn field_active(ctx: &Ctx) -> bool {
    active_field(ctx).is_some()
}

fn field_edit_mut(ctx: &mut Ctx, kind: FieldKind) -> Option<&mut TextEdit> {
    match kind {
        FieldKind::Search => Some(ctx.ui.search_edit()),
        FieldKind::Rate => ctx.ui.rate_edit.as_mut(),
        FieldKind::Prompt => match &mut ctx.ui.prompt {
            Some(Prompt::Text { value, .. }) => Some(value),
            Some(Prompt::Confirm(c)) => Some(&mut c.edit),
            _ => None,
        },
    }
}

/// Any key or click: the caret goes solid and the blink
/// timer restarts, or stops when no field has the
/// keyboard or the system says never blink.
fn caret_poke(ctx: &mut Ctx, hwnd: HWND) {
    ctx.ui.caret_on = true;
    unsafe {
        match ctx.ui.caret_blink_ms {
            Some(ms) if field_active(ctx) => {
                SetTimer(hwnd, TIMER_CARET, ms, None);
                ctx.ui.caret_timer_on = true;
            }
            _ => {
                KillTimer(hwnd, TIMER_CARET);
                ctx.ui.caret_timer_on = false;
            }
        }
    }
}

/// A click in a field: caret on the boundary pointed at
/// (Shift extends the selection instead), then capture
/// so dragging selects until the button comes up.
fn place_caret(ctx: &mut Ctx, hwnd: HWND, kind: FieldKind, x: i32) {
    let Some(hit) = ctx.ui.field_hit(kind).cloned() else {
        return;
    };
    let pos = textedit::caret_at_x(&hit.bounds, x - hit.origin_x);
    let shift = unsafe { GetKeyState(VK_SHIFT) } < 0;
    if let Some(edit) = field_edit_mut(ctx, kind) {
        if shift {
            edit.extend_to(pos);
        } else {
            edit.collapse_to(pos);
        }
    }
    ctx.ui.field_drag = Some(kind);
    unsafe { SetCapture(hwnd) };
}

fn drag_caret_to(ctx: &mut Ctx, kind: FieldKind, x: i32) {
    let Some(hit) = ctx.ui.field_hit(kind).cloned() else {
        return;
    };
    let pos = textedit::caret_at_x(&hit.bounds, x - hit.origin_x);
    if let Some(edit) = field_edit_mut(ctx, kind) {
        edit.extend_to(pos);
    }
}

/// The standard Windows edit-box keys for whichever field
/// has the keyboard: arrows, Home/End, Delete, word
/// jumps, selection with Shift, Ctrl+A/C/X and the
/// Insert-key clipboard twins. Ctrl+V and Ctrl+Backspace
/// arrive through WM_CHAR (22 and 127) and stay there, so
/// they fire exactly once. Returns whether the key was
/// an editor key. The type-to-confirm field takes all of
/// these except paste, which paste_input refuses: copy
/// and cut only remove typed letters, and no key here
/// inserts anything.
fn editor_key(ctx: &mut Ctx, hwnd: HWND, vk: u32, ctrl: bool, shift: bool) -> bool {
    let Some(kind) = active_field(ctx) else {
        return false;
    };
    // Clipboard out first: it needs the text before any
    // mutation, and an empty selection touches nothing.
    match (ctrl, shift, vk) {
        (true, _, 0x43) | (true, _, 0x2D) => {
            // Ctrl+C / Ctrl+Insert: copy.
            if let Some(edit) = field_edit_mut(ctx, kind) {
                let sel = edit.selected_text().to_string();
                if !sel.is_empty() {
                    copy_text(hwnd, &sel);
                }
            }
            return true;
        }
        (true, _, 0x58) | (false, true, 0x2E) => {
            // Ctrl+X / Shift+Delete: cut.
            if let Some(edit) = field_edit_mut(ctx, kind) {
                if let Some(sel) = edit.cut() {
                    copy_text(hwnd, &sel);
                }
            }
            if kind == FieldKind::Search {
                let ti = ctx.ui.tab_index();
                ctx.ui.scroll[ti] = 0;
            }
            invalidate(hwnd);
            return true;
        }
        (false, true, 0x2D) => {
            // Shift+Insert: paste, with paste_input's own
            // guards (never into type-to-confirm).
            paste_input(ctx, hwnd);
            invalidate(hwnd);
            return true;
        }
        _ => {}
    }
    let Some(edit) = field_edit_mut(ctx, kind) else {
        return false;
    };
    let before = edit.text().to_string();
    match vk {
        0x25 if ctrl => edit.word_left(shift),  // Ctrl+Left
        0x27 if ctrl => edit.word_right(shift), // Ctrl+Right
        0x25 => edit.move_left(shift),
        0x27 => edit.move_right(shift),
        0x24 | 0x21 | 0x26 => edit.home(shift), // Home / PageUp / Up
        0x23 | 0x22 | 0x28 => edit.end(shift),  // End / PageDown / Down
        0x2E if ctrl => {
            edit.delete_word_forward();
        }
        0x2E => {
            edit.delete();
        }
        0x41 if ctrl => edit.select_all(), // Ctrl+A
        _ => return false,
    }
    if kind == FieldKind::Search && edit.text() != before {
        let ti = ctx.ui.tab_index();
        ctx.ui.scroll[ti] = 0;
    }
    invalidate(hwnd);
    true
}

/// Seed keyboard focus on the topmost open layer's safe
/// stop: the schedule editor's Save, the detail panel's
/// Close. The ring keeps whatever visibility the input
/// that opened the layer left — a keyboard open shows it,
/// a click open hides it until Tab. Returns whether a
/// layer was open to seed.
fn seed_layer_focus(ui: &mut UiState) -> bool {
    let act = if ui.sched_edit.is_some() {
        Act::SchedSave
    } else if ui.detail.is_some() {
        Act::AppDetailClose
    } else {
        return false;
    };
    ui.focus = None;
    ui.focus_act = Some(act);
    true
}

/// A layer closed: focus returns to the control that
/// opened it (the row behind the detail panel, the time
/// field behind its prompt, the button behind a budget
/// prompt), captured when the layer opened. With no
/// invoker captured it lands on the layer underneath
/// when there is one (a time prompt over the schedule
/// editor, the editor over the detail panel), instead of
/// dying with the closed layer and leaving the one below
/// keyboard-dead until Tab. Nothing underneath clears it.
/// Ring visibility is the closing input's: a click close
/// already hid it, a keyboard close keeps it shown.
fn close_layer_focus(ui: &mut UiState, kind: LayerKind) {
    if let Some(Some(act)) = ui.pop_focus_return(kind) {
        // The update banner hides when its dialog closes
        // with Later/Dismiss, so returning to it would
        // strand focus on a control that no longer exists;
        // the menu button (its badge) is the way back in.
        let act = if act == Act::UpdateOpen {
            Act::AppMenuMain
        } else {
            act
        };
        ui.focus = None;
        ui.focus_act = Some(act);
        ui.focus_since = std::time::Instant::now();
        return;
    }
    if !seed_layer_focus(ui) {
        clear_focus(ui);
    }
}

/// Land keyboard focus on `act`, ring shown, tip rest
/// started. The index is re-anchored by identity at the
/// next paint, so a stop below the fold can be focused
/// before its region exists.
fn focus_act_now(ctx: &mut Ctx, hwnd: HWND, act: Act) {
    // Tab landing on the search box enters it (query
    // selected, typing edits it instead of replacing it
    // sight unseen); landing anywhere else leaves it.
    if act == Act::SearchFocus && ctx.ui.prompt.is_none() && ctx.ui.detail.is_none() {
        ctx.ui.search_focus = true;
        ctx.ui.search_edit().select_all();
    } else if act != Act::SearchFocus {
        ctx.ui.search_focus = false;
    }
    ctx.ui.focus = None;
    ctx.ui.focus_act = Some(act);
    ctx.ui.focus_visible = true;
    ctx.ui.focus_since = std::time::Instant::now();
    // Wake when the focused control's tip has rested
    // long enough to show, like hover.
    unsafe {
        SetTimer(
            hwnd,
            TIMER_TIP,
            (super::state::TIP_DELAY.as_millis() + 50) as u32,
            None,
        );
    }
    invalidate(hwnd);
}

/// Focus the list stop at `pos`, scrolling its row fully
/// into view first. This is the below-fold route Tab and
/// the arrows used to lack: focusable() only ever held
/// painted rows, so Tab wrapped from the last visible row
/// back to the header and every row under the fold was
/// keyboard-unreachable.
fn focus_list_stop(ctx: &mut Ctx, hwnd: HWND, pos: usize) {
    let stop = ctx.ui.list_stops[pos].clone();
    ctx.ui.scroll[stop.slot] = layout::reveal_scroll(
        ctx.ui.scroll[stop.slot],
        stop.view_h,
        stop.top,
        stop.h,
        stop.max_scroll,
    );
    focus_act_now(ctx, hwnd, stop.act);
}

/// Is the scrolling list the layer that owns the keyboard?
/// An overlay (detail, schedule editor, prompt) owns it
/// instead, and the buried list's stops must not answer.
fn list_owns_keyboard(ctx: &Ctx) -> bool {
    ctx.ui.detail.is_none()
        && ctx.ui.sched_edit.is_none()
        && ctx.ui.prompt.is_none()
        && !ctx.ui.list_stops.is_empty()
}

/// Tab / Shift+Tab through the topmost layer's controls,
/// resolved by identity like Enter: rows reorder under a
/// bare index. Inside a scrolling list the walk follows
/// the recorded stops for every row, painted or not, and
/// scrolls the next row into view; entering the list from
/// outside lands on its first stop (its last, with Shift)
/// even when the list was scrolled away from them, so the
/// order is the document order, not the visible slice.
fn tab_focus(ctx: &mut Ctx, hwnd: HWND, back: bool) {
    ctx.ui.eat_char = true;
    if list_owns_keyboard(ctx) {
        let pos = ctx
            .ui
            .focus_act
            .as_ref()
            .and_then(|act| ctx.ui.list_stops.iter().position(|s| &s.act == act));
        match pos {
            Some(pos) => {
                // Skip stops carrying the same act: rows can
                // repeat one identity (connections from one
                // app to the same address and port), focus is
                // that identity, and stepping onto its twin
                // left the next Tab resolving to the first
                // twin again — Tab trapped on the pair forever.
                let cur_act = &ctx.ui.list_stops[pos].act;
                let next = if back {
                    (0..pos)
                        .rev()
                        .find(|&i| &ctx.ui.list_stops[i].act != cur_act)
                } else {
                    (pos + 1..ctx.ui.list_stops.len())
                        .find(|&i| &ctx.ui.list_stops[i].act != cur_act)
                };
                if let Some(next) = next {
                    focus_list_stop(ctx, hwnd, next);
                    return;
                }
                // At the list's end: fall through to the
                // controls after it (status) or before it
                // (headings), in reading order.
            }
            None => {
                // Entering from outside: if the plain walk
                // would land inside the list, land on its
                // edge stop instead of the first visible one.
                let focusable: Vec<usize> = ctx.ui.focusable();
                let cur = ctx.ui.focus_act.as_ref().and_then(|act| {
                    focusable
                        .iter()
                        .position(|&i| ctx.ui.regions[i].act == *act)
                });
                if let Some(step) = layout::tab_step(focusable.len(), cur, back) {
                    let target = &ctx.ui.regions[focusable[step]].act;
                    if ctx.ui.list_stops.iter().any(|s| &s.act == target) {
                        let edge = if back { ctx.ui.list_stops.len() - 1 } else { 0 };
                        focus_list_stop(ctx, hwnd, edge);
                        return;
                    }
                    // The edge stop itself is off screen, so
                    // the plain walk jumps clean over the list
                    // (the Latency Guard below the fold, Tab
                    // from the tiles landing on the status
                    // bar). Crossing the list's viewport in
                    // the walk direction means the list is
                    // next: land on its edge stop and reveal it.
                    if let (Some(clip), Some(cur_i)) = (ctx.ui.list_clip, cur) {
                        let edge = if back { ctx.ui.list_stops.len() - 1 } else { 0 };
                        let edge_act = &ctx.ui.list_stops[edge].act;
                        let edge_visible = focusable
                            .iter()
                            .any(|&i| &ctx.ui.regions[i].act == edge_act);
                        let cur_y = ctx.ui.regions[focusable[cur_i]].rect.y;
                        let target_y = ctx.ui.regions[focusable[step]].rect.y;
                        let crosses = if back {
                            cur_y >= clip.bottom() && target_y < clip.bottom()
                        } else {
                            cur_y < clip.bottom() && target_y >= clip.bottom()
                        };
                        if !edge_visible && crosses {
                            focus_list_stop(ctx, hwnd, edge);
                            return;
                        }
                    }
                }
            }
        }
    }
    let focusable: Vec<usize> = ctx.ui.focusable();
    let cur = ctx.ui.focus_act.as_ref().and_then(|act| {
        focusable
            .iter()
            .position(|&i| ctx.ui.regions[i].act == *act)
    });
    if let Some(step) = layout::tab_step(focusable.len(), cur, back) {
        let next = focusable[step];
        let act = ctx.ui.regions[next].act.clone();
        focus_act_now(ctx, hwnd, act);
        ctx.ui.focus = Some(next);
    }
}

/// Up / Down inside a scrolling list: the same control one
/// row over, scrolling to reveal it. Returns whether the
/// list owned the key — at the first or last row it still
/// does, so the view never scrolls the focused row away
/// from under its own ring. With no list focus the caller
/// scrolls the view, as before.
fn arrow_row(ctx: &mut Ctx, hwnd: HWND, down: bool) -> bool {
    if !list_owns_keyboard(ctx) {
        return false;
    }
    let Some(pos) = ctx
        .ui
        .focus_act
        .as_ref()
        .and_then(|act| ctx.ui.list_stops.iter().position(|s| &s.act == act))
    else {
        return false;
    };
    let col = ctx.ui.list_stops[pos].col;
    // Same-act twins are one stop (see tab_focus): landing
    // on the twin kept the identity, so the next arrow
    // resolved to the first twin and never moved past it.
    let cur_act = &ctx.ui.list_stops[pos].act;
    let next = if down {
        (pos + 1..ctx.ui.list_stops.len())
            .find(|&i| ctx.ui.list_stops[i].col == col && &ctx.ui.list_stops[i].act != cur_act)
    } else {
        (0..pos)
            .rev()
            .find(|&i| ctx.ui.list_stops[i].col == col && &ctx.ui.list_stops[i].act != cur_act)
    };
    if let Some(next) = next {
        focus_list_stop(ctx, hwnd, next);
    }
    true
}

fn key_down(ctx: &mut Ctx, hwnd: HWND, vk: u32, repeat: bool) {
    // A modal prompt handles its own keys through WM_CHAR.
    // The update dialog is the exception: Tab / Enter / Space
    // work its buttons and the scroll keys work its notes,
    // like any dialog.
    if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
        let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
        if ctrl {
            return;
        }
        match vk {
            0x1B => {
                // Esc cancels a check/download in flight and
                // stays in the dialog; on a waiting update it
                // is Later; while installing it does nothing.
                let act = match crate::sys::lock(&ctx.app.update).phase {
                    UpdatePhase::Checking
                    | UpdatePhase::Downloading { .. }
                    | UpdatePhase::Verifying { .. } => Act::UpdateCancel,
                    UpdatePhase::Installing { .. } => Act::None,
                    _ => Act::UpdateLater,
                };
                if act != Act::None {
                    dispatch(ctx, hwnd, act);
                }
                invalidate(hwnd);
            }
            0x09 | 0x0D | 0x20 | 0x25 | 0x27 => {
                // Fall through to the focus handling below,
                // confined to the dialog by top_range.
            }
            0x26 => {
                scroll_update(ctx, -layout::row_height(ctx.ui.scale));
                invalidate(hwnd);
                return;
            }
            0x28 => {
                scroll_update(ctx, layout::row_height(ctx.ui.scale));
                invalidate(hwnd);
                return;
            }
            0x21 => {
                scroll_update(ctx, -notes_page_step(ctx));
                invalidate(hwnd);
                return;
            }
            0x22 => {
                scroll_update(ctx, notes_page_step(ctx));
                invalidate(hwnd);
                return;
            }
            0x24 => {
                scroll_update(ctx, i32::MIN / 4);
                invalidate(hwnd);
                return;
            }
            0x23 => {
                scroll_update(ctx, i32::MAX / 4);
                invalidate(hwnd);
                return;
            }
            _ => return,
        }
    } else if ctx.ui.modal() {
        // Confirm/text dialogs work like any dialog (the
        // README promises it): Tab / Shift+Tab cycle field
        // -> accept -> cancel, Enter accepts (or presses
        // the focused button), Space presses a focused
        // button and types a space in the field. Typing
        // itself still arrives through WM_CHAR.
        let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
        let shift = unsafe { GetKeyState(VK_SHIFT) } < 0;
        // The field's own edit keys (arrows, Home/End,
        // Delete, Ctrl+A/C/X, word jumps) work while the
        // field has focus; with a button focused they do
        // nothing, like a Win32 dialog. Paste stays out:
        // Ctrl+V arrives as WM_CHAR and paste_input
        // refuses the confirm field.
        if editor_key(ctx, hwnd, vk, ctrl, shift) {
            return;
        }
        if ctrl {
            return; // no view/search/zoom chords behind a dialog
        }
        match vk {
            0x1B => {
                ctx.ui.prompt = None;
                ctx.ui.eat_char = true;
                close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
                invalidate(hwnd);
            }
            0x09 => {
                let back = unsafe { GetKeyState(0x10) } < 0;
                tab_focus(ctx, hwnd, back);
            }
            0x0D | 0x20 => {
                let button = matches!(
                    ctx.ui.focus_act,
                    Some(Act::ConfirmAccept) | Some(Act::ConfirmCancel)
                );
                if vk == 0x20 && !button {
                    return; // Space types in the field
                }
                ctx.ui.eat_char = true;
                if layout::may_press(vk, repeat) {
                    let act = match &ctx.ui.focus_act {
                        Some(Act::ConfirmCancel) => Act::ConfirmCancel,
                        _ => Act::ConfirmAccept,
                    };
                    dispatch(ctx, hwnd, act);
                    invalidate(hwnd);
                }
            }
            _ => {}
        }
        return;
    }
    // The schedule editor is a dialog: no tab switches, no
    // scrolling behind it. Esc closes it; Tab / Shift+Tab
    // and Enter / Space fall through to the focus handling
    // below, confined to the editor's own controls — it was
    // mouse-only, so a keyboard user could open it and then
    // do nothing but Esc back out.
    if ctx.ui.sched_edit.is_some() {
        if vk == 0x1B {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            ctx.ui.eat_char = true;
            close_layer_focus(&mut ctx.ui, LayerKind::Sched);
            invalidate(hwnd);
            return;
        }
        if !layout::is_dialog_key(vk, unsafe { GetKeyState(VK_CONTROL) } < 0) {
            return;
        }
    }
    let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
    if ctrl {
        // While editing, the field's Ctrl keys (A/C/X,
        // word jumps, Ctrl+Delete) belong to the field;
        // Ctrl+F, zoom and view chords fall through.
        if (ctx.ui.search_focus || ctx.ui.rate_edit.is_some())
            && ctx.ui.detail.is_none()
            && editor_key(ctx, hwnd, vk, true, unsafe { GetKeyState(VK_SHIFT) } < 0)
        {
            return;
        }
        match vk {
            0x46 => {
                // Ctrl+F: focus the search, moving to Apps from a
                // view without one. Not behind the detail
                // panel: the search box it would focus is
                // buried under it.
                if ctx.ui.detail.is_some() {
                    return;
                }
                if !ctx.ui.has_search() {
                    ctx.ui.set_tab(Tab::Apps);
                }
                commit_rate(ctx);
                focus_search(&mut ctx.ui);
                invalidate(hwnd);
            }
            0xBB | 0x6B => apply_zoom(ctx, hwnd, ctx.ui.zoom + 0.1), // Ctrl+plus
            0xBD | 0x6D => apply_zoom(ctx, hwnd, ctx.ui.zoom - 0.1), // Ctrl+minus
            0x30 | 0x60 => apply_zoom(ctx, hwnd, 1.0),               // Ctrl+0
            0x09 => {
                // Ctrl+Tab cycles views (plain Tab moves focus).
                let tabs = [
                    Tab::Apps,
                    Tab::Conns,
                    Tab::Latency,
                    Tab::Boost,
                    Tab::Usage,
                    Tab::Diag,
                ];
                let cur = tabs.iter().position(|t| *t == ctx.ui.tab).unwrap_or(0);
                let back = unsafe { GetKeyState(0x10) } < 0;
                let next = if back {
                    (cur + tabs.len() - 1) % tabs.len()
                } else {
                    (cur + 1) % tabs.len()
                };
                ctx.ui.set_tab(tabs[next]);
                invalidate(hwnd);
            }
            0x31..=0x36 => {
                // Ctrl+1..6 jump to a view.
                let tabs = [
                    Tab::Apps,
                    Tab::Conns,
                    Tab::Latency,
                    Tab::Boost,
                    Tab::Usage,
                    Tab::Diag,
                ];
                ctx.ui.set_tab(tabs[(vk - 0x31) as usize]);
                invalidate(hwnd);
            }
            _ => {}
        }
        return;
    }
    if ctx.ui.sched_edit.is_none()
        && !matches!(ctx.ui.prompt, Some(Prompt::Update { .. }))
        && (ctx.ui.search_focus || ctx.ui.rate_edit.is_some())
        && ctx.ui.detail.is_none()
    {
        // Down leaves the search for the results, the
        // standard search-box gesture. The other edit
        // keys move the caret; Tab, Enter, Esc, Backspace
        // and typing arrive through WM_CHAR (char_input).
        if vk == 0x28 && ctx.ui.search_focus {
            ctx.ui.search_focus = false;
            ctx.ui.focus_act = Some(Act::SearchFocus);
            tab_focus(ctx, hwnd, false);
            return;
        }
        editor_key(ctx, hwnd, vk, false, unsafe { GetKeyState(VK_SHIFT) } < 0);
        return;
    }
    // Shift+F10 / Menu key: the focused control's context
    // menu, at the control. DefWindowProc would generate
    // WM_CONTEXTMENU for these, but this window handles its
    // own keys and right-clicks, so it never saw them.
    if layout::is_context_menu_key(vk, unsafe { GetKeyState(0x10) } < 0) {
        open_context_menu(ctx, hwnd);
        return;
    }
    // Esc closes the detail panel or the schedule editor first.
    if vk == 0x1B {
        if ctx.ui.sched_edit.is_some() {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            ctx.ui.eat_char = true;
            close_layer_focus(&mut ctx.ui, LayerKind::Sched);
            invalidate(hwnd);
            return;
        }
        if ctx.ui.detail.is_some() {
            ctx.ui.detail = None;
            ctx.ui.eat_char = true;
            close_layer_focus(&mut ctx.ui, LayerKind::Detail);
            invalidate(hwnd);
            return;
        }
    }
    let ti = ctx.ui.tab_index();
    let rh = if ti == 1 {
        layout::conn_row_height(ctx.ui.scale)
    } else {
        layout::row_height(ctx.ui.scale)
    };
    let page = (ctx.h - layout::row_height(ctx.ui.scale) * 4).max(rh);
    match vk {
        0x09 => {
            // Tab / Shift+Tab move keyboard focus through
            // the controls on screen (standard Windows
            // behavior; Ctrl+Tab cycles views). Only the
            // topmost open layer's controls focus.
            let back = unsafe { GetKeyState(0x10) } < 0;
            tab_focus(ctx, hwnd, back);
        }
        0x0D | 0x20 if layout::may_press(vk, repeat) => {
            // Enter / Space activates the focused control,
            // resolved by identity against the current regions
            // (rows reorder; a bare index could act on the
            // wrong app).
            ctx.ui.eat_char = true;
            // Present in the topmost open layer, or it does
            // not fire: a buried detail button must not
            // dispatch from behind the schedule editor.
            let act = ctx
                .ui
                .focus_act
                .clone()
                .filter(|a| *a != Act::None && ctx.ui.region_for_act(a).is_some());
            if let Some(act) = act {
                // A menu opened from the keyboard belongs at
                // the focused control (the name region, not
                // the full-width row), not wherever the mouse
                // was last parked.
                ctx.ui.menu_at = ctx
                    .ui
                    .region_for_act(&act)
                    .map(|i| layout::menu_anchor(ctx.ui.regions[i].rect));
                dispatch(ctx, hwnd, act);
                invalidate(hwnd);
            }
        }
        0x0D | 0x20 => ctx.ui.eat_char = true, // held: no re-press, no stray char
        0x25 | 0x27 => {
            // Left / Right along a row of controls: the
            // header tabs switch as the arrow lands (the
            // standard tab-control behavior), every other
            // row — schedule days, detail buttons, a list
            // row's actions, the update buttons — steps
            // focus like Shift+Tab / Tab. No focus, no move:
            // an arrow must not invent a starting control.
            let back = vk == 0x25;
            match ctx.ui.focus_act.clone() {
                Some(Act::Tab(cur)) => {
                    let tabs = [
                        Tab::Apps,
                        Tab::Conns,
                        Tab::Latency,
                        Tab::Boost,
                        Tab::Usage,
                        Tab::Diag,
                    ];
                    let at = tabs.iter().position(|t| *t == cur).unwrap_or(0);
                    let next = if back {
                        (at + tabs.len() - 1) % tabs.len()
                    } else {
                        (at + 1) % tabs.len()
                    };
                    ctx.ui.set_tab(tabs[next]);
                    focus_act_now(ctx, hwnd, Act::Tab(tabs[next]));
                }
                Some(Act::InfoDay(day)) => {
                    // The Usage chart: Left / Right walk the
                    // days in paint order, clamped at both
                    // ends like a chart, never wrapping.
                    let days: Vec<u32> = ctx
                        .ui
                        .regions
                        .iter()
                        .filter_map(|r| match r.act {
                            Act::InfoDay(d) => Some(d),
                            _ => None,
                        })
                        .collect();
                    if let Some(at) = days.iter().position(|d| *d == day) {
                        let next = if back {
                            at.checked_sub(1)
                        } else if at + 1 < days.len() {
                            Some(at + 1)
                        } else {
                            None
                        };
                        if let Some(next) = next {
                            focus_act_now(ctx, hwnd, Act::InfoDay(days[next]));
                        }
                    }
                }
                Some(act) if ctx.ui.region_for_act(&act).is_some() => {
                    tab_focus(ctx, hwnd, back);
                }
                _ => {}
            }
        }
        // Up / Down move row to row while a list control has
        // focus, and scroll the view otherwise. Scroll keys
        // do not move the list behind the detail panel: the
        // panel owns the keyboard while it is open, like it
        // owns the clicks.
        0x26 if ctx.ui.detail.is_none() => {
            if !arrow_row(ctx, hwnd, false) {
                scroll_by(ctx, hwnd, -rh);
            }
        }
        0x28 if ctx.ui.detail.is_none() => {
            if !arrow_row(ctx, hwnd, true) {
                scroll_by(ctx, hwnd, rh);
            }
        }
        0x21 if ctx.ui.detail.is_none() => scroll_by(ctx, hwnd, -page), // Page Up
        0x22 if ctx.ui.detail.is_none() => scroll_by(ctx, hwnd, page),  // Page Down
        0x24 if ctx.ui.detail.is_none() => {
            ctx.ui.scroll[ti] = 0; // Home
            invalidate(hwnd);
        }
        0x23 if ctx.ui.detail.is_none() => scroll_by(ctx, hwnd, i32::MAX / 4), // End
        0x1B => {
            // Esc clears the search, then the app filter.
            if !ctx.ui.search().is_empty() {
                ctx.ui.search_edit().clear();
            } else if ctx.ui.tab == Tab::Conns {
                ctx.ui.conn_filter = None;
            }
            invalidate(hwnd);
        }
        _ => {}
    }
}

/// Shift+F10 / Menu key on the focused control: its
/// right-click menu where it has one, else the menu the
/// control itself opens. No focus, no menu — Tab first,
/// the standard Windows order.
fn open_context_menu(ctx: &mut Ctx, hwnd: HWND) {
    if ctx.ui.detail.is_some() {
        return; // right-click is closed there too
    }
    let Some(fa) = ctx.ui.focus_act.clone() else {
        return;
    };
    // The last region carrying the act, in the topmost
    // layer: the menu anchors at the app name, not at the
    // full-width row's left edge.
    let Some(region) = ctx
        .ui
        .region_for_act(&fa)
        .map(|i| ctx.ui.regions[i].clone())
    else {
        return;
    };
    let act = match &region.ctx {
        Some(ctx_act) => ctx_act.clone(),
        None if matches!(
            region.act,
            Act::AppMenu(_)
                | Act::ConnMenu(_)
                | Act::AppMenuMain
                | Act::ProfileMenu
                | Act::RatePresets
        ) =>
        {
            region.act.clone()
        }
        None => return,
    };
    ctx.ui.menu_at = Some(layout::menu_anchor(region.rect));
    ctx.ui.focus_visible = true;
    dispatch(ctx, hwnd, act);
    // The menu held the keyboard; the tip's rest starts now,
    // not while the menu was up.
    ctx.ui.focus_since = std::time::Instant::now();
    invalidate(hwnd);
}

/// Apply a new user zoom: rescale the layout, rebuild the
/// fonts at the new size, and persist the choice.
fn apply_zoom(ctx: &mut Ctx, hwnd: HWND, zoom: f32) {
    let z = ((zoom * 10.0).round() / 10.0).clamp(0.8, 2.0);
    if (z - ctx.ui.zoom).abs() < 0.001 {
        return;
    }
    let ratio = z / ctx.ui.zoom;
    ctx.ui.zoom = z;
    ctx.ui.rescale();
    ctx.fonts = Fonts::new(ctx.ui.scale);
    ctx.app.send(Cmd::Zoom((z * 100.0).round() as u32));
    // The window grows with the layout: zooming in place used
    // to halve the logical width until columns overlapped.
    // Maximized windows keep their size (the layout has the
    // whole screen already); growth clamps to the work area.
    unsafe {
        if IsZoomed(hwnd) == 0 {
            let mut rc: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rc) != 0 {
                let (ww, wh) = work_area_for(hwnd);
                let nw = (((rc.right - rc.left) as f32 * ratio) as i32).clamp(320, ww);
                let nh = (((rc.bottom - rc.top) as f32 * ratio) as i32).clamp(240, wh);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    rc.left,
                    rc.top,
                    nw,
                    nh,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    // Growth keeps the top-left corner, so zooming near the
    // right or bottom edge pushes the close button off:
    // clamp the grown window back inside its work area.
    ensure_on_screen(hwnd, Some(&ctx.app));
    invalidate(hwnd);
}

fn hide(ctx: &mut Ctx, hwnd: HWND) {
    // Retry the tray icon before vanishing: hiding with no
    // icon strands the app — no window, no tray, only a
    // second launch brings it back. No icon, no hide.
    if !tray::add(hwnd) {
        *crate::sys::lock(&ctx.app.notice) =
            Some("The tray icon could not be added, so Airo stays open instead of hiding.".into());
        invalidate(hwnd);
        return;
    }
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
        KillTimer(hwnd, TIMER_TICK);
    }
    ctx.hidden_to_tray = true;
    ctx.ui.mouse = None;
    ctx.ui.hover = None;
    ctx.ui.drag_scroll = None;
    ctx.app.visible.store(false, Ordering::Relaxed);
}

fn show(ctx: &mut Ctx, hwnd: HWND) {
    ctx.hidden_to_tray = false;
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        // Unconditionally: however the window got off-screen
        // (display change while hidden, a stale restored
        // rect, an update relaunch), showing it means
        // showing it where the user can see and close it.
        ensure_on_screen(hwnd, Some(&ctx.app));
        // Foreground, with one retry: a second launch or a
        // tray click that only flashes the taskbar button
        // reads as "nothing happened" — the same stranded
        // feeling as an off-screen window.
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }
        SetTimer(hwnd, TIMER_TICK, 500, None);
    }
    ctx.app.visible.store(true, Ordering::Relaxed);
    invalidate(hwnd);
}

/// The banner sentence for an unavailable engine. Some
/// failures arrive as a finished sentence ("Rate controls
/// are off: ... (error 5)."), others as a raw load error
/// ("no local app data", "driver library would not load
/// (5)") that used to reach the banner as a fragment.
/// Wrap the raw ones; never wrap a sentence twice.
fn engine_banner(e: &str) -> String {
    let e = e.trim();
    if e.is_empty() {
        "Rate controls are off. Block, Kill and monitoring still work.".to_string()
    } else if e.starts_with("Rate controls are off") {
        format!("{e} Block, Kill and monitoring still work.")
    } else {
        format!(
            "Rate controls are off: {}. Block, Kill and monitoring still work.",
            e.trim_end_matches('.')
        )
    }
}

fn paint(ctx: &mut Ctx, hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        ctx.resize(hdc, rc.right, rc.bottom);
        let snap = ctx.snap();
        // Held for the whole paint: the sampler only destroys an
        // icon under this lock, so no handle dies mid-draw.
        let icons = crate::sys::lock(&ctx.app.icons);
        ctx.ui.begin_paint();
        {
            let p = super::paint::Paint::new(ctx.mem, &ctx.fonts);
            p.fill(Rect::new(0, 0, rc.right, rc.bottom), theme::BG);
            let has_toolbar = ctx.ui.has_search();
            let f = layout::frame(rc.right, rc.bottom, ctx.ui.scale, has_toolbar);
            {
                // Badge wording follows the phase; a dismissed
                // version is Idle, so it never badges.
                let badge_tip: Option<&str> = {
                    let ui = crate::sys::lock(&ctx.app.update);
                    let dismissed = crate::sys::lock(&ctx.app.state)
                        .settings
                        .update_dismissed
                        .clone();
                    let visible = crate::core::update::update_badge_visible(
                        ui.phase.release().map(|r| r.version.as_str()),
                        &dismissed,
                    );
                    if !visible {
                        None
                    } else {
                        match &ui.phase {
                            UpdatePhase::Available { .. } => Some(
                                "An update is waiting. Settings, remove all rules, quit",
                            ),
                            UpdatePhase::Downloading { .. } => Some(
                                "Downloading an update. Settings, remove all rules, quit",
                            ),
                            UpdatePhase::Verifying { .. } => Some(
                                "Checking the update download. Settings, remove all rules, quit",
                            ),
                            UpdatePhase::Installing { .. } => Some(
                                "Installing an update. Settings, remove all rules, quit",
                            ),
                            UpdatePhase::Failed {
                                retryable: true, ..
                            } => Some(
                                "The update could not be installed. Settings, remove all rules, quit",
                            ),
                            _ => None,
                        }
                    }
                };
                chrome::header(&p, &mut ctx.ui, &snap, f.header, badge_tip);
            }
            if has_toolbar {
                chrome::toolbar(&p, &mut ctx.ui, &snap, f.toolbar);
            }
            // One banner at a time, above the body. The most
            // consequential truth wins: a filter engine that is
            // not enforcing saved blocks comes before anything.
            let notice = crate::sys::lock(&ctx.app.notice).clone();
            // A waiting update banners below real trouble and
            // above plain notices. Dismissed or put off with
            // Later, it keeps only the badge and menu entry.
            let update_banner: Option<String> =
                if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
                    // The modal dialog is already saying it; the
                    // banner would only duplicate it above.
                    None
                } else {
                    let ui = crate::sys::lock(&ctx.app.update);
                    let (dismissed, checks_on) = {
                        let st = crate::sys::lock(&ctx.app.state);
                        (
                            st.settings.update_dismissed.clone(),
                            st.settings.update_check,
                        )
                    };
                    match &ui.phase {
                        UpdatePhase::Available { release, manual }
                            if crate::core::update::update_banner_visible(
                                Some(&release.version),
                                &dismissed,
                                &ui.later_version,
                                checks_on,
                                *manual,
                            ) =>
                        {
                            Some(format!(
                                "Airo {} is available. Click to see what changed.",
                                release.version
                            ))
                        }
                        _ => None,
                    }
                };
            let banner_msg: Option<(String, windows_sys::Win32::Foundation::COLORREF)> =
                if let Some(e) = &snap.traffic_error {
                    Some((e.clone(), theme::BAD))
                } else if let Some(e) = &snap.filter_error {
                    Some((e.clone(), theme::BAD))
                } else if !snap.folder_writable {
                    Some(("Airo's folder is read-only, so settings will not be saved. Move Airo.exe to a folder you can write to.".into(), theme::WARN))
                } else if let EngineState::Unavailable(e) = &snap.engine {
                    Some((engine_banner(e), theme::WARN))
                } else if let Some(m) = &update_banner {
                    Some((m.clone(), theme::ACCENT))
                } else if let Some(n) = &notice {
                    Some((n.clone(), theme::ACCENT_SOFT))
                } else if snap.lost_events {
                    Some(("Some traffic events were dropped under heavy load, so speeds may read a little low.".into(), theme::WARN))
                } else {
                    None
                };
            let mut body = f.body;
            if let Some((msg, color)) = banner_msg {
                let update_showing = update_banner.is_some()
                    && snap.traffic_error.is_none()
                    && snap.filter_error.is_none()
                    && snap.folder_writable
                    && !matches!(snap.engine, EngineState::Unavailable(_));
                let dismissible = update_showing
                    || (notice.is_some()
                        && snap.traffic_error.is_none()
                        && snap.filter_error.is_none()
                        && snap.folder_writable
                        && !matches!(snap.engine, EngineState::Unavailable(_)));
                // The update banner also reserves its open
                // chevron beside the dismiss button, so the
                // text never runs under either control.
                let right_pad = if update_showing {
                    ctx.fonts.s(64)
                } else if dismissible {
                    ctx.fonts.s(36)
                } else {
                    0
                };
                let bh = chrome::banner_height(&p, &ctx.ui, body.w, &msg, right_pad);
                chrome::banner(
                    &p,
                    &mut ctx.ui,
                    Rect::new(body.x, body.y, body.w, bh),
                    &msg,
                    color,
                    right_pad,
                );
                if update_showing {
                    // The whole banner opens the dialog; the
                    // ✕ pushed after it wins its own corner.
                    // The chevron is the open affordance the
                    // focus ring hugs — the ring never runs
                    // around the whole banner over its text.
                    let inner = Rect::new(
                        body.x + ctx.fonts.s(20),
                        body.y + ctx.fonts.s(6),
                        body.w - ctx.fonts.s(40),
                        bh - ctx.fonts.s(12),
                    );
                    let chevron = Rect::new(
                        body.right() - ctx.fonts.s(76),
                        body.y + ctx.fonts.s(6) + (bh - ctx.fonts.s(12) - ctx.fonts.s(24)) / 2,
                        ctx.fonts.s(24),
                        ctx.fonts.s(24),
                    );
                    let bi = ctx.ui.next();
                    p.text_center(
                        chevron,
                        "\u{203a}",
                        p.fonts.title,
                        if ctx.ui.hovered(bi) {
                            theme::TEXT
                        } else {
                            theme::MUTED
                        },
                    );
                    ctx.ui.push_ring(inner, Act::UpdateOpen, chevron);
                    ctx.ui.tip("See what changed and install");
                }
                if dismissible {
                    // The banner has a dismiss button.
                    let xr = Rect::new(
                        body.right() - ctx.fonts.s(48),
                        body.y + ctx.fonts.s(6) + (bh - ctx.fonts.s(12) - ctx.fonts.s(24)) / 2,
                        ctx.fonts.s(24),
                        ctx.fonts.s(24),
                    );
                    let xi = ctx.ui.next();
                    p.text_center(
                        xr,
                        "\u{2715}",
                        p.fonts.small,
                        if ctx.ui.hovered(xi) {
                            theme::TEXT
                        } else {
                            theme::MUTED
                        },
                    );
                    if update_showing {
                        ctx.ui.push(xr, Act::UpdateBannerDismiss);
                        ctx.ui.tip("Remind me next time Airo opens");
                    } else {
                        ctx.ui.push(xr, Act::NoticeDismiss);
                        ctx.ui.tip("Dismiss");
                    }
                }
                body = Rect::new(body.x, body.y + bh, body.w, (body.h - bh).max(0));
            }
            match ctx.ui.tab {
                Tab::Apps => views::apps::draw(&p, &mut ctx.ui, &snap, body, &|path| {
                    icons.get(path).copied().unwrap_or(0) as HICON
                }),
                Tab::Latency => views::latency::draw(&p, &mut ctx.ui, &snap, body),
                Tab::Conns => views::conns::draw(&p, &mut ctx.ui, &snap, body),
                Tab::Boost => views::boost::draw(&p, &mut ctx.ui, &snap, body),
                Tab::Usage => {
                    let u = crate::sys::lock(&ctx.app.usage).clone();
                    views::usage::draw(&p, &mut ctx.ui, &snap, body, &u);
                }
                Tab::Diag => {
                    if ctx.painted_seq != snap.seq {
                        ctx.report = build_report(&ctx.app, &snap);
                    }
                    views::diag::draw(&p, &mut ctx.ui, &snap, body, &ctx.report);
                }
            }
            // Each overlay layer records its own region
            // range, in paint order. Only the topmost open
            // layer answers hover, Tab, Enter, the ring and
            // tooltips; one shared band let the buried
            // detail controls answer behind the editor.
            // The app detail panel sits over the list it came from.
            if let Some(path) = ctx.ui.detail.clone() {
                if let Some(row) = snap.apps.iter().find(|a| a.path == path) {
                    let from = ctx.ui.regions.len();
                    views::detail::draw(&p, &mut ctx.ui, &snap, body, row);
                    ctx.ui.detail_range = Some((from, ctx.ui.regions.len()));
                } else {
                    // The row left the snapshot (evicted
                    // while unruled): the panel closes, and
                    // focus goes back where it came from
                    // instead of naming a dead panel control
                    // until the next Tab restarted at the
                    // header. Under the editor or a prompt
                    // only the entry drops; the top layer
                    // keeps the keyboard.
                    ctx.ui.detail = None;
                    if ctx.ui.sched_edit.is_some() || ctx.ui.prompt.is_some() {
                        ctx.ui.forget_focus_return(LayerKind::Detail);
                    } else {
                        close_layer_focus(&mut ctx.ui, LayerKind::Detail);
                    }
                }
            }
            // The schedule editor, when open.
            if let (Some(path), Some(draft)) =
                (ctx.ui.sched_edit.clone(), ctx.ui.sched_draft.clone())
            {
                let has_existing = crate::sys::lock(&ctx.app.state)
                    .schedules
                    .iter()
                    .any(|s| s.path == path);
                let from = ctx.ui.regions.len();
                views::sched::draw(&p, &mut ctx.ui, body, &path, &draft, has_existing);
                ctx.ui.sched_range = Some((from, ctx.ui.regions.len()));
            }
            // A modal prompt is the only thing that takes clicks.
            if let Some(prompt) = ctx.ui.prompt.clone() {
                // A confirm/text prompt opens with its field
                // focused, whatever control opened it: Tab
                // then walks field -> accept -> cancel.
                if !matches!(prompt, Prompt::Update { .. })
                    && !matches!(
                        ctx.ui.focus_act,
                        Some(Act::PromptField)
                            | Some(Act::ConfirmAccept)
                            | Some(Act::ConfirmCancel)
                    )
                {
                    ctx.ui.focus_act = Some(Act::PromptField);
                    ctx.ui.focus_visible = false;
                }
                let from = ctx.ui.regions.len();
                match &prompt {
                    Prompt::Update { scroll } => {
                        let phase = crate::sys::lock(&ctx.app.update).phase.clone();
                        views::update::draw(&p, &mut ctx.ui, body, &phase, *scroll);
                    }
                    _ => views::prompt::draw(&p, &mut ctx.ui, body, &prompt),
                }
                ctx.ui.prompt_range = Some((from, ctx.ui.regions.len()));
                // The update dialog's buttons change with
                // its phase (Cancel while downloading,
                // Install / Later / Dismiss when the check
                // lands): focus left naming a button that
                // no longer exists made Enter dead. Re-seed
                // the phase's default stop, ring visibility
                // unchanged.
                if matches!(prompt, Prompt::Update { .. }) {
                    let focused_in_dialog = ctx
                        .ui
                        .focus_act
                        .as_ref()
                        .is_some_and(|a| ctx.ui.region_for_act(a).is_some());
                    if !focused_in_dialog {
                        ctx.ui.focus = None;
                        ctx.ui.focus_act = update_default_focus(ctx);
                    }
                }
            }
            chrome::status(&p, &mut ctx.ui, &snap, f.status);
            // Keyboard focus ring on the exact control,
            // re-anchored by identity each paint: rows reorder
            // under a bare index.
            if let Some(act) = ctx.ui.focus_act.clone() {
                // The last region carrying the act in the
                // topmost layer: the name, not the full-width
                // row, and never a buried control's ring
                // drawn over the layer above it.
                match ctx.ui.region_for_act(&act) {
                    Some(i) => {
                        ctx.ui.focus = Some(i);
                        let region = ctx.ui.regions[i].clone();
                        if ctx.ui.focus_visible {
                            p.outline(
                                ring_rect(
                                    // The exact control inside a
                                    // wide clickable rect (a
                                    // switch, a name, a chevron),
                                    // never the whole row, card
                                    // or banner over its text.
                                    region.ring.unwrap_or(region.rect),
                                    region.clip,
                                    Rect::new(0, 0, rc.right, rc.bottom),
                                    ctx.ui.scale,
                                ),
                                ctx.fonts.s(8),
                                theme::ACCENT,
                            );
                        }
                    }
                    None => {
                        // Not on screen right now: scrolled
                        // off, filtered out, or under an
                        // overlay. Keep the identity — the
                        // ring returns when the control does,
                        // instead of keyboard focus being lost
                        // for good. Nothing can fire blind:
                        // Enter, the menu key and the tip all
                        // require the control to be present.
                        ctx.ui.focus = None;
                    }
                }
            }
            chrome::tooltip(&p, &ctx.ui, Rect::new(0, 0, rc.right, rc.bottom));
        }
        ctx.painted_seq = snap.seq;
        drop(icons);
        BitBlt(hdc, 0, 0, rc.right, rc.bottom, ctx.mem, 0, 0, SRCCOPY);
        EndPaint(hwnd, &ps);
    }
    // Regions moved (rows reorder, values change width): refresh
    // the hover so it always names what is under the pointer,
    // in the topmost open layer only.
    let h = ctx.ui.mouse.and_then(|(x, y)| ctx.ui.hit_top(x, y));
    if ctx.ui.set_hover(h) {
        invalidate(hwnd);
    }
}

/// The diagnostics report, built from what is true right now.
fn build_report(app: &Arc<App>, snap: &Snapshot) -> Report {
    // Re-probed (throttled in the store), before the state
    // lock: the snapshot's folder_writable is the startup
    // probe, and a folder that changed since launch made
    // the report claim the startup state forever.
    let folder_writable = app.store.writable_now();
    let st = crate::sys::lock(&app.state);
    let now = unix_now();
    let engine = match &snap.engine {
        EngineState::Running => "running".to_string(),
        EngineState::Idle => "idle".to_string(),
        EngineState::Unavailable(e) => format!("unavailable: {}", redact_paths(e)),
    };
    let tweaks_on: Vec<String> = snap
        .tweaks
        .iter()
        .filter(|t| t.phase == TweakPhase::On)
        .map(|t| t.id.label().to_string())
        .collect();
    let tweaks_failed: Vec<String> = snap
        .tweaks
        .iter()
        .filter(|t| t.phase == TweakPhase::Failed)
        .map(|t| format!("{} ({})", t.id.label(), redact_paths(&t.detail)))
        .collect();
    // Notes fold the notice in, and notices name full paths
    // ("Diagnostics saved to C:\Users\..."): the report is
    // made to be shared, so report-bound strings keep only
    // the file name. The banner on screen keeps the path.
    let mut notes = Vec::new();
    if let Some(e) = &snap.traffic_error {
        notes.push(redact_paths(e));
    }
    if let Some(e) = &snap.filter_error {
        notes.push(redact_paths(e));
    }
    if let Some(e) = &crate::sys::lock(&app.notice).clone() {
        notes.push(redact_paths(e));
    }
    Report {
        generated_unix: now,
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: os_label(),
        elevated: crate::sys::proc::is_elevated(),
        engine,
        traffic: if snap.traffic_error.is_some() {
            "off".into()
        } else {
            "running".into()
        },
        traffic_dropped: app.traffic.loss().map(|r| (r.events_lost, r.buffers_lost)),
        traffic_dropped_recently: snap.lost_events,
        names: app.names.status(),
        folder_writable,
        rules_boost: st.modes.values().filter(|m| **m == Mode::Boost).count(),
        rules_limit: st.modes.values().filter(|m| **m == Mode::Limit).count(),
        rules_block: st.blocked.len(),
        focus: snap.focus,
        guard: snap.latency.guard_on,
        limit_kb: snap.limit_kb,
        autoboost: snap.autoboost,
        budget_mb: snap.budget_mb,
        today_bytes: snap.today_bytes,
        month_bytes: snap.month_bytes,
        profiles: st.profiles.len(),
        active_profile: snap.active_profile.clone(),
        schedules: st.schedules.len(),
        schedules_firing: snap.schedules_active.clone(),
        focus_protected: snap.protected.clone(),
        apps_listed: snap.apps.len(),
        conns_listed: snap.conns.len(),
        latency_alive: snap.latency.probe_alive,
        latency_ms: snap.latency.now_ms,
        latency_idle_ms: snap.latency.idle_ms,
        latency_extra_ms: snap.latency.extra_ms,
        latency_jitter_ms: snap.latency.jitter_ms,
        latency_loss_pct: snap.latency.loss_pct,
        latency_router_ms: snap.latency.gateway_ms,
        guard_mult: snap.latency.guard_mult,
        tweaks_on,
        tweaks_failed,
        drift: snap.drift.iter().map(|d| redact_paths(d)).collect(),
        thread_restarts: app.thread_restarts.load(Ordering::Relaxed),
        notes,
    }
}

/// Replace every full Windows path in a report-bound string
/// with its file name: drive paths (`C:\Users\name\...`)
/// and UNC paths (`\\server\share\...`). A path may contain
/// spaces, so it is consumed to a delimiter or the end of
/// the string, then trailing sentence punctuation is kept.
fn redact_paths(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let drive = i + 2 < text.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        let unc = text[i..].starts_with("\\\\");
        if !drive && !unc {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Consume the path: everything up to a delimiter
        // that cannot be in one. A ": " after the last
        // separator is an error suffix, not part of it.
        let mut end = i;
        while end < text.len() {
            let ch = text[end..].chars().next().unwrap();
            if matches!(
                ch,
                '"' | '\'' | '<' | '>' | '|' | ')' | ']' | '}' | '\n' | '\r'
            ) {
                break;
            }
            end += ch.len_utf8();
        }
        let mut path = &text[i..end];
        if let Some(sep) = path.rfind(['\\', '/']) {
            if let Some(colon) = path[sep..].find(": ") {
                path = &path[..sep + colon];
                end = i + path.len();
            }
        }
        // A path with spaces followed by more sentence
        // ("...\\one.txt and C:\\b\\two.txt"): the file
        // name ends at its extension and the sentence
        // resumes. A dot in a directory name ("a.b c\\...")
        // does not count: what follows it still contains a
        // separator before the next space.
        for (dot, _) in path.match_indices('.') {
            let rest = &path[dot + 1..];
            let ext_len = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .map(|c| c.len_utf8())
                .sum::<usize>();
            if !(1..=8).contains(&ext_len) || !rest[ext_len..].starts_with(' ') {
                continue;
            }
            let after = &rest[ext_len + 1..];
            let first_word = after.split(' ').next().unwrap_or("");
            if first_word.contains(['\\', '/']) {
                continue;
            }
            path = &path[..dot + 1 + ext_len];
            end = i + path.len();
            break;
        }
        let trimmed = path.trim_end_matches([' ', '.', ',', '!', '?', ';']);
        let tail = &path[trimmed.len()..];
        let base = trimmed
            .rsplit(['\\', '/'])
            .next()
            .filter(|b| !b.is_empty())
            .unwrap_or("[path]");
        out.push_str(base);
        out.push_str(tail);
        i = end;
    }
    out
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn os_label() -> String {
    // GetVersionEx is shimmed; RtlGetVersion is the honest one.
    let mut v: windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW =
        unsafe { std::mem::zeroed() };
    v.dwOSVersionInfoSize =
        std::mem::size_of::<windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW>() as u32;
    let ok = unsafe {
        let ntdll =
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            false
        } else {
            let f = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
                ntdll,
                c"RtlGetVersion".as_ptr() as *const u8,
            );
            match f {
                Some(f) => {
                    let f: unsafe extern "system" fn(
                        *mut windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW,
                    ) -> i32 = std::mem::transmute(f);
                    f(&mut v) == 0
                }
                None => false,
            }
        }
    };
    if ok {
        format!(
            "Windows {}.{} build {}",
            v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber
        )
    } else {
        "Windows".to_string()
    }
}

/// Scrollbar drag: thumb top follows the pointer minus the
/// grab offset, mapped onto the scroll range.
fn drag_to(ctx: &mut Ctx, y: i32) {
    if let Some((slot, grab_dy, track, total_h, list_h)) = ctx.ui.drag_scroll {
        let thumb_h = ctx.ui.scrollbar.map(|(_, t, _, _, _, _)| t.h).unwrap_or(28);
        let travel = (track.h - thumb_h).max(1);
        let max_s = (total_h - list_h).max(0);
        let frac = ((y - grab_dy - track.y) as f32 / travel as f32).clamp(0.0, 1.0);
        ctx.ui.scroll[slot] = (frac * max_s as f32) as i32;
    }
}

/// Update notes scrollbar drag, same mapping as the list.
fn update_drag_to(ctx: &mut Ctx, y: i32) {
    if let Some((grab_dy, track, total_h, view_h)) = ctx.ui.update_drag {
        let thumb_h = ctx.ui.update_scrollbar.map(|(_, t, ..)| t.h).unwrap_or(28);
        let travel = (track.h - thumb_h).max(1);
        let max_s = (total_h - view_h).max(0);
        let frac = ((y - grab_dy - track.y) as f32 / travel as f32).clamp(0.0, 1.0);
        if let Some(Prompt::Update { scroll }) = &mut ctx.ui.prompt {
            *scroll = (frac * max_s as f32) as i32;
        }
    }
}

fn click(ctx: &mut Ctx, hwnd: HWND, x: i32, y: i32) {
    ctx.ui.menu_at = Some((x, y));
    // A click dismisses the tooltip until the pointer rests again.
    ctx.ui.hover_since = std::time::Instant::now();
    // The mouse is the input in use now: the focus ring
    // hides until Tab, wherever the click lands.
    ctx.ui.focus_visible = false;
    // Only the topmost open layer takes the click: a click
    // outside the prompt panel used to land on the schedule
    // editor's Save underneath and dispatch it.
    let hit = ctx.ui.hit_top(x, y);
    let act = hit
        .map(|i| ctx.ui.regions[i].act.clone())
        .unwrap_or(Act::None);
    // A modal prompt is the only thing that takes clicks.
    if ctx.ui.modal() {
        if matches!(
            act,
            Act::PromptField
                | Act::ConfirmAccept
                | Act::ConfirmCancel
                | Act::UpdateInstall
                | Act::UpdateLater
                | Act::UpdateDismiss
                | Act::UpdateCancel
        ) {
            ctx.ui.focus_from_click(hit, &act);
            let field = act == Act::PromptField;
            dispatch(ctx, hwnd, act);
            if field {
                place_caret(ctx, hwnd, FieldKind::Prompt, x);
            }
            invalidate(hwnd);
        } else {
            // Empty space or panel padding: no stale hidden
            // focus for Enter to re-fire. A modal dialog
            // always has a default stop, so seed it now
            // (ring hidden) rather than clear and let a
            // fast Enter fall through to accept.
            ctx.ui.focus = None;
            ctx.ui.focus_act = if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
                update_default_focus(ctx)
            } else {
                Some(Act::PromptField)
            };
            invalidate(hwnd);
        }
        return;
    }
    // The schedule editor is a dialog: only its own controls
    // answer, and a click outside it closes it.
    if ctx.ui.sched_edit.is_some() {
        let editor_act = matches!(
            act,
            Act::SchedSave
                | Act::SchedCancel
                | Act::SchedEnabled
                | Act::SchedMode(_)
                | Act::SchedDay(_)
                | Act::SchedTime(_)
                | Act::ScheduleClear(_)
        );
        // In the editor's own layer (its panel swallows
        // padding clicks), or outside it entirely.
        let in_panel = hit.is_some();
        if editor_act {
            ctx.ui.focus_from_click(hit, &act);
            dispatch(ctx, hwnd, act);
        } else if !in_panel {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Sched);
        } else {
            // Panel padding: clear focus rather than leave
            // it hidden on a control Enter would re-fire.
            ctx.ui.focus_from_click(hit, &act);
        }
        invalidate(hwnd);
        return;
    }
    if ctx.ui.detail.is_some() {
        // Only the panel's own controls answer. Its interior
        // swallows the click; anything outside closes it —
        // buried list buttons never dispatch under the panel.
        let in_panel = hit.is_some();
        if in_panel && !matches!(act, Act::None) {
            ctx.ui.focus_from_click(hit, &act);
            dispatch(ctx, hwnd, act);
        } else if !in_panel {
            ctx.ui.detail = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Detail);
        } else {
            // Panel padding: clear focus rather than leave
            // it hidden on a control Enter would re-fire.
            ctx.ui.focus_from_click(hit, &act);
        }
        invalidate(hwnd);
        return;
    }
    // Clicking elsewhere ends editing: search keeps its text,
    // the rate field commits.
    if !matches!(act, Act::SearchFocus | Act::SearchClear) {
        ctx.ui.search_focus = false;
    }
    if !matches!(act, Act::RateEdit) && ctx.ui.rate_edit.is_some() {
        commit_rate(ctx);
    }
    ctx.ui.focus_from_click(hit, &act);
    let field = match act {
        Act::SearchFocus => Some(FieldKind::Search),
        Act::RateEdit => Some(FieldKind::Rate),
        _ => None,
    };
    dispatch(ctx, hwnd, act);
    if let Some(kind) = field {
        place_caret(ctx, hwnd, kind, x);
    }
    invalidate(hwnd);
}

/// A text prompt prefilled with `value`, selected whole
/// so typing replaces it and an arrow collapses to tweak.
fn prompt_text(title: &str, hint: &str, value: String, act: TextAct) -> Prompt {
    let mut value = TextEdit::from(value);
    value.select_all();
    Prompt::Text {
        title: title.into(),
        hint: hint.into(),
        value,
        act,
        error: None,
    }
}

fn dispatch(ctx: &mut Ctx, hwnd: HWND, act: Act) {
    let menu_at = ctx.ui.menu_at.take();
    let snap = ctx.snap();
    let engine_ok = chrome::engine_ok(&snap);
    match act {
        Act::Tab(t) => ctx.ui.set_tab(t),
        Act::Mode(path, mode) => {
            if engine_ok {
                ctx.app.send(Cmd::Mode(path, mode));
            }
        }
        Act::Block(path) => {
            let blocked = crate::sys::lock(&ctx.app.state).blocked.contains_key(&path);
            ctx.app.send(Cmd::Block(path, !blocked));
        }
        Act::AppMenu(path) => app_menu(ctx, hwnd, &path, &snap, menu_at),
        Act::ConnMenu(i) => conn_menu(ctx, hwnd, i, menu_at),
        Act::Focus => {
            // Live state, not the snapshot: two clicks inside
            // one tick used to send the same value and swallow
            // the second click.
            let on = crate::sys::lock(&ctx.app.state).settings.focus;
            ctx.app.send(Cmd::Focus(!on));
        }
        Act::Guard => {
            let on = crate::sys::lock(&ctx.app.state).settings.guard;
            ctx.app.send(Cmd::Guard(!on));
        }
        Act::RateEdit => {
            if ctx.ui.rate_edit.is_none() {
                // Prefilled with the current rate, selected
                // whole: opening blank read as "the value
                // was cleared", and typing replaces the
                // rate instead of appending to it. A click
                // then places the caret where it landed.
                let mut edit = TextEdit::from(snap.limit_kb.to_string());
                edit.select_all();
                ctx.ui.rate_edit = Some(edit);
            }
            ctx.ui.search_focus = false;
        }
        Act::RatePresets => {
            ctx.ui.rate_edit = None;
            if let Some(v) = presets_menu(hwnd, snap.limit_kb, menu_at) {
                ctx.app.send(Cmd::LimitRate(v));
            }
        }
        Act::SearchFocus => {
            focus_search(&mut ctx.ui);
        }
        Act::SearchClear => {
            ctx.ui.search_edit().clear();
            focus_search(&mut ctx.ui);
        }
        Act::Sort(k) => {
            if ctx.ui.sort == k {
                ctx.ui.sort_desc = !ctx.ui.sort_desc;
            } else {
                ctx.ui.sort = k;
                // Names read A to Z first; numbers biggest first.
                ctx.ui.sort_desc = k != crate::core::settings::SortKey::Name;
            }
            ctx.app.send(Cmd::Sort(ctx.ui.sort, ctx.ui.sort_desc));
            ctx.ui.frozen = None;
            ctx.ui.scroll[0] = 0;
        }
        Act::ConnFilter(path, _, _) => {
            ctx.ui.conn_filter = Some(path);
            ctx.ui.scroll[1] = 0;
            ctx.ui.set_tab(Tab::Conns);
            // The view switch cleared focus; land on the
            // filter chip that just appeared, the control
            // that undoes this, instead of nowhere.
            ctx.ui.focus_act = Some(Act::ConnFilterClear);
        }
        Act::ConnFilterClear => {
            ctx.ui.conn_filter = None;
            ctx.ui.scroll[1] = 0;
            // The chip just vanished under focus: land on
            // the search beside it, not on a dead identity
            // the next Tab would restart from the header.
            ctx.ui.focus = None;
            ctx.ui.focus_act = Some(Act::SearchFocus);
        }
        Act::Tweak(id) => {
            let phase = snap
                .tweaks
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.phase)
                .unwrap_or(TweakPhase::Off);
            if phase != TweakPhase::Working {
                ctx.app.send(Cmd::Tweak(id, phase != TweakPhase::On));
            }
        }
        Act::AppMenuMain => main_menu(ctx, hwnd, menu_at),
        Act::Telegram => open_url("https://t.me/iK4w4"),
        Act::Github => open_url("https://github.com/iK4w4/Airo"),
        Act::AppDetail(path) => {
            ctx.ui.push_focus_return(LayerKind::Detail);
            ctx.ui.detail = Some(path);
            // Open with a stop seeded (Close), ring shown
            // only when the keyboard opened it: without
            // this the panel was keyboard-dead until Tab,
            // and focus still named the buried row.
            seed_layer_focus(&mut ctx.ui);
        }
        Act::AppDetailClose => {
            ctx.ui.detail = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Detail);
        }
        Act::ProfileMenu => profile_menu(ctx, hwnd, &snap, menu_at),
        Act::ProfileSave => {
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(prompt_text(
                "Save profile",
                "A name for this set of rules. Saving replaces a profile with the same name.",
                String::new(),
                TextAct::SaveProfile,
            ));
        }
        Act::ProfileDelete(name) => {
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
                format!("Delete the profile \u{201c}{name}\u{201d}? The rules it holds are lost; the rules in force right now are not touched."),
                ConfirmAction::DeleteProfile(name),
            )));
        }
        Act::ScheduleEdit(path) => {
            let draft = {
                let st = crate::sys::lock(&ctx.app.state);
                views::sched::draft_for(&st.schedules, &path)
            };
            ctx.ui.push_focus_return(LayerKind::Sched);
            ctx.ui.sched_draft = Some(draft);
            ctx.ui.sched_edit = Some(path);
            // Seed Save, ring shown only when the keyboard
            // opened the editor (see AppDetail).
            seed_layer_focus(&mut ctx.ui);
        }
        Act::ScheduleClear(path) => {
            ctx.app.send(Cmd::ClearSchedule(path));
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Sched);
        }
        Act::SchedMode(m) => {
            if let Some(d) = &mut ctx.ui.sched_draft {
                d.mode = m;
            }
        }
        Act::SchedDay(bit) => {
            if let Some(d) = &mut ctx.ui.sched_draft {
                d.days ^= bit;
            }
        }
        Act::SchedTime(start) => {
            let cur = ctx
                .ui
                .sched_draft
                .as_ref()
                .map(|d| if start { d.start_min } else { d.end_min })
                .unwrap_or(0);
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(prompt_text(
                if start { "Start time" } else { "End time" },
                "24-hour time, HH:MM. A window that ends before it starts runs past midnight.",
                views::sched::min_label(cur),
                if start {
                    TextAct::ScheduleStart
                } else {
                    TextAct::ScheduleEnd
                },
            ));
        }

        Act::BudgetEdit => {
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(prompt_text(
                "Monthly budget",
                "In MB, download and upload together, up to 10,000,000. 0 turns the budget bar off.",
                snap.budget_mb.to_string(),
                TextAct::Budget,
            ));
        }
        Act::AppLimitEdit(path) => {
            let cur = crate::sys::lock(&ctx.app.state)
                .limits
                .get(&path)
                .copied()
                .unwrap_or(0);
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(prompt_text(
                "This app's Limit rate",
                "In KB/s, each way, 10\u{2013}100,000. 0 uses the shared toolbar rate.",
                cur.to_string(),
                TextAct::AppLimit(path),
            ));
        }
        Act::ExportUsage => {
            ctx.app.send(Cmd::ExportUsage);
        }
        Act::DiagCopy => {
            let report = build_report(&ctx.app, &snap);
            *crate::sys::lock(&ctx.app.notice) = Some(
                if copy_text(hwnd, &report.to_text()) {
                    "Diagnostics copied to the clipboard."
                } else {
                    "Diagnostics copy failed. Use Save report instead."
                }
                .into(),
            );
        }
        Act::DiagSave => {
            let report = build_report(&ctx.app, &snap);
            match ctx
                .app
                .store
                .write("airo-diagnostics.txt", &report.to_text())
            {
                Ok(()) => {
                    let p = ctx.app.store.path("airo-diagnostics.txt");
                    *crate::sys::lock(&ctx.app.notice) =
                        Some(format!("Diagnostics saved to {}", p.display()));
                }
                Err(e) => {
                    *crate::sys::lock(&ctx.app.notice) =
                        Some(format!("Diagnostics save failed: {e}"));
                }
            }
        }
        Act::NoticeDismiss => {
            *crate::sys::lock(&ctx.app.notice) = None;
            // The banner vanished under focus (see
            // ConnFilterClear): land on the current tab.
            ctx.ui.focus = None;
            ctx.ui.focus_act = Some(Act::Tab(ctx.ui.tab));
        }
        Act::PromptField => {
            // Clicking the field only focuses it (the click
            // handler already moved focus); typing follows.
            ctx.ui.focus_act = Some(Act::PromptField);
        }
        Act::SchedEnabled => {
            if let Some(d) = &mut ctx.ui.sched_draft {
                d.enabled = !d.enabled;
            }
        }
        Act::SchedSave => {
            if let Some(draft) = ctx.ui.sched_draft.clone() {
                // Never save a schedule that cannot run or
                // that config reload would reject.
                if draft.days == 0 || draft.start_min == draft.end_min {
                    return;
                }
                ctx.app.send(Cmd::SetSchedule(draft));
                ctx.ui.sched_edit = None;
                ctx.ui.sched_draft = None;
                close_layer_focus(&mut ctx.ui, LayerKind::Sched);
            }
        }
        Act::SchedCancel => {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Sched);
        }
        Act::ConfirmAccept => {
            let Some(prompt) = ctx.ui.prompt.clone() else {
                return;
            };
            match prompt {
                // The update dialog has its own buttons.
                Prompt::Update { .. } => {}
                Prompt::Confirm(c) => {
                    if c.armed() {
                        match c.action {
                            ConfirmAction::RemoveAll => ctx.app.send(Cmd::RemoveAll),
                            ConfirmAction::Kill(path) => ctx.app.send(Cmd::Kill(path)),
                            ConfirmAction::DeleteProfile(name) => {
                                ctx.app.send(Cmd::DeleteProfile(name))
                            }
                            ConfirmAction::None => {}
                        }
                        ctx.ui.prompt = None;
                    }
                }
                Prompt::Text { value, act, .. } => {
                    // Invalid input says why, in place; it never
                    // just does nothing.
                    let fail = |ctx: &mut Ctx, msg: &str| {
                        if let Some(Prompt::Text { error, .. }) = &mut ctx.ui.prompt {
                            *error = Some(msg.to_string());
                        }
                    };
                    match act {
                        TextAct::SaveProfile => {
                            if value.trim().is_empty() {
                                fail(ctx, "Give the profile a name first.");
                            } else if value.trim().len()
                                > crate::core::settings::MAX_PROFILE_NAME_LEN
                            {
                                // Visible refusal: past the cap
                                // the name would save but never
                                // read back.
                                fail(ctx, "That name is too long to save.");
                            } else {
                                ctx.app.send(Cmd::SaveProfile(value.trim().to_string()));
                                ctx.ui.prompt = None;
                            }
                        }
                        // Range-checked in place, as the hints
                        // promise: the backend clamps silently,
                        // so accepting 1 or 999999999 here
                        // closed the prompt on a different rate
                        // than the one typed.
                        TextAct::Budget => match value.trim().parse::<u32>() {
                            Ok(v) if v <= 10_000_000 => {
                                ctx.app.send(Cmd::BudgetMb(v));
                                ctx.ui.prompt = None;
                            }
                            _ => fail(ctx, "In MB, up to 10,000,000. 0 turns the budget off."),
                        },
                        TextAct::AppLimit(path) => match value.trim().parse::<u32>() {
                            Ok(v) if v == 0 || (10..=100_000).contains(&v) => {
                                ctx.app.send(Cmd::AppLimit(path, v));
                                ctx.ui.prompt = None;
                            }
                            _ => fail(ctx, "In KB/s, 10 to 100,000. 0 uses the shared rate."),
                        },
                        TextAct::ScheduleStart | TextAct::ScheduleEnd => {
                            if let Some(m) = views::sched::parse_min(&value) {
                                if let Some(d) = &mut ctx.ui.sched_draft {
                                    if act == TextAct::ScheduleStart {
                                        d.start_min = m;
                                    } else {
                                        d.end_min = m;
                                    }
                                }
                                ctx.ui.prompt = None;
                            } else {
                                fail(ctx, "Use 24-hour HH:MM, like 18:30.");
                            }
                        }
                    }
                }
            }
            if ctx.ui.prompt.is_none() {
                close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
            } else {
                // Refused (unarmed confirm, invalid value):
                // focus returns to the field so typing fixes
                // it, instead of staying on the button.
                ctx.ui.focus_act = Some(Act::PromptField);
            }
        }
        Act::ConfirmCancel => {
            // A prompt over the schedule editor (a time field)
            // cancels the prompt only, not the editor; the
            // editor's own Cancel is Act::SchedCancel.
            if ctx.ui.prompt.is_some() {
                ctx.ui.prompt = None;
                close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
            }
        }
        Act::UpdateOpen => {
            if ctx.ui.prompt.is_none() {
                ctx.ui.push_focus_return(LayerKind::Prompt);
                ctx.ui.prompt = Some(Prompt::Update { scroll: 0 });
                // Default button focused: Install when
                // installable, else Cancel or Close. Enter
                // activates it. The ring keeps the opening
                // input's visibility: a click hid it, a
                // keyboard open shows where Enter will land.
                ctx.ui.focus_act = update_default_focus(ctx);
            }
        }
        Act::UpdateInstall => {
            ctx.app.install_update();
            ctx.ui.focus_act = Some(Act::UpdateCancel);
        }
        Act::UpdateLater => {
            // Esc / Later / Close. While installing there is
            // nothing to put off: Airo is already closing.
            let installing = matches!(
                crate::sys::lock(&ctx.app.update).phase,
                UpdatePhase::Installing { .. }
            );
            if !installing {
                ctx.app.later_update();
                ctx.ui.prompt = None;
                close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
            }
        }
        Act::UpdateDismiss => {
            ctx.app.dismiss_update();
            ctx.ui.prompt = None;
            close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
        }
        Act::UpdateCancel => {
            // Immediate: the phase changes now, the dialog
            // stays open showing the result.
            ctx.app.cancel_update();
            ctx.ui.focus_act = update_default_focus(ctx);
        }
        Act::UpdateBannerDismiss => {
            // The banner's ✕ only puts the update off (Later);
            // never offering a version again is the dialog's
            // explicit Dismiss button, not a one-click ✕.
            ctx.app.banner_later();
            ctx.ui.focus = None;
            ctx.ui.focus_act = Some(Act::Tab(ctx.ui.tab));
        }
        // An informational stop presses nothing; its job is
        // the tooltip focus already shows.
        Act::Info(_) | Act::InfoDay(_) | Act::None => {}
    }
}

/// The update dialog's default button for the current phase.
fn update_default_focus(ctx: &Ctx) -> Option<Act> {
    let phase = crate::sys::lock(&ctx.app.update).phase.clone();
    match &phase {
        UpdatePhase::Available { release, .. }
            if crate::core::update::checksum_preflight(release).is_ok() =>
        {
            Some(Act::UpdateInstall)
        }
        UpdatePhase::Failed {
            release: Some(_),
            retryable: true,
            ..
        } => Some(Act::UpdateInstall),
        UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Verifying { .. } => {
            Some(Act::UpdateCancel)
        }
        UpdatePhase::Installing { .. } => None,
        _ => Some(Act::UpdateLater),
    }
}

/// One Page Up / Page Down step in the update notes: the
/// notes viewport the last paint measured (its scrollbar
/// geometry), less a line of overlap — not half the window
/// height, which overshot the dialog's notes box. Notes
/// that fit have no scrollbar and nothing to page.
fn notes_page_step(ctx: &Ctx) -> i32 {
    let view_h = ctx
        .ui
        .update_scrollbar
        .map(|(_, _, _, _, view_h)| view_h)
        .unwrap_or(0);
    layout::page_step(view_h, layout::row_height(ctx.ui.scale))
}

/// Scroll the update dialog's notes, clamped to the range
/// the last paint measured. The stored offset is clamped
/// before the step too: after a resize shrank the range, a
/// Page Up from a stale offset past the end must step from
/// the end, not jump straight to it.
fn scroll_update(ctx: &mut Ctx, dy: i32) {
    if let Some(Prompt::Update { scroll }) = &mut ctx.ui.prompt {
        let max = ctx.ui.update_max_scroll.max(0);
        *scroll = (*scroll).clamp(0, max).saturating_add(dy).clamp(0, max);
    }
}

fn commit_rate(ctx: &mut Ctx) {
    if let Some(text) = ctx.ui.rate_edit.take() {
        if let Ok(v) = text.parse::<u32>() {
            ctx.app.send(Cmd::LimitRate(v.clamp(10, 100_000)));
        }
    }
}

fn char_input(ctx: &mut Ctx, hwnd: HWND, ch: u32) {
    // The WM_CHAR twin of a handled Enter/Space/Tab keydown:
    // without this it replays into the prompt/editor the
    // keydown just opened and instantly confirms it.
    if ctx.ui.eat_char {
        ctx.ui.eat_char = false;
        if matches!(ch, 9 | 13 | 27 | 32) {
            return;
        }
    }
    // Astral chars arrive as two WM_CHAR surrogates:
    // hold the high half, insert the joined char when
    // the low half lands. A lone half inserts nothing.
    if (0xD800..0xDC00).contains(&ch) {
        ctx.ui.pending_surrogate = Some(ch);
        return;
    }
    let ch = if (0xDC00..0xE000).contains(&ch) {
        match ctx.ui.pending_surrogate.take() {
            Some(high) => match textedit::join_surrogates(high, ch) {
                Some(c) => c as u32,
                None => return,
            },
            None => return,
        }
    } else {
        ctx.ui.pending_surrogate = None;
        ch
    };
    // A prompt button has focus: typing is not field input
    // (Space/Enter press the button in key_down; letters
    // and Backspace do nothing, like a Win32 dialog).
    let prompt_button_focused = ctx.ui.prompt.is_some()
        && matches!(
            ctx.ui.focus_act,
            Some(Act::ConfirmAccept) | Some(Act::ConfirmCancel)
        );
    if prompt_button_focused {
        return;
    }
    // Ctrl+V pastes into the editor that has the keyboard,
    // like every Windows text box. The type-to-confirm
    // prompt is the one exception: its word must be typed.
    if ch == 22 {
        paste_input(ctx, hwnd);
        invalidate(hwnd);
        return;
    }
    // Ctrl+Backspace (WM_CHAR 127) deletes the word
    // before the caret in the editor that has the
    // keyboard, like every Windows text box. The
    // type-to-confirm prompt is exempt, as with paste:
    // its word is typed and erased letter by letter.
    if ch == 127 {
        if matches!(ctx.ui.prompt, Some(Prompt::Confirm(_))) {
            return;
        }
        let Some(kind) = active_field(ctx) else {
            return;
        };
        if let Some(edit) = field_edit_mut(ctx, kind) {
            edit.delete_word_back();
        }
        if kind == FieldKind::Search {
            let ti = ctx.ui.tab_index();
            ctx.ui.scroll[ti] = 0;
        }
        invalidate(hwnd);
        return;
    }
    let c = char::from_u32(ch);
    let mut changed = true;
    // The update dialog takes no typed text.
    if matches!(ctx.ui.prompt, Some(Prompt::Update { .. })) {
        return;
    }
    // A modal prompt owns the keyboard.
    if let Some(prompt) = &mut ctx.ui.prompt {
        let mut closed = false;
        match prompt {
            Prompt::Update { .. } => {}
            Prompt::Confirm(cf) => match ch {
                13 => {
                    if cf.armed() {
                        dispatch(ctx, hwnd, Act::ConfirmAccept);
                    }
                }
                27 => {
                    ctx.ui.prompt = None;
                    closed = true;
                }
                8 => {
                    cf.edit.backspace();
                }
                _ => {
                    if let Some(ch) = c {
                        cf.type_char(ch);
                    }
                }
            },
            Prompt::Text { value, .. } => match ch {
                13 => dispatch(ctx, hwnd, Act::ConfirmAccept),
                27 => {
                    ctx.ui.prompt = None;
                    closed = true;
                }
                8 => {
                    value.backspace();
                }
                _ => {
                    if let Some(ch) = c {
                        if !ch.is_control() {
                            value.insert_char(ch, 48);
                        }
                    }
                }
            },
        }
        if closed {
            close_layer_focus(&mut ctx.ui, LayerKind::Prompt);
        }
        invalidate(hwnd);
        return;
    }
    if ctx.ui.sched_edit.is_some() {
        return;
    }
    // The detail panel owns the keyboard: no type-to-search
    // (or search/rate typing) into the buried list behind it.
    if ctx.ui.detail.is_some() {
        return;
    }
    if ctx.ui.rate_edit.is_some() {
        match ch {
            13 => commit_rate(ctx),
            9 => {
                // Tab commits and moves on, Shift+Tab back:
                // it used to commit and strand focus nowhere,
                // so the next Tab restarted from the header.
                commit_rate(ctx);
                ctx.ui.focus_act = Some(Act::RateEdit);
                tab_focus(ctx, hwnd, unsafe { GetKeyState(0x10) } < 0);
                // This char IS the Tab twin tab_focus eats.
                ctx.ui.eat_char = false;
            }
            27 => ctx.ui.rate_edit = None,
            8 => {
                if let Some(t) = &mut ctx.ui.rate_edit {
                    t.backspace();
                }
            }
            _ => match (c, &mut ctx.ui.rate_edit) {
                // Digits only; a refused key keeps the
                // selection standing.
                (Some(d), Some(t)) if d.is_ascii_digit() => {
                    if !t.insert_char(d, 6) {
                        changed = false;
                    }
                }
                _ => changed = false,
            },
        }
    } else if ctx.ui.search_focus {
        match ch {
            27 => {
                if ctx.ui.search().is_empty() {
                    ctx.ui.search_focus = false;
                } else {
                    ctx.ui.search_edit().clear();
                }
            }
            8 => {
                ctx.ui.search_edit().backspace();
                let ti = ctx.ui.tab_index();
                ctx.ui.scroll[ti] = 0;
            }
            13 => ctx.ui.search_focus = false,
            9 => {
                // Tab moves to the next control (Shift+Tab
                // back), like every Windows search box; it
                // used to only unfocus, stranding the walk.
                ctx.ui.search_focus = false;
                ctx.ui.focus_act = Some(Act::SearchFocus);
                tab_focus(ctx, hwnd, unsafe { GetKeyState(0x10) } < 0);
                ctx.ui.eat_char = false;
            }
            _ => match c {
                Some(ch) if !ch.is_control() => {
                    if ctx.ui.search_edit().insert_char(ch, 64) {
                        let ti = ctx.ui.tab_index();
                        ctx.ui.scroll[ti] = 0;
                    } else {
                        changed = false;
                    }
                }
                _ => changed = false,
            },
        }
    } else {
        // Type to search: a printable key on a view with a search
        // box starts searching right away.
        match c {
            Some(ch) if ctx.ui.has_search() && !ch.is_control() && !ch.is_whitespace() => {
                focus_search(&mut ctx.ui);
                ctx.ui.search_edit().clear();
                ctx.ui.search_edit().insert_char(ch, 64);
                let ti = ctx.ui.tab_index();
                ctx.ui.scroll[ti] = 0;
            }
            _ => changed = false,
        }
    }
    if changed {
        invalidate(hwnd);
    }
}

/// Popup menu at `at` (client coordinates: the click point,
/// or the focused control for keyboard use), falling back to
/// the cursor; returns the chosen item id (1-based) or 0.
/// `items` are (label, checked, enabled); None = separator.
fn popup(hwnd: HWND, items: &[Option<(&str, bool, bool)>], at: Option<(i32, i32)>) -> usize {
    unsafe {
        let m = CreatePopupMenu();
        if m.is_null() {
            return 0;
        }
        for (i, it) in items.iter().enumerate() {
            match it {
                Some((label, checked, enabled)) => {
                    let mut flags = MF_STRING;
                    if *checked {
                        flags |= MF_CHECKED;
                    }
                    if !*enabled {
                        flags |= MF_GRAYED;
                    }
                    AppendMenuW(m, flags, i + 1, wide(label).as_ptr());
                }
                None => {
                    AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
                }
            }
        }
        let mut pt = POINT { x: 0, y: 0 };
        match at {
            Some((x, y)) => {
                pt = POINT { x, y };
                ClientToScreen(hwnd, &mut pt);
            }
            None => {
                GetCursorPos(&mut pt);
            }
        }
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
        PostMessageW(hwnd, WM_NULL, 0, 0);
        cmd.max(0) as usize
    }
}

fn presets_menu(hwnd: HWND, current: u32, at: Option<(i32, i32)>) -> Option<u32> {
    let labels: Vec<String> = RATE_PRESETS
        .iter()
        .map(|&v| crate::core::fmt::preset_label(v))
        .collect();
    let items: Vec<Option<(&str, bool, bool)>> = RATE_PRESETS
        .iter()
        .zip(&labels)
        .map(|(&v, l)| Some((l.as_str(), v == current, true)))
        .collect();
    let pick = popup(hwnd, &items, at);
    if pick >= 1 {
        RATE_PRESETS.get(pick - 1).copied()
    } else {
        None
    }
}

fn app_menu(ctx: &mut Ctx, hwnd: HWND, path: &str, snap: &Snapshot, at: Option<(i32, i32)>) {
    let engine_ok = chrome::engine_ok(snap);
    let row = snap.apps.iter().find(|a| a.path == path);
    let name = row
        .map(|a| a.name.clone())
        .unwrap_or_else(|| path.rsplit('\\').next().unwrap_or(path).to_string());
    let mode = crate::sys::lock(&ctx.app.state).modes.get(path).copied();
    let blocked = crate::sys::lock(&ctx.app.state).blocked.contains_key(path);
    let running = row.map(|a| a.running).unwrap_or(false);
    let file = path.contains('\\');
    let has_sched = crate::sys::lock(&ctx.app.state)
        .schedules
        .iter()
        .any(|s| s.path == path);
    let items = [
        Some(("Details", false, file)),
        None,
        Some(("Boost", mode == Some(Mode::Boost), engine_ok && file)),
        Some(("Limit", mode == Some(Mode::Limit), engine_ok && file)),
        Some(("Block", blocked, file)),
        Some(("Schedule\u{2026}", has_sched, file)),
        Some((
            "Limit rate\u{2026}",
            crate::sys::lock(&ctx.app.state).limits.contains_key(path),
            engine_ok && file,
        )),
        None,
        Some(("Show connections", false, true)),
        Some(("Open file location", false, file)),
        Some(("Copy path", false, file)),
        None,
        Some((
            "End process\u{2026}",
            false,
            running && file && !crate::core::attrib::never_kill(path),
        )),
    ];
    match popup(hwnd, &items, at) {
        1 => dispatch(ctx, hwnd, Act::AppDetail(path.into())),
        3 => dispatch(ctx, hwnd, Act::Mode(path.into(), Mode::Boost)),
        4 => dispatch(ctx, hwnd, Act::Mode(path.into(), Mode::Limit)),
        5 => dispatch(ctx, hwnd, Act::Block(path.into())),
        6 => dispatch(ctx, hwnd, Act::ScheduleEdit(path.into())),
        7 => dispatch(ctx, hwnd, Act::AppLimitEdit(path.into())),
        9 => dispatch(ctx, hwnd, Act::ConnFilter(path.into(), String::new(), 0)),
        10 => reveal(path),
        11 => {
            copy_text(hwnd, path);
        }
        13 => {
            // The shell's children are the apps it launched,
            // and they are not ended with it; say so instead
            // of promising a tree kill that will not happen.
            let tail = if crate::core::attrib::kill_expands_to_children(path) {
                "Its child processes end too."
            } else {
                "Apps it opened stay running."
            };
            ctx.ui.push_focus_return(LayerKind::Prompt);
            ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
                format!(
                    "End every {name} process? Anything unsaved in {name} will be lost. {tail}"
                ),
                ConfirmAction::Kill(path.into()),
            )));
        }
        _ => {}
    }
}

fn conn_menu(ctx: &mut Ctx, hwnd: HWND, i: usize, at: Option<(i32, i32)>) {
    let Some((path, ip, name, port)) = ctx.ui.conn_rows.get(i).cloned() else {
        return;
    };
    let addr = if ip.contains(':') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    };
    let items = [
        Some(("Copy address", false, true)),
        Some(("Copy host name", false, name.is_some())),
        None,
        Some(("Show only this app", false, ctx.ui.conn_filter.is_none())),
    ];
    match popup(hwnd, &items, at) {
        1 => {
            copy_text(hwnd, &addr);
        }
        2 => {
            if let Some(n) = name {
                copy_text(hwnd, &n);
            }
        }
        4 => dispatch(ctx, hwnd, Act::ConnFilter(path, String::new(), 0)),
        _ => {}
    }
}

/// Quit for real. Posted, not done inline: destroying the window
/// frees this Ctx, and the handler that called us still holds it.
fn quit(ctx: &mut Ctx, hwnd: HWND) {
    ctx.app.cancel_update_for_quit();
    ctx.app.window_closed_cleanly.store(true, Ordering::Relaxed);
    ctx.app.stop.store(true, Ordering::Relaxed);
    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
}

fn main_menu(ctx: &mut Ctx, hwnd: HWND, at: Option<(i32, i32)>) {
    let snap = ctx.snap();
    let (tray_on, update_check_on) = {
        let st = crate::sys::lock(&ctx.app.state);
        (st.settings.tray, st.settings.update_check)
    };
    let zoom = format!("Reset zoom ({}%)", (ctx.ui.zoom * 100.0).round() as i32);
    let budget = if snap.budget_mb == 0 {
        "Monthly budget (off)\u{2026}".to_string()
    } else {
        format!("Monthly budget ({} MB)\u{2026}", snap.budget_mb)
    };
    // The update entry names what clicking it does right now:
    // open the waiting update, or check by hand.
    let (update_label, update_enabled) = {
        let ui = crate::sys::lock(&ctx.app.update);
        match &ui.phase {
            UpdatePhase::Available { release, .. } => {
                (format!("Update to {}\u{2026}", release.version), true)
            }
            UpdatePhase::Checking => ("Checking for updates\u{2026}".into(), false),
            UpdatePhase::Downloading { .. } => ("Downloading update\u{2026}".into(), true),
            UpdatePhase::Verifying { .. } => ("Checking the download\u{2026}".into(), true),
            UpdatePhase::Installing { .. } => ("Installing update\u{2026}".into(), true),
            UpdatePhase::Failed {
                release: Some(release),
                retryable: true,
                ..
            } => (format!("Update to {}\u{2026}", release.version), true),
            UpdatePhase::Failed {
                release: Some(release),
                ..
            } => (
                format!("Airo {} could not be installed\u{2026}", release.version),
                true,
            ),
            _ => ("Check for updates".into(), true),
        }
    };
    let items: Vec<Option<(String, bool, bool)>> = vec![
        Some(("Keep running in the tray when closed".into(), tray_on, true)),
        Some((
            "Boost a foreground game automatically".into(),
            snap.autoboost,
            true,
        )),
        Some((budget, false, true)),
        Some((zoom, false, (ctx.ui.zoom - 1.0).abs() > 0.001)),
        Some(("Open Airo's folder".into(), false, true)),
        None,
        Some((update_label, false, update_enabled)),
        Some((
            "Check for updates automatically".into(),
            update_check_on,
            true,
        )),
        None,
        Some(("Save current rules as profile\u{2026}".into(), false, true)),
        None,
        Some(("Remove all rules\u{2026}".into(), false, true)),
        None,
        Some(("Quit Airo".into(), false, true)),
    ];
    let refs: Vec<Option<(&str, bool, bool)>> = items
        .iter()
        .map(|o| o.as_ref().map(|(l, c, e)| (l.as_str(), *c, *e)))
        .collect();
    match popup(hwnd, &refs, at) {
        1 => ctx.app.send(Cmd::Tray(!tray_on)),
        2 => {
            let on = crate::sys::lock(&ctx.app.state).settings.autoboost;
            ctx.app.send(Cmd::AutoBoost(!on));
        }
        3 => dispatch(ctx, hwnd, Act::BudgetEdit),
        4 => apply_zoom(ctx, hwnd, 1.0),
        5 => {
            let dir = ctx.app.store.path("");
            open_url(&dir.to_string_lossy());
        }
        7 => {
            // Manual check, and the dialog answers it (up to
            // date, waiting update, or why it failed). A waiting
            // offer is refreshed too, so a replaced asset or a
            // newer release replaces the stale one; a check or
            // download already running is left alone inside.
            ctx.app.check_updates(true);
            dispatch(ctx, hwnd, Act::UpdateOpen);
        }
        8 => ctx.app.send(Cmd::UpdateCheck(!update_check_on)),
        10 => dispatch(ctx, hwnd, Act::ProfileSave),
        12 => remove_all(ctx, hwnd),
        14 => quit(ctx, hwnd),
        _ => {}
    }
}

/// The profile menu: apply one, save the current rules as one,
/// or delete one (type-to-confirm).
fn profile_menu(ctx: &mut Ctx, hwnd: HWND, snap: &Snapshot, at: Option<(i32, i32)>) {
    let mut items: Vec<Option<(String, bool, bool)>> = Vec::new();
    for p in &snap.profiles {
        items.push(Some((p.clone(), *p == snap.active_profile, true)));
    }
    if !items.is_empty() {
        items.push(None);
    }
    items.push(Some((
        "Save current rules as profile\u{2026}".into(),
        false,
        true,
    )));
    if !snap.profiles.is_empty() {
        items.push(Some(("Delete a profile\u{2026}".into(), false, true)));
    }
    let refs: Vec<Option<(&str, bool, bool)>> = items
        .iter()
        .map(|o| o.as_ref().map(|(l, c, e)| (l.as_str(), *c, *e)))
        .collect();
    let pick = popup(hwnd, &refs, at);
    if pick == 0 {
        return;
    }
    let n = snap.profiles.len();
    // popup() numbers every item including the separator, so
    // Save sits after profiles + separator (or first, when
    // there are no profiles and no separator).
    let save_id = n + if n > 0 { 2 } else { 1 };
    if pick <= n {
        ctx.app
            .send(Cmd::ApplyProfile(snap.profiles[pick - 1].clone()));
    } else if pick == save_id {
        dispatch(ctx, hwnd, Act::ProfileSave);
    } else if pick == save_id + 1 {
        // Pick which one to delete, then confirm by typing.
        let refs: Vec<Option<(&str, bool, bool)>> = snap
            .profiles
            .iter()
            .map(|p| Some((p.as_str(), false, true)))
            .collect();
        let which = popup(hwnd, &refs, at);
        if which >= 1 && which <= n {
            dispatch(
                ctx,
                hwnd,
                Act::ProfileDelete(snap.profiles[which - 1].clone()),
            );
        }
    }
}

fn remove_all(ctx: &mut Ctx, _hwnd: HWND) {
    if ctx.ui.prompt.is_some() {
        // A confirm is already waiting (maybe from the tray):
        // never silently replace the question the user is
        // about to answer.
        return;
    }
    ctx.ui.push_focus_return(LayerKind::Prompt);
    ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
        "Remove every Boost, Limit and Block rule, every per-app rate, every schedule, and turn Focus and auto-boost off?",
        ConfirmAction::RemoveAll,
    )));
}

/// Ctrl+V: paste into whichever editor has the keyboard —
/// the text prompt, the rate box, the search — or, on a view
/// with a search box and no editor open, start searching
/// for the pasted text, the paste twin of type-to-search.
/// A confirm prompt never takes a paste.
fn paste_input(ctx: &mut Ctx, hwnd: HWND) {
    // A text prompt over the schedule editor (its time
    // field) or the detail panel is the editor that has
    // the keyboard: check it before the layers under it,
    // or Ctrl+V was dead exactly there. The confirm
    // prompt never takes a paste — its word is typed, so
    // a paste cannot arm CONFIRM — and the update dialog
    // takes no text at all.
    let text_prompt = matches!(ctx.ui.prompt, Some(Prompt::Text { .. }));
    if !text_prompt
        && (ctx.ui.prompt.is_some() || ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some())
    {
        return;
    }
    let Some(clip) = clipboard_text(hwnd) else {
        return;
    };
    if let Some(Prompt::Text { value, .. }) = &mut ctx.ui.prompt {
        let add = layout::pasted_text(&clip, value.room(48), false);
        value.insert_str(&add, 48);
    } else if let Some(t) = &mut ctx.ui.rate_edit {
        let add = layout::pasted_text(&clip, t.room(6), true);
        t.insert_str(&add, 6);
    } else if ctx.ui.search_focus {
        let add = layout::pasted_text(&clip, ctx.ui.search_edit().room(64), false);
        if !add.is_empty() && ctx.ui.search_edit().insert_str(&add, 64) {
            let ti = ctx.ui.tab_index();
            ctx.ui.scroll[ti] = 0;
        }
    } else if ctx.ui.has_search() {
        let add = layout::pasted_text(&clip, 64, false);
        if !add.is_empty() {
            focus_search(&mut ctx.ui);
            ctx.ui.search_edit().clear();
            ctx.ui.search_edit().insert_str(&add, 64);
            let ti = ctx.ui.tab_index();
            ctx.ui.scroll[ti] = 0;
        }
    }
}

/// The clipboard's text, if it holds any. Capped: an editor
/// here takes at most 64 characters, so a huge clipboard is
/// never copied whole just to keep its first line.
fn clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return None;
        }
        let mut out = None;
        let h = GetClipboardData(13); // CF_UNICODETEXT
        if !h.is_null() {
            // Cap by the block's real size: a malformed
            // clipboard block without a NUL inside it must
            // not be read past its end into the heap.
            let cap = (GlobalSize(h) / 2).min(4096);
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                if cap > 0 {
                    let block = std::slice::from_raw_parts(p, cap);
                    let mut units = Vec::new();
                    for &u in block {
                        if u == 0 {
                            break;
                        }
                        units.push(u);
                    }
                    out = Some(String::from_utf16_lossy(&units));
                }
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}

fn copy_text(hwnd: HWND, text: &str) -> bool {
    // Fill the block before touching the clipboard, so an
    // allocation failure leaves what the user had copied
    // alone instead of emptying it for nothing.
    let w = crate::core::diag::clipboard_units(text);
    let bytes = w.len() * 2;
    unsafe {
        let h = GlobalAlloc(0x0002, bytes); // GMEM_MOVEABLE
        if h.is_null() {
            return false;
        }
        let p = GlobalLock(h);
        if p.is_null() {
            GlobalFree(h);
            return false;
        }
        std::ptr::copy_nonoverlapping(w.as_ptr() as *const u8, p as *mut u8, bytes);
        GlobalUnlock(h);
        // The owner must be a real window: OpenClipboard(NULL)
        // plus EmptyClipboard sets the owner to NULL, which
        // makes SetClipboardData fail every time — the copy
        // used to empty the clipboard, put nothing back, and
        // still report success.
        if OpenClipboard(hwnd) == 0 {
            GlobalFree(h);
            return false;
        }
        // On success the clipboard owns the memory; on any
        // failure it is still ours to free.
        let ok = EmptyClipboard() != 0 && !SetClipboardData(13, h).is_null();
        if !ok {
            GlobalFree(h);
        }
        CloseClipboard();
        ok
    }
}

/// Open Explorer with the file selected. Only the Explorer
/// inside the Windows directory Windows reports: a bare name
/// would let the shell search default locations and run a
/// planted copy with Airo's rights. If Windows will not say
/// where it lives, nothing opens.
fn reveal(path: &str) {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return;
    }
    let Some(explorer) = explorer_exe(&String::from_utf16_lossy(&buf[..n])) else {
        return;
    };
    let args = format!("/select,\"{path}\"");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            wide(&explorer).as_ptr(),
            wide(&args).as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            wide(url).as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{engine_banner, redact_paths, scroll_add};

    #[test]
    fn raw_load_errors_reach_the_banner_as_a_sentence() {
        assert_eq!(
            engine_banner("no local app data"),
            "Rate controls are off: no local app data. Block, Kill and monitoring still work."
        );
        assert_eq!(
            engine_banner("driver library would not load (5)"),
            "Rate controls are off: driver library would not load (5). Block, Kill and monitoring still work."
        );
        // A finished sentence is not wrapped twice, and a
        // trailing period never doubles.
        assert_eq!(
            engine_banner("Rate controls are off: Windows refused to start the driver (error 5)."),
            "Rate controls are off: Windows refused to start the driver (error 5). Block, Kill and monitoring still work."
        );
        assert_eq!(
            engine_banner("The traffic engine hit a fault and restarted."),
            "Rate controls are off: The traffic engine hit a fault and restarted. Block, Kill and monitoring still work."
        );
    }

    #[test]
    fn holding_end_never_wraps_the_scroll() {
        // Ordinary steps, clamped at the top.
        assert_eq!(scroll_add(100, 28), 128);
        assert_eq!(scroll_add(100, -28), 72);
        assert_eq!(scroll_add(10, -28), 0);
        assert_eq!(scroll_add(0, -1), 0);
        // End steps by i32::MAX / 4; repeats saturate at
        // i32::MAX instead of wrapping negative (which the
        // top clamp then turned into a jump to the start).
        let end = i32::MAX / 4;
        assert_eq!(scroll_add(0, end), end);
        assert_eq!(scroll_add(end, end), end * 2);
        assert_eq!(scroll_add(end * 3, end), i32::MAX - 3);
        assert_eq!(scroll_add(i32::MAX - 3, end), i32::MAX);
        assert_eq!(scroll_add(i32::MAX, end), i32::MAX);
        // And back up from the saturated value still works.
        assert_eq!(scroll_add(i32::MAX, -28), i32::MAX - 28);
    }

    #[test]
    fn report_strings_keep_only_the_file_name() {
        // The notice that folds into the report verbatim.
        assert_eq!(
            redact_paths("Diagnostics saved to C:\\Users\\someone\\Airo\\airo-diagnostics.txt"),
            "Diagnostics saved to airo-diagnostics.txt"
        );
        assert_eq!(
            redact_paths("Usage exported to D:\\My Docs\\airo-usage.csv"),
            "Usage exported to airo-usage.csv"
        );
        // UNC, quoted, parenthesized, error suffix, sentence end.
        assert_eq!(
            redact_paths("failed: \\\\server\\share\\dir\\file.txt: access denied"),
            "failed: file.txt: access denied"
        );
        assert_eq!(
            redact_paths("could not open \"C:\\a b\\c.txt\" today"),
            "could not open \"c.txt\" today"
        );
        assert_eq!(redact_paths("saved (C:\\a\\b.txt)"), "saved (b.txt)");
        assert_eq!(redact_paths("saved to C:\\a\\b.txt."), "saved to b.txt.");
        // No path, no change; a time is not a drive path.
        assert_eq!(redact_paths("engine unavailable"), "engine unavailable");
        assert_eq!(redact_paths("at 18:30 daily"), "at 18:30 daily");
        assert_eq!(
            redact_paths("two: C:\\a\\one.txt and C:\\b\\two.txt"),
            "two: one.txt and two.txt"
        );
    }
}
