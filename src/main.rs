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
        // Stamped like an airo.log line: an undated diary
        // entry cannot be told from last month's crash, or
        // matched against the log around it. An unreadable
        // clock says so instead of printing 1970 as truth.
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let stamp = if unix == 0 {
            "unknown time".to_string()
        } else {
            format!("{}Z", crate::core::fmt::utc_stamp(unix))
        };
        let text = format!(
            "{stamp} panic in thread '{}': {msg} at {loc}\n{}\n",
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

    // The freshly installed copy is spawned with this
    // argument (and only it): it waits for the old copy's
    // lock instead of signalling it and exiting.
    let updated = std::env::args().any(|a| a == core::update::UPDATED_ARG);

    // Interrupted-swap recovery first, before elevation: a
    // crash between the swap renames leaves no exe at the exe
    // path, and any Airo copy launched from the folder
    // (Airo-new.exe included) puts a verified exe back from
    // the journal before anything else runs.
    match sys::updater::recover_interrupted_swap() {
        sys::updater::Recovery::Run => {}
        sys::updater::Recovery::Relaunch(exe) => {
            if let Err(e) = sys::updater::relaunch(&exe) {
                message_box(&format!(
                    "Airo's interrupted update was recovered, but reopening it failed: {e}. Open Airo.exe yourself to continue."
                ));
            }
            return;
        }
        sys::updater::Recovery::Stranded(message) => {
            message_box(&message);
            return;
        }
    }

    // The manifest asks for admin; if something stripped it,
    // relaunch elevated once. This comes before the single-
    // instance lock: taking the lock first meant the elevated
    // child could find it still held by this exiting parent,
    // decide another Airo was running, and quit — nothing ran.
    // An updated copy never signals the old one, elevated or
    // not: the argument rides along to the elevated child.
    if !sys::proc::is_elevated() {
        if updated {
            relaunch_elevated(true);
        } else if !sys::single::signal_existing() {
            relaunch_elevated(false);
        }
        return;
    }

    // One Airo at a time; a second launch shows the first.
    // A squatted single-instance name fails loudly: exiting
    // silently is exactly what the squatter wants.
    // Held in an Option: the install paths release the
    // single-instance names before relaunching and showing
    // any message box, so the relaunched copy starts at once
    // and a kill at the box can never strand the folder.
    let mut instance = Some(
        match if updated {
            sys::single::acquire_wait(std::time::Duration::from_secs(15), false)
        } else {
            sys::single::acquire()
        } {
            Ok(i) => i,
            // A duplicate waiter proved another copy won and
            // signalled it: Airo is running, exit quietly.
            Err(sys::single::AcquireError::ShownExisting) => return,
            Err(sys::single::AcquireError::AlreadyRunning) => {
                if updated {
                    message_box(
                    "Airo updated, but the previous copy is still running after 15 seconds, so the new copy could not start. Close Airo completely, then open it again.",
                );
                    return;
                }
                // A second launch during shutdown signalled a
                // dying window and exited, and then nothing was
                // running. When the running copy is shutting
                // down, wait for its lock and become the running
                // copy instead. The grace re-check covers quit
                // beginning just as this launch signalled.
                if !sys::single::shutting_down_or_soon() {
                    return;
                }
                match sys::single::acquire_wait(std::time::Duration::from_secs(30), true) {
                    Ok(i) => i,
                    Err(sys::single::AcquireError::ShownExisting) => return,
                    Err(sys::single::AcquireError::AlreadyRunning) => {
                        message_box(
                        "The previous copy of Airo is still closing after 30 seconds, so this copy could not start. Close Airo completely, then open it again.",
                    );
                        return;
                    }
                    Err(sys::single::AcquireError::Blocked(msg)) => {
                        message_box(&msg);
                        return;
                    }
                }
            }
            Err(sys::single::AcquireError::Blocked(msg)) => {
                message_box(&msg);
                return;
            }
        },
    );

    // Pending-update journal, AFTER the single-instance lock
    // is held: only a launch that actually becomes the
    // running copy counts an attempt, and only when it is
    // the new version. Extra launches, tray clicks and a
    // manual --airo-updated on the old exe burn nothing.
    // Past the limit, roll back and relaunch the previous
    // exe (it waits for this copy's lock to free).
    if let sys::updater::LaunchGate::RolledBack(exe) = sys::updater::launch_gate() {
        // Release the names first: the restored copy starts
        // immediately, and the box below (if any) cannot hold
        // it hostage.
        drop(instance.take());
        if let Err(e) = sys::updater::relaunch(&exe) {
            message_box(&format!(
                "The update could not start, so Airo rolled back to the previous version, but reopening it failed: {e}. Open Airo.exe yourself to continue."
            ));
        }
        return;
    }
    // Sweep staged downloads a crashed or quit attempt left.
    // Only the lock holder sweeps, so an extra launch can
    // never delete the running copy's download.
    sys::updater::sweep_leftovers();

    let app = app::App::new();
    app.store
        .log_line(concat!("Airo ", env!("CARGO_PKG_VERSION"), " starting"));

    // Mark shutdown the moment it begins, so a second launch
    // landing in it waits for the lock (above) instead of
    // signalling a dying window. Main is inside the message
    // loop when quit flips stop/window_gone, so a watcher
    // does the marking; it exits once marked.
    {
        let marker = instance.as_ref().expect("instance held").shutdown_marker();
        let a = app.clone();
        std::thread::spawn(move || loop {
            if a.stop.load(Ordering::Relaxed) || a.window_gone.load(Ordering::Relaxed) {
                marker.mark();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        });
    }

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

    // Automatic update checks (at most once per 6 hours, only
    // while the setting is on). A found update waits as a
    // banner and badge; the window is never forced open.
    app::spawn_auto_update(app.clone());

    // Prove a swapped-in copy healthy once the window is
    // live and the sampler seq advances across the proof
    // interval: that clears the pending journal and the
    // previous exe. The window is long and renewable (a
    // busy lock retries), and a clean user quit after the
    // window is up confirms on the shutdown path instead of
    // burning attempts. A copy that never gets there counts
    // toward rollback.
    {
        let a = app.clone();
        std::thread::spawn(move || {
            // Supervised: a fault here used to end the proof
            // silently, and a healthy swapped-in copy burned
            // rollback attempts for a thread's panic. There is
            // no proof deadline while the process lives: a
            // copy that paints late (slow disk, antivirus,
            // a window opened hours later) still confirms
            // instead of burning attempts against a hard cap.
            loop {
                let a2 = a.clone();
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    healthy_proof_loop(&a2)
                }));
                match done {
                    Ok(()) => return,
                    Err(_) => {
                        if a.stop.load(Ordering::Relaxed) {
                            return;
                        }
                        a.thread_restarts.fetch_add(1, Ordering::Relaxed);
                        a.store
                            .log_line("healthy-proof thread faulted; restarting it");
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            }
        });
    }

    fn healthy_proof_loop(a: &app::App) {
        let mut seq_at_first: Option<u64> = None;
        while !a.stop.load(Ordering::Relaxed) {
            if a.healthy_proof() {
                let seq = sys::lock(&a.snap).seq;
                match seq_at_first {
                    None => seq_at_first = Some(seq),
                    Some(first) if seq > first => {
                        if sys::updater::confirm_healthy() {
                            return;
                        }
                        // Lock busy / journal write failed:
                        // retry on a slow cadence.
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        continue;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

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
                if !faulted {
                    // A clean return is Quit (or the channel
                    // closing): the drain is done. Restarting
                    // it re-asserted every Block, reset their
                    // connections, and sat in recv while main
                    // waited out its whole 10-second join
                    // bound on every ordinary quit and every
                    // install close. Only a fault restarts.
                    return;
                }
                a.thread_restarts.fetch_add(1, Ordering::Relaxed);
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
    let engine_thread = {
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
        })
    };

    let hwnd = ui::window::run(app.clone(), instance.as_ref().expect("instance held"));
    app.window_gone.store(true, Ordering::Relaxed);
    instance
        .as_ref()
        .expect("instance held")
        .mark_shutting_down();
    unsafe {
        windows_sys::Win32::Graphics::GdiPlus::GdiplusShutdown(gdiplus_token);
    }

    // Shutdown: restore every system change, stop sessions.
    // Stop is set BEFORE any join: it used to flip only
    // after the bounded control join, so a tweak command
    // queued ahead of Quit — or a sampler priority sync —
    // could still apply during the join window and land
    // after the restore/heal. Workers re-check stop inside
    // the tweaks lock; setting it first makes that check
    // mean something. The engine stop goes with it, so the
    // engine drains in parallel with the control thread
    // instead of after it. Queued non-tweak commands still
    // drain ahead of Quit (the control loop checks stop
    // only in the tweak arm), so nothing the user clicked
    // just before quitting is dropped.
    app.stop.store(true, Ordering::Relaxed);
    app.engine.stop.store(true, Ordering::Relaxed);
    {
        let g = sys::lock(&app.engine.wake_m);
        app.engine.wake.notify_all();
        drop(g);
    }
    app.send(app::Cmd::Quit);
    // Bounded like the engine join below: a wedged control
    // call (WFP, NIC restart) must not hang shutdown forever
    // holding the single-instance names. A command still in
    // flight past the bound cannot re-apply tweaks after the
    // restore: workers re-check stop inside the tweaks lock.
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !control_thread.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if control_thread.is_finished() {
            let _ = control_thread.join();
        } else {
            app.store
                .log_line("control thread did not stop within 10 seconds; continuing shutdown");
        }
    }
    // A clean user quit after a live-window baseline
    // confirms a swapped-in copy healthy: quick quits must
    // not burn all rollback attempts. (No-op for a normal
    // copy, and never for a window that died.)
    if app.healthy_proof() {
        let _ = sys::updater::confirm_healthy();
    }
    // The engine was stopped above WITHOUT publishing an
    // empty policy: the hand-back flush must see the real
    // rules, or a blocked app's held packets ride back into
    // its authorized flow. Held packets are handed back,
    // blocked ones dropped, and the capture close fails
    // open — the internet is never dropped. The join is
    // bounded: a wedged engine must not hang shutdown, and
    // an update does not install over an engine that did
    // not stop.
    let engine_stopped = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !engine_thread.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if engine_thread.is_finished() {
            let _ = engine_thread.join();
            true
        } else {
            app.store
                .log_line("traffic engine did not stop within 10 seconds; continuing shutdown");
            false
        }
    };
    // A staged update installs here and only here, and only
    // when the install flow actually reached Installing and
    // the staged copy is still fresh: a quit during download
    // or an aborted close discards it instead. Block filters
    // stay as they are (persistent, and the new copy
    // re-asserts them), and the data files beside the exe are
    // never touched by the swap. Game Boost tweaks stay off
    // after the update. On failure the old exe is reopened.
    let installing = matches!(
        sys::lock(&app.update).phase,
        app::UpdatePhase::Installing { .. }
    );
    // Shutdown ordering for an install, so nothing unbounded
    // sits between the window closing and the swap: settings
    // and usage were already saved when the download staged,
    // the engine stop above is bounded and must land before
    // the swap, and the remaining work (ETW/DNS stop, final
    // filter unblocks, Game Boost restore) runs on a thread
    // this path waits on for at most 20 seconds. Past the
    // bound the install proceeds anyway: save_and_restore
    // saves settings/usage first inside that thread, tweak
    // restore points persist on disk and heal on the new
    // copy's start, and a wedged restore must never leave a
    // windowless process that never installs. A plain quit
    // keeps the old unbounded order.
    let tweak_failures = if installing {
        let a = app.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            sys::etw::stop(&a.traffic);
            sys::dns::stop(&a.names);
            let failures = app::save_and_restore(&a);
            let _ = tx.send(failures);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(failures) => failures,
            Err(_) => {
                // Seal before proceeding: the restore thread
                // is still out there, and its late
                // persist_state / unblocks / tweak restore
                // must not land on top of the new copy.
                app::seal_state_writes(&app);
                app.store.log_line(
                    "shutdown restore did not finish within 20 seconds; installing anyway (restore points heal on start)",
                );
                vec!["Game Boost (restore timed out; kept for the next launch)".to_string()]
            }
        }
    } else {
        sys::etw::stop(&app.traffic);
        sys::dns::stop(&app.names);
        // Settings and usage saved, Game Boost tweaks
        // restored. Restore failures are reported, never
        // claimed clean: their restore points stay on disk
        // and heal next launch.
        app::save_and_restore(&app)
    };
    for failure in &tweak_failures {
        app.store
            .log_line(&format!("Game Boost tweak not restored: {failure}"));
    }
    // The waiting offer behind this install: re-saved with a
    // current timestamp on every discard/failure path below
    // (so the banner returns on the reopened old copy), and
    // cleared only once the swap has actually landed.
    let offer_release = sys::lock(&app.update).phase.release().cloned();
    let resave_offer = |release: &Option<core::update::Release>| {
        if let Some(release) = release {
            sys::updater::save_waiting_offer(release, unix_now_secs(), true);
        }
    };
    // Relaunch first, inform after, on every install path:
    // the single-instance names are released and the copy
    // that will run is spawned before any message box, so a
    // box nobody sees, or a kill at the box, can never strand
    // the folder with nothing running. State writes are
    // sealed before each relaunch: this copy may sit at the
    // box while the new copy runs, and no wedged thread of
    // it may write state, unblock a filter, or restore a
    // tweak over the new copy. The one exception is an
    // engine that did not stop: there the message goes
    // first and the relaunch waits for it, because this
    // process is still diverting traffic until it exits —
    // relaunching into that left two captures running for
    // as long as the box sat unseen.
    let staged = sys::lock(&app.update_staged).take();
    if let Some(staged) = staged {
        if !installing || staged.expired() || !engine_stopped {
            let why = if !engine_stopped {
                "the traffic engine did not stop"
            } else if staged.expired() {
                "the downloaded update waited too long"
            } else {
                "the install was cancelled"
            };
            app.store
                .log_line(&format!("staged update discarded: {why}"));
            sys::updater::discard_staged(&staged);
            resave_offer(&offer_release);
            if installing {
                app::seal_state_writes(&app);
                if !engine_stopped {
                    // Message first, then relaunch, then this
                    // process exits and its capture closes
                    // fail-open: never two diverting copies
                    // at once, and the internet is handed
                    // back by the exit itself.
                    message_box(&format!(
                        "The update was not installed because {why}. Click OK and Airo will reopen with the previous version; check for updates to try again."
                    ));
                    drop(instance.take());
                    if let Err(e) = std::env::current_exe()
                        .map_err(|e| e.to_string())
                        .and_then(|exe| sys::updater::relaunch(&exe))
                    {
                        message_box(&format!(
                            "Reopening Airo failed: {e}. Open Airo.exe yourself to continue."
                        ));
                    }
                } else {
                    drop(instance.take());
                    let reopened = std::env::current_exe()
                        .map_err(|e| e.to_string())
                        .and_then(|exe| sys::updater::relaunch(&exe));
                    match reopened {
                        Ok(()) => message_box(&format!(
                            "The update was not installed because {why}. Airo has reopened with the previous version; check for updates to try again."
                        )),
                        Err(e) => message_box(&format!(
                            "The update was not installed because {why}, and reopening Airo failed: {e}. Open Airo.exe yourself to continue."
                        )),
                    }
                }
            }
        } else {
            match sys::updater::install_staged(&staged) {
                Ok(exe) => {
                    sys::updater::clear_waiting_offer();
                    app.store
                        .log_line(&format!("update {} installed; reopening", staged.version));
                    app::seal_state_writes(&app);
                    drop(instance.take());
                    match sys::updater::relaunch(&exe) {
                        Ok(()) => {
                            if !tweak_failures.is_empty() {
                                message_box(&format!(
                                    "Airo {} is installed and reopening. Game Boost could not restore: {}. The restore points are kept and the new copy will heal them on start; Game Boost stays off after the update.",
                                    staged.version,
                                    tweak_failures.join(", ")
                                ));
                            }
                        }
                        Err(e) => message_box(&format!(
                            "Airo {} is installed, but reopening it failed: {e}. Open Airo.exe yourself to continue.",
                            staged.version
                        )),
                    }
                }
                Err(e) => {
                    resave_offer(&offer_release);
                    app.store.log_line(&format!("update install failed: {e}"));
                    app::seal_state_writes(&app);
                    drop(instance.take());
                    let reopened = std::env::current_exe()
                        .map_err(|err| err.to_string())
                        .and_then(|exe| sys::updater::relaunch(&exe));
                    match reopened {
                        Ok(()) => message_box(&format!(
                            "The update could not be installed: {e}. Airo has reopened with the previous version."
                        )),
                        Err(reopen) => message_box(&format!(
                            "The update could not be installed: {e}. Reopening Airo also failed: {reopen}. Open Airo.exe yourself to continue."
                        )),
                    }
                }
            }
        }
    } else if installing {
        // Installing phase with nothing staged should not
        // happen; reopen rather than vanish.
        resave_offer(&offer_release);
        app.store
            .log_line("installing phase with no staged update; reopening");
        app::seal_state_writes(&app);
        drop(instance.take());
        if let Ok(exe) = std::env::current_exe() {
            let _ = sys::updater::relaunch(&exe);
        }
    }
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
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(windows)]
fn message_box(msg: &str) {
    let text = sys::wide(msg);
    let caption = sys::wide("Airo");
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            // Null owner: without SETFOREGROUND|TOPMOST the
            // box can sit unseen behind other windows while
            // this windowless process waits on it forever.
            windows_sys::Win32::UI::WindowsAndMessaging::MB_OK
                | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR
                | windows_sys::Win32::UI::WindowsAndMessaging::MB_SETFOREGROUND
                | windows_sys::Win32::UI::WindowsAndMessaging::MB_TOPMOST,
        );
    }
}

#[cfg(windows)]
fn relaunch_elevated(updated: bool) {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().unwrap_or_default();
    let verb = sys::wide("runas");
    let path = sys::wide(&exe.to_string_lossy());
    let params = sys::wide(core::update::UPDATED_ARG);
    // The elevated copy starts in the exe's own folder, not
    // whatever folder this copy was launched from.
    let dir = sys::wide(
        &exe.parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = path.as_ptr();
        sei.lpDirectory = dir.as_ptr();
        if updated {
            sei.lpParameters = params.as_ptr();
        }
        sei.nShow = SW_SHOWNORMAL;
        // A declined UAC prompt or failed launch must not be
        // a silent exit: say so instead of vanishing.
        if ShellExecuteExW(&mut sei) == 0 {
            message_box(
                "Airo could not reopen with administrator rights. Open Airo.exe yourself and accept the Windows prompt to continue.",
            );
        }
    }
}

#[cfg(not(windows))]
fn main() {
    // The app targets Windows; on other hosts only the pure
    // core logic is built and tested.
    println!("Airo targets Windows. Run `cargo test` for the core logic tests.");
}
