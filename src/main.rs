//! Airo — per-app internet priority for Windows.
//! Entry point: single instance, elevation, threads, window.

#![cfg_attr(windows, windows_subsystem = "windows")]
// On other hosts only the pure core is built (for its tests),
// so most of it has no caller there.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod app;
mod core;
mod model;
#[cfg(windows)]
mod sample;
#[cfg(windows)]
mod sys;
#[cfg(windows)]
mod ui;

/// Last-resort crash diary: any panic, on any thread, is
/// written to airo-crash.log beside the exe before the
/// process goes down, so a crash explains itself.
#[cfg(windows)]
fn install_crash_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let thread = std::thread::current();
        let text = format!(
            "panic in thread '{}': {msg} at {loc}\n{}\n",
            thread.name().unwrap_or("?"),
            std::backtrace::Backtrace::force_capture()
        );
        // One writer at a time: two threads faulting together
        // interleaved their backtraces line by line, and the
        // rotation below must not race an append. A poisoned
        // lock still writes — the diary outranks the lock.
        static CRASH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = CRASH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut exe) = std::env::current_exe() {
            exe.set_file_name("airo-crash.log");
            let current = std::fs::symlink_metadata(&exe)
                .map(|m| m.len())
                .unwrap_or(0);
            if crate::core::config::crash_log_step(current, text.len())
                == crate::core::config::CrashLogStep::RotateThenAppend
            {
                // Stepped-over names and a truncate last
                // resort: a directory planted at
                // airo-crash.log.1 must not block rotation
                // and let the diary grow without bound.
                let mut older = exe.clone();
                older.set_file_name("airo-crash.log.1");
                crate::sys::persist::rotate_log(&exe, &older);
            }
            // Same link rule as every other portable write: a
            // symlink at the diary's name must not redirect
            // the backtrace into a file only Airo can reach.
            let _ = crate::sys::persist::append_plain(&exe, text.as_bytes());
        }
    }));
}

