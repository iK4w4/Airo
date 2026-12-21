//! The window: creation, the message loop, double-buffered
//! painting, and dispatch. System work never happens here —
//! clicks become commands for the control thread.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{App, Cmd};
use crate::core::confirm::{Confirm, ConfirmAction};
use crate::core::diag::Report;
use crate::core::layout::{self, Rect};
use crate::core::settings::Mode;
use crate::model::{EngineState, Snapshot, TweakPhase};
use crate::sys::{single, tray, wide};

use super::chrome;
use super::state::{Act, Prompt, Tab, TextAct, UiState};
use super::theme::{self, Fonts};
use super::views;

const WM_SHOWAPP: u32 = 0x8002; // WM_APP + 2
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_TICK: usize = 1;
const TIMER_TIP: usize = 2;
// DWM: prefer rounded window corners on Windows 11 (attribute
// is ignored on Windows 10).
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: i32 = 2;
const VK_CONTROL: i32 = 0x11;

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
        ui.zoom = crate::sys::lock(&app.state).settings.zoom.clamp(80, 200) as f32 / 100.0;
        ui.rescale();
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
        // DPI x saved zoom), never larger than the work area.
        let zoom = crate::sys::lock(&app.state).settings.zoom as f32 / 100.0;
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0;
        let scale0 = if dpi > 0.0 { dpi * zoom } else { zoom };
        let (ww, wh) = work_area();
        let win_w = ((1040.0 * scale0) as i32).min(ww);
        let win_h = ((680.0 * scale0) as i32).min(wh);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Airo").as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            app_ptr as *const _,
        );
        if hwnd.is_null() {
            drop(Box::from_raw(app_ptr));
            return std::ptr::null_mut();
        }
        // Dark title bar and rounded corners where supported.
        let on: i32 = 1;
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &on as *const _ as *const _, 4);
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND as *const _ as *const _, 4);
        tray::add(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TIMER_TICK, 500, None);
        UpdateWindow(hwnd);

        // Second-launch show requests arrive on this event.
        let show_handle = instance.handle() as usize;
        let hwnd_usize = hwnd as usize;
        std::thread::spawn(move || loop {
            // A bounded wait so the thread can notice the window
            // is gone: a second launch after quit used to post to
            // a destroyed handle forever.
            let r = windows_sys::Win32::System::Threading::WaitForSingleObject(show_handle as *mut _, 500);
            if r != 0 {
                continue;
            }
            if IsWindow(hwnd_usize as *mut _) == 0 {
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

fn work_area() -> (i32, i32) {
    unsafe {
        let mut wa: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut _ as *mut _, 0);
        ((wa.right - wa.left).max(320), (wa.bottom - wa.top).max(240))
    }
}

fn load_exe_icon(hinst: windows_sys::Win32::Foundation::HINSTANCE) -> HICON {
    // The embedded resource icon (first icon in the exe); when
    // the build had no resource compiler, fall back to the raw
    // pixels the tray already uses, so the title bar is never
    // blank.
    unsafe {
        let h = LoadImageW(hinst, std::ptr::null::<u16>().wrapping_add(1), IMAGE_ICON, 32, 32, 0) as HICON;
        if !h.is_null() {
            h
        } else {
            tray::raw_icon()
        }
    }
}

fn xy(lparam: LPARAM) -> (i32, i32) {
    ((lparam as u32 & 0xffff) as i16 as i32, ((lparam as u32 >> 16) & 0xffff) as i16 as i32)
}

fn invalidate(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
                let (w, h) = xy(lparam);
                let hdc = GetDC(hwnd);
                ctx.resize(hdc, w as u16 as i32, h as u16 as i32);
                ReleaseDC(hwnd, hdc);
                invalidate(hwnd);
                0
            }
            WM_GETMINMAXINFO => {
                // The designed minimum, but never more than the
                // screen: at high zoom the scaled minimum used to
                // exceed the monitor and the window could not fit.
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                let s = ctx.ui.scale;
                let (ww, wh) = work_area();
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
                SetWindowPos(hwnd, std::ptr::null_mut(), rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOZORDER | SWP_NOACTIVATE);
                0
            }
            WM_TIMER => {
                if wparam == TIMER_TICK {
                    // Repaint only when there is something new.
                    if ctx.snap().seq != ctx.painted_seq {
                        invalidate(hwnd);
                    }
                } else if wparam == TIMER_TIP {
                    KillTimer(hwnd, TIMER_TIP);
                    invalidate(hwnd);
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
                    let cur = match ctx.ui.hit(pt.x, pt.y).and_then(|i| ctx.ui.regions.get(i)) {
                        Some(r) => match r.act {
                            Act::SearchFocus | Act::RateEdit => IDC_IBEAM,
                            Act::None => IDC_ARROW,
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
                if ctx.ui.drag_scroll.is_some() {
                    drag_to(ctx, y);
                    invalidate(hwnd);
                    return 0;
                }
                // No hover or tooltips for controls buried under
                // a modal, the schedule editor or the detail
                // panel: only their own regions (painted last)
                // may light up.
                let covered = ctx.ui.modal() || ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some();
                let h = ctx
                    .ui
                    .hit(x, y)
                    .filter(|&i| !covered || (i >= ctx.ui.overlay_from && i < ctx.ui.overlay_to));
                if ctx.ui.set_hover(h) {
                    invalidate(hwnd);
                    SetTimer(hwnd, TIMER_TIP, (super::state::TIP_DELAY.as_millis() + 50) as u32, None);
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
                // Scrollbar first: thumb drag, track click jumps.
                if !ctx.ui.modal() && ctx.ui.sched_edit.is_none() && ctx.ui.detail.is_none() {
                    if let Some((track, thumb, total_h, list_h, slot)) = ctx.ui.scrollbar {
                        let grab = Rect::new(track.x - ctx.fonts.s(8), track.y, track.w + ctx.fonts.s(16), track.h);
                        if grab.contains(x, y) {
                            let grab_dy = if thumb.contains(x, y) { y - thumb.y } else { thumb.h / 2 };
                            ctx.ui.drag_scroll = Some((slot, grab_dy, track, total_h, list_h));
                            drag_to(ctx, y);
                            SetCapture(hwnd);
                            invalidate(hwnd);
                            return 0;
                        }
                    }
                }
                click(ctx, hwnd, x, y);
                0
            }
            WM_LBUTTONUP => {
                if ctx.ui.drag_scroll.take().is_some() {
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
                if let Some(i) = ctx.ui.hit(x, y) {
                    if let Some(act) = ctx.ui.regions[i].ctx.clone() {
                        dispatch(ctx, hwnd, act);
                        invalidate(hwnd);
                    }
                }
                0
            }
            WM_MOUSEWHEEL => {
                if ctx.ui.modal() || ctx.ui.detail.is_some() {
                    return 0;
                }
                let delta = ((wparam >> 16) & 0xffff) as i16 as i32;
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
                0
            }
            WM_KEYDOWN => {
                key_down(ctx, hwnd, wparam as u32);
                0
            }
            WM_SYSCOMMAND => {
                if (wparam & 0xfff0) == SC_MINIMIZE as usize {
                    let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                    if tray_on {
                        hide(ctx, hwnd);
                        return 0;
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                if tray_on && !ctx.app.stop.load(Ordering::Relaxed) {
                    hide(ctx, hwnd);
                } else {
                    DestroyWindow(hwnd);
                }
                0
            }
            tray::WM_TRAY => {
                match tray::on_message(lparam) {
                    tray::TrayEvent::Toggle => {
                        if IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                            hide(ctx, hwnd);
                        } else {
                            show(ctx, hwnd);
                        }
                    }
                    tray::TrayEvent::Menu => {
                        let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
                        match tray::menu(hwnd, tray_on) {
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

fn scroll_by(ctx: &mut Ctx, hwnd: HWND, dy: i32) {
    let ti = ctx.ui.tab_index();
    // Views clamp to their own maximum when they paint.
    ctx.ui.scroll[ti] = (ctx.ui.scroll[ti] + dy).max(0);
    invalidate(hwnd);
}

fn key_down(ctx: &mut Ctx, hwnd: HWND, vk: u32) {
    // A modal prompt handles its own keys through WM_CHAR.
    if ctx.ui.modal() {
        if vk == 0x1B {
            ctx.ui.prompt = None;
            invalidate(hwnd);
        }
        return;
    }
    // The schedule editor is a dialog: no tab switches, no
    // scrolling behind it. Esc closes it.
    if ctx.ui.sched_edit.is_some() {
        if vk == 0x1B {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            invalidate(hwnd);
        }
        return;
    }
    let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
    if ctrl {
        match vk {
            0x46 => {
                // Ctrl+F: focus the search, moving to Apps from a
                // view without one.
                if !ctx.ui.has_search() {
                    ctx.ui.set_tab(Tab::Apps);
                }
                commit_rate(ctx);
                ctx.ui.search_focus = true;
                invalidate(hwnd);
            }
            0xBB | 0x6B => apply_zoom(ctx, hwnd, ctx.ui.zoom + 0.1), // Ctrl+plus
            0xBD | 0x6D => apply_zoom(ctx, hwnd, ctx.ui.zoom - 0.1), // Ctrl+minus
            0x30 | 0x60 => apply_zoom(ctx, hwnd, 1.0),               // Ctrl+0
            0x09 => {
                // Ctrl+Tab cycles views (plain Tab moves focus).
                let tabs = [Tab::Apps, Tab::Conns, Tab::Latency, Tab::Boost, Tab::Usage, Tab::Diag];
                let cur = tabs.iter().position(|t| *t == ctx.ui.tab).unwrap_or(0);
                let back = unsafe { GetKeyState(0x10) } < 0;
                let next = if back { (cur + tabs.len() - 1) % tabs.len() } else { (cur + 1) % tabs.len() };
                ctx.ui.set_tab(tabs[next]);
                invalidate(hwnd);
            }
            0x31..=0x36 => {
                // Ctrl+1..6 jump to a view.
                let tabs = [Tab::Apps, Tab::Conns, Tab::Latency, Tab::Boost, Tab::Usage, Tab::Diag];
                ctx.ui.set_tab(tabs[(vk - 0x31) as usize]);
                invalidate(hwnd);
            }
            _ => {}
        }
        return;
    }
    if ctx.ui.search_focus || ctx.ui.rate_edit.is_some() {
        return; // the editor takes its keys through WM_CHAR
    }
    // Esc closes the detail panel or the schedule editor first.
    if vk == 0x1B {
        if ctx.ui.sched_edit.is_some() {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
            invalidate(hwnd);
            return;
        }
        if ctx.ui.detail.is_some() {
            ctx.ui.detail = None;
            invalidate(hwnd);
            return;
        }
    }
    let ti = ctx.ui.tab_index();
    let rh = if ti == 1 { layout::conn_row_height(ctx.ui.scale) } else { layout::row_height(ctx.ui.scale) };
    let page = (ctx.h - layout::row_height(ctx.ui.scale) * 4).max(rh);
    match vk {
        0x09 => {
            // Tab / Shift+Tab move keyboard focus through the
            // controls on screen (standard Windows behavior;
            // Ctrl+Tab cycles views). Only real actions focus.
            let back = unsafe { GetKeyState(0x10) } < 0;
            ctx.ui.eat_char = true;
            // With an overlay up, only its controls focus; the
            // buried list is not reachable by keyboard either.
            let from = if ctx.ui.detail.is_some() { ctx.ui.overlay_from } else { 0 };
            let mut seen: Vec<Act> = Vec::new();
            let focusable: Vec<usize> = ctx
                .ui
                .regions
                .iter()
                .enumerate()
                .filter(|(i, r)| *i >= from && (from == 0 || *i < ctx.ui.overlay_to) && r.act != Act::None && r.rect.w > 0 && r.rect.h > 0)
                .filter(|(_, r)| {
                    // One Tab stop per control: row and name
                    // regions share an act.
                    if seen.contains(&r.act) {
                        false
                    } else {
                        seen.push(r.act.clone());
                        true
                    }
                })
                .map(|(i, _)| i)
                .collect();
            if !focusable.is_empty() {
                let cur = ctx.ui.focus.and_then(|f| focusable.iter().position(|&i| i == f));
                let next = match cur {
                    Some(c) if back => focusable[(c + focusable.len() - 1) % focusable.len()],
                    Some(c) => focusable[(c + 1) % focusable.len()],
                    None if back => *focusable.last().unwrap(),
                    None => focusable[0],
                };
                ctx.ui.focus = Some(next);
                ctx.ui.focus_act = Some(ctx.ui.regions[next].act.clone());
                invalidate(hwnd);
            }
        }
        0x0D | 0x20 => {
            // Enter / Space activates the focused control,
            // resolved by identity against the current regions
            // (rows reorder; a bare index could act on the
            // wrong app).
            ctx.ui.eat_char = true;
            let act = ctx.ui.focus_act.clone().filter(|a| {
                *a != Act::None
                    && ctx.ui.regions.iter().enumerate().any(|(i, r)| {
                        r.act == *a && (ctx.ui.detail.is_none() || (i >= ctx.ui.overlay_from && i < ctx.ui.overlay_to))
                    })
            });
            if let Some(act) = act {
                dispatch(ctx, hwnd, act);
                invalidate(hwnd);
            }
        }
        0x26 => scroll_by(ctx, hwnd, -rh),   // Up
        0x28 => scroll_by(ctx, hwnd, rh),    // Down
        0x21 => scroll_by(ctx, hwnd, -page), // Page Up
        0x22 => scroll_by(ctx, hwnd, page),  // Page Down
        0x24 => {
            ctx.ui.scroll[ti] = 0; // Home
            invalidate(hwnd);
        }
        0x23 => scroll_by(ctx, hwnd, i32::MAX / 4), // End
        0x1B => {
            // Esc clears the search, then the app filter.
            if !ctx.ui.search().is_empty() {
                ctx.ui.search_mut().clear();
            } else if ctx.ui.tab == Tab::Conns {
                ctx.ui.conn_filter = None;
            }
            invalidate(hwnd);
        }
        _ => {}
    }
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
                let (ww, wh) = work_area();
                let nw = (((rc.right - rc.left) as f32 * ratio) as i32).clamp(320, ww);
                let nh = (((rc.bottom - rc.top) as f32 * ratio) as i32).clamp(240, wh);
                SetWindowPos(hwnd, std::ptr::null_mut(), rc.left, rc.top, nw, nh, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }
    invalidate(hwnd);
}

fn hide(ctx: &mut Ctx, hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
        KillTimer(hwnd, TIMER_TICK);
    }
    ctx.ui.mouse = None;
    ctx.ui.hover = None;
    ctx.ui.drag_scroll = None;
    ctx.app.visible.store(false, Ordering::Relaxed);
}

fn show(ctx: &mut Ctx, hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
        SetTimer(hwnd, TIMER_TICK, 500, None);
    }
    ctx.app.visible.store(true, Ordering::Relaxed);
    invalidate(hwnd);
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
            chrome::header(&p, &mut ctx.ui, &snap, f.header);
            if has_toolbar {
                chrome::toolbar(&p, &mut ctx.ui, &snap, f.toolbar);
            }
            // One banner at a time, above the body. The most
            // consequential truth wins: a filter engine that is
            // not enforcing saved blocks comes before anything.
            let notice = crate::sys::lock(&ctx.app.notice).clone();
            let banner_msg: Option<(String, windows_sys::Win32::Foundation::COLORREF)> = if let Some(e) = &snap.traffic_error {
                Some((e.clone(), theme::BAD))
            } else if let Some(e) = &snap.filter_error {
                Some((e.clone(), theme::BAD))
            } else if !snap.folder_writable {
                Some(("Airo's folder is read-only, so settings will not be saved. Move Airo.exe to a folder you can write to.".into(), theme::WARN))
            } else if let EngineState::Unavailable(e) = &snap.engine {
                Some((format!("{e} Block, Kill and monitoring still work."), theme::WARN))
            } else if let Some(n) = &notice {
                Some((n.clone(), theme::ACCENT_SOFT))
            } else if snap.lost_events {
                Some(("Some traffic events were dropped under heavy load, so speeds may read a little low.".into(), theme::WARN))
            } else {
                None
            };
            let mut body = f.body;
            if let Some((msg, color)) = banner_msg {
                let dismissible = notice.is_some() && snap.traffic_error.is_none() && snap.filter_error.is_none() && snap.folder_writable && !matches!(snap.engine, EngineState::Unavailable(_));
                let right_pad = if dismissible { ctx.fonts.s(36) } else { 0 };
                let bh = chrome::banner_height(&p, &ctx.ui, body.w, &msg, right_pad);
                chrome::banner(&p, &ctx.ui, Rect::new(body.x, body.y, body.w, bh), &msg, color, right_pad);
                if dismissible {
                    // The notice has a dismiss button.
                    let xr = Rect::new(body.right() - ctx.fonts.s(48), body.y + ctx.fonts.s(6) + (bh - ctx.fonts.s(12) - ctx.fonts.s(24)) / 2, ctx.fonts.s(24), ctx.fonts.s(24));
                    let xi = ctx.ui.next();
                    p.text_center(xr, "\u{2715}", p.fonts.small, if ctx.ui.hovered(xi) { theme::TEXT } else { theme::MUTED });
                    ctx.ui.push(xr, Act::NoticeDismiss);
                    ctx.ui.tip("Dismiss");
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
            ctx.ui.overlay_from = ctx.ui.regions.len();
            // The app detail panel sits over the list it came from.
            if let Some(path) = ctx.ui.detail.clone() {
                if let Some(row) = snap.apps.iter().find(|a| a.path == path) {
                    views::detail::draw(&p, &mut ctx.ui, &snap, body, row);
                } else {
                    ctx.ui.detail = None;
                }
            }
            // The schedule editor, when open.
            if let (Some(path), Some(draft)) = (ctx.ui.sched_edit.clone(), ctx.ui.sched_draft.clone()) {
                let has_existing = crate::sys::lock(&ctx.app.state).schedules.iter().any(|s| s.path == path);
                views::sched::draw(&p, &mut ctx.ui, body, &path, &draft, has_existing);
            }
            // A modal prompt is the only thing that takes clicks.
            if let Some(prompt) = ctx.ui.prompt.clone() {
                views::prompt::draw(&p, &mut ctx.ui, body, &prompt);
            }
            ctx.ui.overlay_to = ctx.ui.regions.len();
            chrome::status(&p, &mut ctx.ui, &snap, f.status);
            // Keyboard focus ring on the exact control,
            // re-anchored by identity each paint: rows reorder
            // under a bare index.
            if let Some(act) = ctx.ui.focus_act.clone() {
                let covered = ctx.ui.modal() || ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some();
                let found = ctx.ui.regions.iter().enumerate().find(|(i, r)| {
                    r.act == act && r.rect.w > 0 && (!covered || (*i >= ctx.ui.overlay_from && *i < ctx.ui.overlay_to))
                });
                match found {
                    Some((i, r)) => {
                        ctx.ui.focus = Some(i);
                        let r = r.rect;
                        p.outline(Rect::new(r.x - 2, r.y - 2, r.w + 4, r.h + 4), ctx.fonts.s(8), theme::ACCENT);
                    }
                    None => {
                        ctx.ui.focus = None;
                        if !covered {
                            ctx.ui.focus_act = None;
                        }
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
    // the hover so it always names what is under the pointer.
    let covered = ctx.ui.modal() || ctx.ui.sched_edit.is_some() || ctx.ui.detail.is_some();
    let h = ctx
        .ui
        .mouse
        .and_then(|(x, y)| ctx.ui.hit(x, y))
        .filter(|&i| !covered || (i >= ctx.ui.overlay_from && i < ctx.ui.overlay_to));
    if ctx.ui.set_hover(h) {
        invalidate(hwnd);
    }
}

/// The diagnostics report, built from what is true right now.
fn build_report(app: &Arc<App>, snap: &Snapshot) -> Report {
    let st = crate::sys::lock(&app.state);
    let (weekday, minute) = crate::core::sched::local_parts(unix_now(), *crate::sys::lock(&app.tz_offset_min));
    let active = st.schedules.iter().filter(|s| s.active(weekday, minute)).count();
    let engine = match &snap.engine {
        EngineState::Running => "running".to_string(),
        EngineState::Idle => "idle".to_string(),
        EngineState::Unavailable(e) => format!("unavailable: {e}"),
    };
    let tweaks_on: Vec<String> = snap.tweaks.iter().filter(|t| t.phase == TweakPhase::On).map(|t| t.id.label().to_string()).collect();
    let tweaks_failed: Vec<String> = snap.tweaks.iter().filter(|t| t.phase == TweakPhase::Failed).map(|t| format!("{} ({})", t.id.label(), t.detail)).collect();
    let mut notes = Vec::new();
    if let Some(e) = &snap.traffic_error {
        notes.push(e.clone());
    }
    if let Some(e) = &snap.filter_error {
        notes.push(e.clone());
    }
    if let Some(e) = &crate::sys::lock(&app.notice).clone() {
        notes.push(e.clone());
    }
    Report {
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: os_label(),
        elevated: crate::sys::proc::is_elevated(),
        engine,
        traffic: if snap.traffic_error.is_some() { "off".into() } else { "running".into() },
        names: "running".into(),
        folder_writable: snap.folder_writable,
        rules_boost: st.modes.values().filter(|m| **m == Mode::Boost).count(),
        rules_limit: st.modes.values().filter(|m| **m == Mode::Limit).count(),
        rules_block: st.blocked.len(),
        focus: snap.focus,
        guard: snap.latency.guard_on,
        limit_kb: snap.limit_kb,
        autoboost: snap.autoboost,
        budget_mb: snap.budget_mb,
        profiles: st.profiles.len(),
        schedules: st.schedules.len(),
        schedule_active: active,
        apps_listed: snap.apps.len(),
        conns_listed: snap.conns.len(),
        latency_alive: snap.latency.probe_alive,
        latency_ms: snap.latency.now_ms,
        tweaks_on,
        tweaks_failed,
        drift: snap.drift.clone(),
        thread_restarts: app.thread_restarts.load(Ordering::Relaxed),
        notes,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn os_label() -> String {
    // GetVersionEx is shimmed; RtlGetVersion is the honest one.
    let mut v: windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    v.dwOSVersionInfoSize = std::mem::size_of::<windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW>() as u32;
    let ok = unsafe {
        let ntdll = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            false
        } else {
            let f = windows_sys::Win32::System::LibraryLoader::GetProcAddress(ntdll, c"RtlGetVersion".as_ptr() as *const u8);
            match f {
                Some(f) => {
                    let f: unsafe extern "system" fn(*mut windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW) -> i32 =
                        std::mem::transmute(f);
                    f(&mut v) == 0
                }
                None => false,
            }
        }
    };
    if ok {
        format!("Windows {}.{} build {}", v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber)
    } else {
        "Windows".to_string()
    }
}

/// Scrollbar drag: thumb top follows the pointer minus the
/// grab offset, mapped onto the scroll range.
fn drag_to(ctx: &mut Ctx, y: i32) {
    if let Some((slot, grab_dy, track, total_h, list_h)) = ctx.ui.drag_scroll {
        let thumb_h = ctx.ui.scrollbar.map(|(_, t, _, _, _)| t.h).unwrap_or(28);
        let travel = (track.h - thumb_h).max(1);
        let max_s = (total_h - list_h).max(0);
        let frac = ((y - grab_dy - track.y) as f32 / travel as f32).clamp(0.0, 1.0);
        ctx.ui.scroll[slot] = (frac * max_s as f32) as i32;
    }
}

fn click(ctx: &mut Ctx, hwnd: HWND, x: i32, y: i32) {
    // A click dismisses the tooltip until the pointer rests again.
    ctx.ui.hover_since = std::time::Instant::now();
    let hit = ctx.ui.hit(x, y);
    let act = hit.map(|i| ctx.ui.regions[i].act.clone()).unwrap_or(Act::None);
    // A modal prompt is the only thing that takes clicks.
    if ctx.ui.modal() {
        if matches!(act, Act::ConfirmAccept | Act::ConfirmCancel) {
            dispatch(ctx, hwnd, act);
            invalidate(hwnd);
        }
        return;
    }
    // The schedule editor is a dialog: only its own controls
    // answer, and a click outside it closes it.
    if ctx.ui.sched_edit.is_some() {
        let editor_act = matches!(
            act,
            Act::ConfirmAccept
                | Act::ConfirmCancel
                | Act::SchedMode(_)
                | Act::SchedDay(_)
                | Act::SchedTime(_)
                | Act::ScheduleClear(_)
        );
        let in_panel = hit.map(|i| i >= ctx.ui.overlay_from && i < ctx.ui.overlay_to).unwrap_or(false);
        if editor_act {
            dispatch(ctx, hwnd, act);
        } else if !in_panel {
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
        }
        invalidate(hwnd);
        return;
    }
    if ctx.ui.detail.is_some() {
        // Only the panel's own controls answer. Its interior
        // swallows the click; anything outside closes it —
        // buried list buttons never dispatch under the panel.
        let in_panel = hit.map(|i| i >= ctx.ui.overlay_from && i < ctx.ui.overlay_to).unwrap_or(false);
        if in_panel && !matches!(act, Act::None) {
            dispatch(ctx, hwnd, act);
        } else if !in_panel {
            ctx.ui.detail = None;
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
    dispatch(ctx, hwnd, act);
    invalidate(hwnd);
}

fn dispatch(ctx: &mut Ctx, hwnd: HWND, act: Act) {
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
        Act::AppMenu(path) => app_menu(ctx, hwnd, &path, &snap),
        Act::ConnMenu(i) => conn_menu(ctx, hwnd, i),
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
                // Prefilled with the current rate: opening blank
                // read as "the value was cleared".
                ctx.ui.rate_edit = Some(snap.limit_kb.to_string());
            }
            ctx.ui.search_focus = false;
        }
        Act::RatePresets => {
            ctx.ui.rate_edit = None;
            if let Some(v) = presets_menu(hwnd, snap.limit_kb) {
                ctx.app.send(Cmd::LimitRate(v));
            }
        }
        Act::SearchFocus => {
            ctx.ui.search_focus = true;
        }
        Act::SearchClear => {
            ctx.ui.search_mut().clear();
            ctx.ui.search_focus = true;
        }
        Act::Sort(k) => {
            if ctx.ui.sort == k {
                ctx.ui.sort_desc = !ctx.ui.sort_desc;
            } else {
                ctx.ui.sort = k;
                // Names read A to Z first; numbers biggest first.
                ctx.ui.sort_desc = k != crate::core::settings::SortKey::Name;
            }
            ctx.ui.frozen = None;
            ctx.ui.scroll[0] = 0;
        }
        Act::ConnFilter(path) => {
            ctx.ui.conn_filter = Some(path);
            ctx.ui.scroll[1] = 0;
            ctx.ui.set_tab(Tab::Conns);
        }
        Act::ConnFilterClear => {
            ctx.ui.conn_filter = None;
            ctx.ui.scroll[1] = 0;
        }
        Act::Tweak(id) => {
            let phase = snap.tweaks.iter().find(|r| r.id == id).map(|r| r.phase).unwrap_or(TweakPhase::Off);
            if phase != TweakPhase::Working {
                ctx.app.send(Cmd::Tweak(id, phase != TweakPhase::On));
            }
        }
        Act::AppMenuMain => main_menu(ctx, hwnd),
        Act::Telegram => open_url("https://t.me/iK4w4"),
        Act::Github => open_url("https://github.com/iK4w4/Airo"),
        Act::AppDetail(path) => {
            ctx.ui.detail = Some(path);
        }
        Act::AppDetailClose => {
            ctx.ui.detail = None;
        }
        Act::ProfileMenu => profile_menu(ctx, hwnd, &snap),
        Act::ProfileSave => {
            ctx.ui.prompt = Some(Prompt::Text {
                title: "Save profile".into(),
                hint: "A name for this set of rules. Saving replaces a profile with the same name.".into(),
                value: String::new(),
                act: TextAct::SaveProfile,
                error: None,
            });
        }
        Act::ProfileDelete(name) => {
            ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
                format!("Delete the profile \u{201c}{name}\u{201d}? The rules it holds are lost; the rules in force right now are not touched."),
                ConfirmAction::DeleteProfile(name),
            )));
        }
        Act::ScheduleEdit(path) => {
            let st = crate::sys::lock(&ctx.app.state);
            ctx.ui.sched_draft = Some(views::sched::draft_for(&st.schedules, &path));
            ctx.ui.sched_edit = Some(path);
        }
        Act::ScheduleClear(path) => {
            ctx.app.send(Cmd::ClearSchedule(path));
            ctx.ui.sched_edit = None;
            ctx.ui.sched_draft = None;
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
            ctx.ui.prompt = Some(Prompt::Text {
                title: if start { "Start time".into() } else { "End time".into() },
                hint: "24-hour time, HH:MM. A window that ends before it starts runs past midnight.".into(),
                value: views::sched::min_label(cur),
                act: if start { TextAct::ScheduleStart } else { TextAct::ScheduleEnd },
                error: None,
            });
        }


        Act::BudgetEdit => {
            ctx.ui.prompt = Some(Prompt::Text {
                title: "Monthly download budget".into(),
                hint: "In MB. 0 turns the budget bar off.".into(),
                value: snap.budget_mb.to_string(),
                act: TextAct::Budget,
                error: None,
            });
        }
        Act::AppLimitEdit(path) => {
            let cur = crate::sys::lock(&ctx.app.state).limits.get(&path).copied().unwrap_or(0);
            ctx.ui.prompt = Some(Prompt::Text {
                title: "This app's Limit rate".into(),
                hint: "In KB/s, each way. 0 uses the shared toolbar rate.".into(),
                value: cur.to_string(),
                act: TextAct::AppLimit(path),
                error: None,
            });
        }
        Act::ExportUsage => {
            ctx.app.send(Cmd::ExportUsage);
        }
        Act::DiagCopy => {
            let report = build_report(&ctx.app, &snap);
            copy_text(&report.to_text());
            *crate::sys::lock(&ctx.app.notice) = Some("Diagnostics copied to the clipboard.".into());
        }
        Act::DiagSave => {
            let report = build_report(&ctx.app, &snap);
            match ctx.app.store.write("airo-diagnostics.txt", &report.to_text()) {
                Ok(()) => {
                    let p = ctx.app.store.path("airo-diagnostics.txt");
                    *crate::sys::lock(&ctx.app.notice) = Some(format!("Diagnostics saved to {}", p.display()));
                }
                Err(e) => {
                    *crate::sys::lock(&ctx.app.notice) = Some(format!("Diagnostics save failed: {e}"));
                }
            }
        }
        Act::NoticeDismiss => {
            *crate::sys::lock(&ctx.app.notice) = None;
        }
        Act::ConfirmAccept => {
            let Some(prompt) = ctx.ui.prompt.clone() else {
                // Not a prompt: this is the schedule editor's Save.
                if let (Some(path), Some(draft)) = (ctx.ui.sched_edit.clone(), ctx.ui.sched_draft.clone()) {
                    // Never save a schedule that cannot run or
                    // that config reload would reject.
                    if draft.days == 0 || draft.start_min == draft.end_min {
                        return;
                    }
                    ctx.app.send(Cmd::SetSchedule(draft));
                    ctx.ui.sched_edit = None;
                    ctx.ui.sched_draft = None;
                    let _ = path;
                }
                return;
            };
            match prompt {
                Prompt::Confirm(c) => {
                    if c.armed() {
                        match c.action {
                            ConfirmAction::RemoveAll => ctx.app.send(Cmd::RemoveAll),
                            ConfirmAction::Kill(path) => ctx.app.send(Cmd::Kill(path)),
                            ConfirmAction::DeleteProfile(name) => ctx.app.send(Cmd::DeleteProfile(name)),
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
                            } else {
                                ctx.app.send(Cmd::SaveProfile(value.trim().to_string()));
                                ctx.ui.prompt = None;
                            }
                        }
                        TextAct::Budget => match value.trim().parse::<u32>() {
                            Ok(v) => {
                                ctx.app.send(Cmd::BudgetMb(v));
                                ctx.ui.prompt = None;
                            }
                            Err(_) => fail(ctx, "Numbers only, in MB. 0 turns the budget off."),
                        },
                        TextAct::AppLimit(path) => match value.trim().parse::<u32>() {
                            Ok(v) => {
                                ctx.app.send(Cmd::AppLimit(path, v));
                                ctx.ui.prompt = None;
                            }
                            Err(_) => fail(ctx, "Numbers only, in KB/s. 0 uses the shared rate."),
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
        }
        Act::ConfirmCancel => {
            if ctx.ui.prompt.is_some() {
                // A prompt over the schedule editor (a time field)
                // cancels the prompt only, not the editor.
                ctx.ui.prompt = None;
            } else {
                ctx.ui.sched_edit = None;
                ctx.ui.sched_draft = None;
            }
        }
        Act::None => {}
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
        if matches!(ch, 9 | 13 | 32) {
            return;
        }
    }
    let c = char::from_u32(ch);
    let mut changed = true;
    // A modal prompt owns the keyboard.
    if let Some(prompt) = &mut ctx.ui.prompt {
        match prompt {
            Prompt::Confirm(cf) => match ch {
                13 => {
                    if cf.armed() {
                        dispatch(ctx, hwnd, Act::ConfirmAccept);
                    }
                }
                27 => {
                    ctx.ui.prompt = None;
                }
                8 => cf.pop(),
                _ => {
                    if let Some(ch) = c {
                        cf.push(ch);
                    }
                }
            },
            Prompt::Text { value, .. } => match ch {
                13 => dispatch(ctx, hwnd, Act::ConfirmAccept),
                27 => ctx.ui.prompt = None,
                8 => {
                    value.pop();
                }
                _ => {
                    if let Some(ch) = c {
                        if !ch.is_control() && value.chars().count() < 48 {
                            value.push(ch);
                        }
                    }
                }
            },
        }
        invalidate(hwnd);
        return;
    }
    if ctx.ui.sched_edit.is_some() {
        return;
    }
    if ctx.ui.rate_edit.is_some() {
        match ch {
            13 | 9 => commit_rate(ctx),
            27 => ctx.ui.rate_edit = None,
            8 => {
                if let Some(t) = &mut ctx.ui.rate_edit {
                    t.pop();
                }
            }
            _ => match (c, &mut ctx.ui.rate_edit) {
                (Some(d), Some(t)) if d.is_ascii_digit() && t.len() < 6 => t.push(d),
                _ => changed = false,
            },
        }
    } else if ctx.ui.search_focus {
        match ch {
            27 => {
                if ctx.ui.search().is_empty() {
                    ctx.ui.search_focus = false;
                } else {
                    ctx.ui.search_mut().clear();
                }
            }
            8 => {
                ctx.ui.search_mut().pop();
            }
            13 | 9 => ctx.ui.search_focus = false,
            _ => match c {
                Some(ch) if !ch.is_control() && ctx.ui.search().chars().count() < 64 => {
                    ctx.ui.search_mut().push(ch);
                    let ti = ctx.ui.tab_index();
                    ctx.ui.scroll[ti] = 0;
                }
                _ => changed = false,
            },
        }
    } else {
        // Type to search: a printable key on a view with a search
        // box starts searching right away.
        match c {
            Some(ch) if ctx.ui.has_search() && !ch.is_control() && !ch.is_whitespace() => {
                ctx.ui.search_focus = true;
                ctx.ui.search_mut().clear();
                ctx.ui.search_mut().push(ch);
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

/// Popup menu at the cursor; returns the chosen item id (1-based)
/// or 0. `items` are (label, checked, enabled); None = separator.
fn popup(hwnd: HWND, items: &[Option<(&str, bool, bool)>]) -> usize {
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
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
        DestroyMenu(m);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        cmd.max(0) as usize
    }
}

fn presets_menu(hwnd: HWND, current: u32) -> Option<u32> {
    let labels: Vec<String> = RATE_PRESETS
        .iter()
        .map(|&v| {
            let (n, u) = crate::core::fmt::rate(v as f64 * 1000.0);
            format!("{v} KB/s   ({n} {u})")
        })
        .collect();
    let items: Vec<Option<(&str, bool, bool)>> =
        RATE_PRESETS.iter().zip(&labels).map(|(&v, l)| Some((l.as_str(), v == current, true))).collect();
    let pick = popup(hwnd, &items);
    if pick >= 1 { RATE_PRESETS.get(pick - 1).copied() } else { None }
}

fn app_menu(ctx: &mut Ctx, hwnd: HWND, path: &str, snap: &Snapshot) {
    let engine_ok = chrome::engine_ok(snap);
    let row = snap.apps.iter().find(|a| a.path == path);
    let name = row.map(|a| a.name.clone()).unwrap_or_else(|| path.rsplit('\\').next().unwrap_or(path).to_string());
    let mode = crate::sys::lock(&ctx.app.state).modes.get(path).copied();
    let blocked = crate::sys::lock(&ctx.app.state).blocked.contains_key(path);
    let running = row.map(|a| a.running).unwrap_or(false);
    let file = path.contains('\\');
    let has_sched = crate::sys::lock(&ctx.app.state).schedules.iter().any(|s| s.path == path);
    let items = [
        Some(("Details", false, file)),
        None,
        Some(("Boost", mode == Some(Mode::Boost), engine_ok && file)),
        Some(("Limit", mode == Some(Mode::Limit), engine_ok && file)),
        Some(("Block", blocked, file)),
        Some(("Schedule\u{2026}", has_sched, file)),
        Some(("Limit rate\u{2026}", crate::sys::lock(&ctx.app.state).limits.contains_key(path), engine_ok && file)),
        None,
        Some(("Show connections", false, true)),
        Some(("Open file location", false, file)),
        Some(("Copy path", false, file)),
        None,
        Some(("End process\u{2026}", false, running && file)),
    ];
    match popup(hwnd, &items) {
        1 => dispatch(ctx, hwnd, Act::AppDetail(path.into())),
        3 => dispatch(ctx, hwnd, Act::Mode(path.into(), Mode::Boost)),
        4 => dispatch(ctx, hwnd, Act::Mode(path.into(), Mode::Limit)),
        5 => dispatch(ctx, hwnd, Act::Block(path.into())),
        6 => dispatch(ctx, hwnd, Act::ScheduleEdit(path.into())),
        7 => dispatch(ctx, hwnd, Act::AppLimitEdit(path.into())),
        9 => dispatch(ctx, hwnd, Act::ConnFilter(path.into())),
        10 => reveal(path),
        11 => copy_text(path),
        13 => {
            ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
                format!("End every {name} process? Anything unsaved in {name} will be lost. Its child processes end too."),
                ConfirmAction::Kill(path.into()),
            )));
        }
        _ => {}
    }
}

fn conn_menu(ctx: &mut Ctx, hwnd: HWND, i: usize) {
    let Some((path, ip, name, port)) = ctx.ui.conn_rows.get(i).cloned() else {
        return;
    };
    let addr = if ip.contains(':') { format!("[{ip}]:{port}") } else { format!("{ip}:{port}") };
    let items = [
        Some(("Copy address", false, true)),
        Some(("Copy host name", false, name.is_some())),
        None,
        Some(("Show only this app", false, ctx.ui.conn_filter.is_none())),
    ];
    match popup(hwnd, &items) {
        1 => copy_text(&addr),
        2 => {
            if let Some(n) = name {
                copy_text(&n);
            }
        }
        4 => dispatch(ctx, hwnd, Act::ConnFilter(path)),
        _ => {}
    }
}

/// Quit for real. Posted, not done inline: destroying the window
/// frees this Ctx, and the handler that called us still holds it.
fn quit(ctx: &mut Ctx, hwnd: HWND) {
    ctx.app.stop.store(true, Ordering::Relaxed);
    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
}

fn main_menu(ctx: &mut Ctx, hwnd: HWND) {
    let snap = ctx.snap();
    let tray_on = crate::sys::lock(&ctx.app.state).settings.tray;
    let zoom = format!("Reset zoom ({}%)", (ctx.ui.zoom * 100.0).round() as i32);
    let budget = format!("Monthly budget ({} MB)\u{2026}", if snap.budget_mb == 0 { "off".to_string() } else { snap.budget_mb.to_string() });
    let items = [
        Some(("Keep running in the tray when closed", tray_on, true)),
        Some(("Boost a foreground game automatically", snap.autoboost, true)),
        Some((budget.as_str(), false, true)),
        Some((zoom.as_str(), false, (ctx.ui.zoom - 1.0).abs() > 0.001)),
        Some(("Open Airo's folder", false, true)),
        None,
        Some(("Save current rules as profile\u{2026}", false, true)),
        None,
        Some(("Remove all rules\u{2026}", false, true)),
        None,
        Some(("Quit Airo", false, true)),
    ];
    match popup(hwnd, &items) {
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
        7 => dispatch(ctx, hwnd, Act::ProfileSave),
        9 => remove_all(ctx, hwnd),
        11 => quit(ctx, hwnd),
        _ => {}
    }
}

/// The profile menu: apply one, save the current rules as one,
/// or delete one (type-to-confirm).
fn profile_menu(ctx: &mut Ctx, hwnd: HWND, snap: &Snapshot) {
    let mut items: Vec<Option<(String, bool, bool)>> = Vec::new();
    for p in &snap.profiles {
        items.push(Some((p.clone(), *p == snap.active_profile, true)));
    }
    if !items.is_empty() {
        items.push(None);
    }
    items.push(Some(("Save current rules as profile\u{2026}".into(), false, true)));
    if !snap.profiles.is_empty() {
        items.push(Some(("Delete a profile\u{2026}".into(), false, true)));
    }
    let refs: Vec<Option<(&str, bool, bool)>> = items.iter().map(|o| o.as_ref().map(|(l, c, e)| (l.as_str(), *c, *e))).collect();
    let pick = popup(hwnd, &refs);
    if pick == 0 {
        return;
    }
    let n = snap.profiles.len();
    // popup() numbers every item including the separator, so
    // Save sits after profiles + separator (or first, when
    // there are no profiles and no separator).
    let save_id = n + if n > 0 { 2 } else { 1 };
    if pick <= n {
        ctx.app.send(Cmd::ApplyProfile(snap.profiles[pick - 1].clone()));
    } else if pick == save_id {
        dispatch(ctx, hwnd, Act::ProfileSave);
    } else if pick == save_id + 1 {
        // Pick which one to delete, then confirm by typing.
        let refs: Vec<Option<(&str, bool, bool)>> = snap.profiles.iter().map(|p| Some((p.as_str(), false, true))).collect();
        let which = popup(hwnd, &refs);
        if which >= 1 && which <= n {
            dispatch(ctx, hwnd, Act::ProfileDelete(snap.profiles[which - 1].clone()));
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
    ctx.ui.prompt = Some(Prompt::Confirm(Confirm::new(
        "Remove every Boost, Limit and Block rule, every schedule, and turn Focus off?",
        ConfirmAction::RemoveAll,
    )));
}

fn copy_text(text: &str) {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return;
        }
        EmptyClipboard();
        let w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = w.len() * 2;
        let h = GlobalAlloc(0x0002, bytes); // GMEM_MOVEABLE
        if !h.is_null() {
            let p = GlobalLock(h);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr() as *const u8, p as *mut u8, bytes);
                GlobalUnlock(h);
                // On success the clipboard owns the memory; on
                // failure it is still ours to free.
                if SetClipboardData(13, h).is_null() {
                    GlobalFree(h);
                }
            } else {
                GlobalFree(h);
            }
        }
        CloseClipboard();
    }
}

/// Open Explorer with the file selected.
fn reveal(path: &str) {
    let args = format!("/select,\"{path}\"");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            wide("explorer.exe").as_ptr(),
            wide(&args).as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), wide("open").as_ptr(), wide(url).as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}