#[cfg(windows)]
fn main() {
    use std::sync::atomic::Ordering;

    install_crash_hook();

    // Per-monitor DPI awareness. The manifest already asks for
    // it; this covers builds made without the resource step, so
    // the window is never bitmap-stretched and blurry.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    // The shell image list (crisp 48x48 app icons) needs COM
    // on this thread. Already-initialized is fine too.
    unsafe {
        windows_sys::Win32::System::Com::CoInitializeEx(
            std::ptr::null(),
            windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
        );
    }

    // The manifest asks for admin; if something stripped it,
    // relaunch elevated once. This comes before the single-
    // instance lock: taking the lock first meant the elevated
    // child could find it still held by this exiting parent,
    // decide another Airo was running, and quit — nothing ran.
    if !sys::proc::is_elevated() {
        if !sys::single::signal_existing() {
            relaunch_elevated();
        }
        return;
    }

    // One Airo at a time; a second launch shows the first.
    // A squatted single-instance name fails loudly: exiting
    // silently is exactly what the squatter wants.
    let instance = match sys::single::acquire() {
        Ok(i) => i,
        Err(sys::single::AcquireError::AlreadyRunning) => return,
        Err(sys::single::AcquireError::Blocked(msg)) => {
            let text = sys::wide(&msg);
            let caption = sys::wide("Airo");
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    caption.as_ptr(),
                    windows_sys::Win32::UI::WindowsAndMessaging::MB_OK
                        | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
                );
            }
            return;
        }
    };

    let app = app::App::new();
    app.store
        .log_line(concat!("Airo ", env!("CARGO_PKG_VERSION"), " starting"));

    // GDI+ starts once for the whole process; the footer glyphs
    // use it on every paint, and starting/stopping it per paint
    // is both slow and fragile.
    let gdiplus_token = {
        use windows_sys::Win32::Graphics::GdiPlus::*;
        let mut token: usize = 0;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        unsafe {
            GdiplusStartup(&mut token, &input, std::ptr::null_mut());
        }
        token
    };

    // Classify local addresses before the first traffic event,
    // so early events are not all counted as tunnel traffic.
    if let Some(adapters) = sys::tables::adapters_checked() {
        app.traffic.set_class(sys::tables::ip_class(&adapters));
    }

    // Traffic + names.
    if let Err(rc) = sys::etw::start(app.traffic.clone()) {
        app.store
            .log_line(&format!("traffic session failed ({rc})"));
        app.traffic.set_error(Some(sys::etw::describe(rc)));
    }
    sys::dns::start(app.names.clone());

    // Sleep out a restart wait in short slices, so quitting
    // never waits on a backoff: quit() sets stop before the
    // window closes, and the join below must not hang on a
    // supervisor that is only sleeping.
    fn wait_restart(app: &app::App, secs: u64) {
        let mut left = secs * 10;
        while left > 0 && !app.stop.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            left -= 1;
        }
    }

    // Workers.
    let control_thread = {
        let a = app.clone();
        std::thread::spawn(move || {
            let mut backoff = core::policy::RestartBackoff::new();
            loop {
                let a2 = a.clone();
                let started = std::time::Instant::now();
                let t = std::thread::spawn(move || app::control_loop(a2));
                let faulted = t.join().is_err();
                if a.stop.load(Ordering::Relaxed) {
                    return;
                }
                if faulted {
                    a.thread_restarts.fetch_add(1, Ordering::Relaxed);
                }
                wait_restart(&a, backoff.wait_after(started.elapsed().as_secs()));
            }
        })
    };
    // Supervised: a fault in the sampler or the probe restarts
    // that thread instead of freezing the last picture (and the
    // last policy) forever. The restart is counted for
    // diagnostics; the crash log keeps the details. A thread
    // that faults at once every time backs off (2 s doubling
    // to 25 s) instead of restarting every second forever,
    // each fault appending a backtrace to airo-crash.log; a
    // run of a full minute earns the short wait again.
    fn supervise(app: &std::sync::Arc<app::App>, f: fn(std::sync::Arc<app::App>)) {
        let a = app.clone();
        std::thread::spawn(move || {
            let mut backoff = core::policy::RestartBackoff::new();
            loop {
                let a2 = a.clone();
                let started = std::time::Instant::now();
                let t = std::thread::spawn(move || f(a2));
                let faulted = t.join().is_err();
                if a.stop.load(Ordering::Relaxed) {
                    return;
                }
                if faulted {
                    a.thread_restarts.fetch_add(1, Ordering::Relaxed);
                }
                wait_restart(&a, backoff.wait_after(started.elapsed().as_secs()));
            }
        });
    }
    supervise(&app, sample::sampler);
    supervise(&app, sample::latency_loop);
    {
        let a = app.clone();
        let dir = app.store.path("");
        let writable = app.store.writable;
        std::thread::spawn(move || {
            let mut backoff = core::policy::RestartBackoff::new();
            loop {
                let eng = a.engine.clone();
                let dir2 = dir.clone();
                let started = std::time::Instant::now();
                let t = std::thread::spawn(move || sys::engine::run(eng, dir2, writable));
                let faulted = t.join().is_err();
                if a.stop.load(Ordering::Relaxed) {
                    return;
                }
                if faulted {
                    a.thread_restarts.fetch_add(1, Ordering::Relaxed);
                    // A fault between capture open and session start
                    // must not leave the state reading Running.
                    a.engine.set_state(model::EngineState::Unavailable(
                        "The traffic engine hit a fault and restarted.".into(),
                    ));
                }
                wait_restart(&a, backoff.wait_after(started.elapsed().as_secs()));
            }
        });
    }

    let hwnd = ui::window::run(app.clone(), &instance);
    unsafe {
        windows_sys::Win32::Graphics::GdiPlus::GdiplusShutdown(gdiplus_token);
    }

    // Shutdown: restore every system change, stop sessions.
    // The control thread is drained and joined FIRST: a tweak
    // command still in flight must land before the restore
    // pass, never after it.
    app.send(app::Cmd::Quit);
    let _ = control_thread.join();
    app.stop.store(true, Ordering::Relaxed);
    app.engine.publish(model::Policy::default());
    app.engine.stop.store(true, Ordering::Relaxed);
    {
        let g = sys::lock(&app.engine.wake_m);
        app.engine.wake.notify_all();
        drop(g);
    }
    sys::etw::stop(&app.traffic);
    sys::dns::stop(&app.names);
    app::save_and_restore(&app);
    unsafe {
        let mut icons = sys::lock(&app.icons);
        for (_, h) in icons.drain() {
            if h != 0 {
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon(h as _);
            }
        }
        if !hwnd.is_null() && windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd) != 0 {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
    }
    app.store.log_line("Airo stopped");
}

#[cfg(windows)]
fn relaunch_elevated() {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().unwrap_or_default();
    let verb = sys::wide("runas");
    let path = sys::wide(&exe.to_string_lossy());
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = path.as_ptr();
        sei.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut sei);
    }
}

#[cfg(not(windows))]
fn main() {
    // The app targets Windows; on other hosts only the pure
    // core logic is built and tested.
    println!("Airo targets Windows. Run `cargo test` for the core logic tests.");
}
