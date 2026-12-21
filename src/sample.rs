//! The sampler: turns raw counters into the published picture,
//! and the latency probe thread with its Guard. Neither ever
//! touches the UI thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::{App, Cmd, GuardInput};
use crate::core::rate::RateMeter;
use crate::core::settings::Mode;
use crate::core::{diag, game, guard, sched, shape, usage};
use crate::model::{AppRow, ConnRow, EngineState, Grade, Snapshot, TweakId, TweakPhase, LONG_HIST_LEN};
use crate::sys::{icmp, proc, tables};

struct AppState {
    /// pid -> (path, name) for every pid that has carried
    /// traffic, kept while the process lives. Traffic that
    /// arrives after a process exits is still charged to its app.
    pid_paths: HashMap<u32, (String, String)>,
    /// path -> rate meters + session totals.
    paths: HashMap<String, PathAgg>,
    proc_cache: proc::ProcCache,
    /// Connection first-seen times for age.
    conn_seen: HashMap<ConnKey, Instant>,
    /// Last connection scan, republished every tick (shared, so a
    /// republish costs a pointer copy).
    conns: Arc<Vec<ConnRow>>,
    lost_events: bool,
    /// The last foreground app that was not Airo itself.
    last_fg: Option<String>,
    /// Per-path open-link counts from the last scan.
    links: HashMap<String, usize>,
    /// Pids that own a socket, from the last scan.
    socket_pids: HashSet<u32>,
    last_adapters: Instant,
    last_conns: Instant,
    /// Wire-only session totals and meters: the header totals.
    /// Per-app numbers include tunnel (VPN) legs, so summing the
    /// apps would count VPN traffic twice.
    session_wire: (u64, u64),
    wire_down: RateMeter,
    wire_up: RateMeter,
    engine_down_sent: bool,
    /// Last time the usage file was written.
    last_usage_save: Instant,
    /// Last drift check, refreshed slowly: it takes the state lock.
    drift: Vec<String>,
    last_drift: Instant,
}

struct PathAgg {
    down: RateMeter,
    up: RateMeter,
    /// Cumulative bytes this session (all of the app's
    /// processes, including ones that have exited).
    session_down: u64,
    session_up: u64,
    pids: Vec<u32>,
    name: String,
    /// Last tick the app had a live process or moved a byte.
    last_active: Instant,
    /// Recent total-rate samples for the row sparkline, oldest first.
    hist: VecDeque<f32>,
    /// Six minutes of the same, for the app detail view.
    long_hist: VecDeque<f32>,
}

use crate::model::HIST_LEN;

impl PathAgg {
    fn new(name: String) -> Self {
        Self {
            down: RateMeter::default(),
            up: RateMeter::default(),
            session_down: 0,
            session_up: 0,
            pids: Vec::new(),
            name,
            last_active: Instant::now(),
            hist: VecDeque::with_capacity(HIST_LEN),
            long_hist: VecDeque::with_capacity(LONG_HIST_LEN),
        }
    }
}

type ConnKey = (u32, u8, [u8; 16], u16, [u8; 16], u16);

pub fn sampler(app: Arc<App>) {
    // The shell icon calls below need COM on this thread.
    unsafe {
        windows_sys::Win32::System::Com::CoInitializeEx(
            std::ptr::null(),
            windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
        );
    }
    let mut st = AppState {
        pid_paths: HashMap::new(),
        paths: HashMap::new(),
        proc_cache: proc::ProcCache::default(),
        conn_seen: HashMap::new(),
        conns: Arc::new(Vec::new()),
        lost_events: false,
        last_fg: None,
        links: HashMap::new(),
        socket_pids: HashSet::new(),
        last_adapters: Instant::now(),
        last_conns: Instant::now() - Duration::from_secs(10),
        session_wire: (0, 0),
        wire_down: RateMeter::default(),
        wire_up: RateMeter::default(),
        engine_down_sent: false,
        last_usage_save: Instant::now(),
        drift: Vec::new(),
        last_drift: Instant::now() - Duration::from_secs(10),
    };
    let mut tick = 0u64;
    loop {
        if app.stop.load(Ordering::Relaxed) {
            return;
        }
        let t0 = Instant::now();
        let visible = app.visible.load(Ordering::Relaxed);
        tick += 1;

        // The UTC offset can change under a running Airo (DST,
        // travel); re-resolve it on a slow cadence instead of
        // freezing the startup value into schedules and usage.
        if tick.is_multiple_of(240) {
            *crate::sys::lock(&app.tz_offset_min) = crate::app::local_offset_minutes();
        }
        let tz_offset_min = *crate::sys::lock(&app.tz_offset_min);

        // 1. Drain the counters (deltas since the last drain) and
        // charge each one to its app's session totals.
        let counts = app.traffic.drain();
        let now = Instant::now();
        for (pid, (wi, wo, ti, to)) in counts {
            st.session_wire.0 += wi;
            st.session_wire.1 += wo;
            // Wire bytes are charged to the day even when the pid
            // is unknown: the budget counts what crossed the
            // adapter, attributed or not.
            {
                let day = usage::local_day(unix_now(), tz_offset_min);
                crate::sys::lock(&app.usage).add_wire(day, wi, wo);
            }
            let known = st.pid_paths.get(&pid).cloned();
            let (path, name) = match st.proc_cache.get(pid) {
                Some(id) => {
                    st.pid_paths.insert(pid, (id.path.clone(), id.name.clone()));
                    (id.path, id.name)
                }
                None => match known {
                    Some(k) => k, // exited: still its app's bytes
                    None => continue,
                },
            };
            let agg = st.paths.entry(path.clone()).or_insert_with(|| PathAgg::new(name.clone()));
            agg.name = name.clone();
            agg.session_down += wi.max(ti);
            agg.session_up += wo.max(to);
            agg.last_active = now;
            // Daily history: one row per day per app, saved
            // slowly. max(wire, tunnel), not the sum: behind a
            // VPN the same bytes cross both legs, and summing
            // charged them twice.
            let day = usage::local_day(unix_now(), tz_offset_min);
            let mut u = crate::sys::lock(&app.usage);
            u.add(day, &path, &name, wi.max(ti), wo.max(to));
        }
        let total_down = st.wire_down.feed(now, st.session_wire.0);
        let total_up = st.wire_up.feed(now, st.session_wire.1);
        app.load_bps.store((total_down + total_up).to_bits(), Ordering::Relaxed);

        // 2. Live processes per app. A pid leaves once the
        // process is gone (the cache re-verifies every 10 s).
        let pids: Vec<u32> = st.pid_paths.keys().copied().collect();
        for pid in pids {
            match st.proc_cache.get(pid) {
                None => {
                    st.pid_paths.remove(&pid);
                }
                Some(id) => {
                    // A reused pid belongs to its new process.
                    if st.pid_paths.get(&pid).map(|(p, _)| p != &id.path).unwrap_or(false) {
                        st.pid_paths.insert(pid, (id.path, id.name));
                    }
                }
            }
        }
        for agg in st.paths.values_mut() {
            agg.pids.clear();
        }
        for (&pid, (path, _)) in &st.pid_paths {
            if let Some(agg) = st.paths.get_mut(path) {
                agg.pids.push(pid);
            }
        }
        // Every meter is fed every tick, so an app that went
        // quiet or exited decays to zero instead of freezing at
        // its last speed.
        for agg in st.paths.values_mut() {
            agg.pids.sort_unstable();
            if !agg.pids.is_empty() {
                agg.last_active = now;
            }
            agg.down.feed(now, agg.session_down);
            agg.up.feed(now, agg.session_up);
            let total = (agg.down.value() + agg.up.value()) as f32;
            agg.hist.push_back(total);
            while agg.hist.len() > HIST_LEN {
                agg.hist.pop_front();
            }
            agg.long_hist.push_back(total);
            while agg.long_hist.len() > LONG_HIST_LEN {
                agg.long_hist.pop_front();
            }
        }
        // Session totals are cumulative for the whole run: an
        // app that moved bytes keeps its aggregate (and its
        // total) even after it exits. Only silent, zero-byte
        // entries age out.
        st.paths.retain(|_, a| a.session_down + a.session_up > 0 || a.last_active.elapsed() < Duration::from_secs(60));
        if tick.is_multiple_of(20) {
            let mut live: HashSet<u32> = st.pid_paths.keys().copied().collect();
            live.extend(st.socket_pids.iter().copied());
            st.proc_cache.prune(&live);
        }

        // 3. Adapters every 5 s.
        if st.last_adapters.elapsed() >= Duration::from_secs(5) {
            st.last_adapters = Instant::now();
            let adapters = tables::adapters();
            app.traffic.set_class(tables::ip_class(&adapters));
        }

        // 4. Connections + engine port fallback every 2 s.
        // The scan result lives in state and is republished on
        // every tick; rebuilding it empty between scans made
        // the Connections view blink on and off.
        if st.last_conns.elapsed() >= Duration::from_secs(2) {
            st.last_conns = Instant::now();
            let mut conns: Vec<ConnRow> = Vec::new();
            let mut links: HashMap<String, usize> = HashMap::new();
            let socks = tables::sockets();
            let mut portmap: HashMap<crate::sys::engine::SockKey, crate::sys::engine::AppKey> = HashMap::new();
            let mut interned: HashMap<String, crate::sys::engine::AppKey> = HashMap::new();
            let mut seen_now: HashSet<ConnKey> = HashSet::new();
            let mut socket_pids: HashSet<u32> = HashSet::new();
            for s in &socks {
                let id = match st.proc_cache.get(s.pid) {
                    Some(i) => i,
                    None => continue,
                };
                socket_pids.insert(s.pid);
                *links.entry(id.path.clone()).or_insert(0) += 1;
                let key = (s.proto, s.v6, s.local, s.lport);
                let app_key = interned.entry(id.path.clone()).or_insert_with(|| Arc::from(id.path.as_str())).clone();
                portmap.entry(key).or_insert(app_key);
                if s.proto == 17 && s.rport == 0 {
                    // Unconnected UDP sockets have no remote end;
                    // they are not conversations. (They still
                    // count as a link and attribute engine traffic.)
                    continue;
                }
                if s.proto == 6 && (s.state == 2 || s.rport == 0) {
                    continue; // listeners are not conversations
                }
                let ck: ConnKey = (s.pid, s.proto, s.local, s.lport, s.remote, s.rport);
                seen_now.insert(ck);
                let first = *st.conn_seen.entry(ck).or_insert(now);
                let ip = tables::ip_str(s.v6, &s.remote);
                conns.push(ConnRow {
                    path: id.path.clone(),
                    app: id.name.clone(),
                    proto: if s.proto == 6 { "TCP" } else { "UDP" },
                    state: if s.proto == 6 { tcp_state(s.state) } else { "" },
                    remote_name: app.names.lookup(&id.path, &ip),
                    remote_ip: ip,
                    remote_port: s.rport,
                    age_secs: first.elapsed().as_secs(),
                });
            }
            st.conn_seen.retain(|k, _| seen_now.contains(k));
            conns.sort_by(|a, b| {
                a.app
                    .to_lowercase()
                    .cmp(&b.app.to_lowercase())
                    .then(b.age_secs.cmp(&a.age_secs))
                    .then(a.remote_ip.cmp(&b.remote_ip))
                    .then(a.remote_port.cmp(&b.remote_port))
            });
            conns.truncate(1000);
            let mut p = crate::sys::lock(&app.engine.ports);
            p.0 += 1;
            p.1 = Arc::new(portmap);
            drop(p);
            st.conns = Arc::new(conns);
            st.links = links;
            st.socket_pids = socket_pids;
        }

        // 5. Rules and focus. Schedules lay over the manual rules
        // for this local minute, so what the rows show and what
        // the engine runs are the same effective set.
        let rules = crate::sys::lock(&app.state).clone();
        let engine_state = crate::sys::lock(&app.engine.state).clone();
        let engine_ok = !matches!(engine_state, EngineState::Unavailable(_));
        if !engine_ok && !st.engine_down_sent {
            st.engine_down_sent = true;
            app.send(Cmd::EngineDown);
        }
        if engine_ok {
            st.engine_down_sent = false;
        }
        let (weekday, minute) = sched::local_parts(unix_now(), tz_offset_min);
        let mut eff_modes = sched::resolve(&rules.modes, &rules.schedules, weekday, minute);
        let mut sched_active: Vec<(String, Mode)> = Vec::new();
        for sc in &rules.schedules {
            if sc.active(weekday, minute) && sc.mode != Mode::Free {
                let name = st
                    .paths
                    .get(&sc.path)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| sc.path.rsplit(['\\', '/']).next().unwrap_or(&sc.path).to_string());
                sched_active.push((name, sc.mode));
            }
        }

        // Opt-in auto-boost: while a game is the foreground app
        // it is boosted as an overlay on the effective modes,
        // exactly like a schedule. It never writes a saved rule,
        // so it can never replace or delete one the user set,
        // and turning it off (or quitting) leaves nothing behind.
        // A manual or schedule rule for the game always wins.
        if rules.settings.autoboost {
            let fg = foreground_path(&mut st.proc_cache, &mut st.last_fg, &|p| {
                st.paths.get(p).is_some_and(|a| !a.pids.is_empty())
            });
            if let Some(g) = fg.as_deref().filter(|p| game::is_game(p)) {
                if !rules.blocked.contains_key(g) {
                    eff_modes.entry(g.to_string()).or_insert(Mode::Boost);
                }
            }
        }

        let unenforced = crate::sys::lock(&app.unenforced_blocks).clone();
        let mut apps: Vec<AppRow> = Vec::with_capacity(st.paths.len());
        for (path, agg) in &st.paths {
            apps.push(AppRow {
                path: path.clone(),
                name: agg.name.clone(),
                down: agg.down.value(),
                up: agg.up.value(),
                session_down: agg.session_down,
                session_up: agg.session_up,
                links: st.links.get(path).copied().unwrap_or(0),
                mode: eff_modes.get(path).copied().unwrap_or(Mode::Free),
                blocked: rules.blocked.contains_key(path),
                block_live: !unenforced.contains(path),
                manual_mode: rules.modes.get(path).copied().unwrap_or(Mode::Free),
                limit_kb: rules.limits.get(path).copied().unwrap_or(rules.settings.limit_kb),
                running: !agg.pids.is_empty(),
                focus_share: None,
                hist: agg.hist.iter().copied().collect(),
                long_hist: agg.long_hist.iter().copied().collect(),
                scheduled: sched::firing(&rules.schedules, path, weekday, minute).map(|s| s.mode),
            });
        }

        // Apps with a saved rule stay listed even while they are
        // not running, so a blocked app can always be unblocked
        // (it used to vanish a minute after it went quiet, and
        // only "Remove all rules" could free it).
        let ruled: HashSet<&String> = rules
            .modes
            .keys()
            .chain(rules.blocked.keys())
            .chain(rules.schedules.iter().map(|s| &s.path))
            .chain(rules.limits.keys())
            .collect();
        for path in ruled {
            if !st.paths.contains_key(path) {
                apps.push(AppRow {
                    path: path.clone(),
                    name: path.rsplit(['\\', '/']).next().unwrap_or(path).to_string(),
                    down: 0.0,
                    up: 0.0,
                    session_down: 0,
                    session_up: 0,
                    links: 0,
                    mode: eff_modes.get(path).copied().unwrap_or(Mode::Free),
                    blocked: rules.blocked.contains_key(path),
                block_live: !unenforced.contains(path),
                manual_mode: rules.modes.get(path).copied().unwrap_or(Mode::Free),
                limit_kb: rules.limits.get(path).copied().unwrap_or(rules.settings.limit_kb),
                    running: false,
                    focus_share: None,
                    hist: Vec::new(),
                    long_hist: Vec::new(),
                    scheduled: sched::firing(&rules.schedules, path, weekday, minute).map(|s| s.mode),
                });
            }
        }

        // Focus: protect boosted apps, else the foreground app;
        // everyone else shares one capped budget.
        let mut caps_extra: Vec<(String, u64)> = Vec::new();
        let lat = crate::sys::lock(&app.latency).clone();
        let budget = (rules.settings.limit_kb as f64 * 1000.0 * lat.guard_mult as f64) as u64;
        let mut protected_path: Option<String> = None;
        // The policy is built the same whether or not the driver
        // loaded: gating it on engine state oscillated (caps
        // dropped, engine idled, caps returned, driver retried
        // every second). The engine retries with backoff on its
        // own; the UI says "paused" while it cannot run.
        if rules.settings.focus {
            let boosted: Vec<String> = apps.iter().filter(|a| a.mode == Mode::Boost).map(|a| a.path.clone()).collect();
            let protected: Vec<String> = if !boosted.is_empty() {
                boosted
            } else {
                foreground_path(&mut st.proc_cache, &mut st.last_fg, &|p| {
                    st.paths.get(p).is_some_and(|a| !a.pids.is_empty())
                })
                .into_iter()
                .collect()
            };
            if protected.len() == 1 {
                protected_path = protected.first().cloned();
            }
            let mut bg: Vec<&AppRow> = apps
                .iter()
                .filter(|a| {
                    !protected.contains(&a.path)
                        && !a.blocked
                        && a.mode == Mode::Free
                        && a.running
                        && (a.links > 0 || a.down + a.up > 1000.0)
                })
                .collect();
            bg.sort_by(|a, b| a.path.cmp(&b.path));
            let demands: Vec<u64> = bg.iter().map(|a| (a.down + a.up) as u64).collect();
            // Quantized to 5% steps: raw shares move every tick,
            // and every move republishes the policy and rebuilds
            // the engine's rule map for a difference nobody can
            // feel.
            let step = (budget / 20).max(1000);
            // Quantize in whole steps with the sum kept exact:
            // rounding each share up on its own handed every
            // background app at least 5%, so 30 apps shared
            // 150% of the budget. Largest remainder keeps the
            // total at the budget while staying in steps.
            let raw = shape::split_budget(&demands, budget);
            let units_total = (budget / step).max(1);
            let mut units: Vec<u64> = raw.iter().map(|v| v / step).collect();
            let mut rem: Vec<(u64, usize)> = raw.iter().enumerate().map(|(i, v)| (v % step, i)).collect();
            rem.sort_by_key(|r| std::cmp::Reverse(r.0));
            let mut left = units_total.saturating_sub(units.iter().sum::<u64>());
            for &(_, i) in &rem {
                if left == 0 {
                    break;
                }
                units[i] += 1;
                left -= 1;
            }
            let shares: Vec<u64> = units.into_iter().map(|u| u * step).collect();
            for (a, share) in bg.iter().zip(shares) {
                caps_extra.push((a.path.clone(), share));
            }
            // Publish for the Guard.
            let load: f64 = bg.iter().map(|a| a.down + a.up).sum();
            *crate::sys::lock(&app.guard_input) = GuardInput { focus_on: true, budget_bps: budget, load_bps: load };
            for a in &mut apps {
                if let Some((_, c)) = caps_extra.iter().find(|(p, _)| *p == a.path) {
                    a.focus_share = Some(*c);
                }
            }
        } else {
            *crate::sys::lock(&app.guard_input) = GuardInput::default();
        }
        let blocked_all: Vec<String> = rules.blocked.keys().cloned().collect();
        let policy = crate::core::policy::build_modes(&eff_modes, &rules, &caps_extra, &blocked_all);
        let cur = crate::sys::lock(&app.engine.policy).clone();
        if policy != cur {
            app.engine.publish(policy.clone());
        }
        // Drift check, every few seconds: the saved rules against
        // the policy the running session actually built its rules
        // from — comparing against the desired policy would be a
        // tautology that can never catch a stale session.
        if st.last_drift.elapsed() >= Duration::from_secs(3) {
            st.last_drift = Instant::now();
            let applied = crate::sys::lock(&app.engine.applied).clone();
            st.drift = match &applied {
                Some(live) => diag::drift(&eff_modes, &blocked_all, &caps_extra, live, engine_ok && matches!(engine_state, EngineState::Running)),
                None => Vec::new(),
            };
        }

        // 6. App priority tweak follows the boosted set. Never
        // wait on the Tweaks lock: a tweak in progress holds it
        // for seconds.
        if tick.is_multiple_of(4) {
            let tweak_rows = crate::sys::lock(&app.tweak_rows).clone();
            let on = tweak_rows.iter().any(|r| r.id == TweakId::AppPriority && r.phase == TweakPhase::On);
            let mut boosted: Vec<(u32, u64)> = Vec::new();
            for a in &apps {
                if a.mode == Mode::Boost {
                    if let Some(agg) = st.paths.get(&a.path) {
                        for &pid in &agg.pids {
                            if let Some(c) = proc::create_time(pid) {
                                boosted.push((pid, c));
                            }
                        }
                    }
                }
            }
            if let Ok(mut t) = app.tweaks.try_lock() {
                t.sync_priority(on, &boosted);
            }
        }

        // 7. Icons for new apps (this thread, never the UI). The
        // map owns its handles; past its bound, icons of apps no
        // longer listed are destroyed. The UI holds this lock for
        // the whole paint, so no handle dies mid-draw.
        {
            let missing: Vec<String> = {
                let cache = crate::sys::lock(&app.icons);
                apps.iter().filter(|a| !cache.contains_key(&a.path)).map(|a| a.path.clone()).collect()
            };
            let fresh: Vec<(String, usize)> = missing.into_iter().map(|p| {
                let h = proc::extract_icon(&p) as usize;
                (p, h)
            }).collect();
            let mut cache = crate::sys::lock(&app.icons);
            for (p, h) in fresh {
                if let Some(old) = cache.insert(p, h) {
                    destroy_icon(old);
                }
            }
            if cache.len() > 256 {
                let keep: HashSet<&str> = apps.iter().map(|a| a.path.as_str()).collect();
                cache.retain(|p, h| {
                    let k = keep.contains(p.as_str());
                    if !k {
                        destroy_icon(*h);
                    }
                    k
                });
            }
        }

        // Usage history is saved every minute, not every tick:
        // the file is small but the disk does not need it 2x a
        // second. A day rollover trims the window.
        if st.last_usage_save.elapsed() >= Duration::from_secs(60) {
            st.last_usage_save = Instant::now();
            let today = usage::local_day(unix_now(), tz_offset_min);
            let mut u = crate::sys::lock(&app.usage);
            u.trim(today);
            let text = usage::serialize(&u);
            drop(u);
            if let Err(e) = app.store.write("airo-usage.txt", &text) {
                app.store.log_line(&format!("usage save failed: {e}"));
            }
        }

        // 8. Publish the snapshot: built off-lock, then swapped in
        // as one Arc, so readers clone a pointer, not the data.
        if tick.is_multiple_of(10) || tick == 1 {
            st.lost_events = app.traffic.events_lost() > 0;
        }
        let (today_bytes, month_bytes) = {
            let u = crate::sys::lock(&app.usage);
            let today = usage::local_day(unix_now(), tz_offset_min);
            (u.days.iter().find(|d| d.day == today).map(|d| d.total()).unwrap_or(0), u.month_total(today))
        };
        let snap = Snapshot {
            seq: tick,
            apps,
            total_down,
            total_up,
            session_down: st.session_wire.0,
            session_up: st.session_wire.1,
            conns: st.conns.clone(),
            latency: lat,
            tweaks: crate::sys::lock(&app.tweak_rows).clone(),
            engine: engine_state,
            focus: rules.settings.focus,
            limit_kb: rules.settings.limit_kb,
            protected: protected_path,
            folder_writable: app.store.writable,
            lost_events: st.lost_events,
            traffic_error: app.traffic.error(),
            filter_error: crate::sys::lock(&app.filter_error).clone(),
            drift: st.drift.clone(),
            today_bytes,
            month_bytes,
            profiles: rules.profiles.iter().map(|p| p.name.clone()).collect(),
            active_profile: rules.settings.profile.clone(),
            schedules_active: sched_active,
            schedules: rules.schedules.clone(),
            autoboost: rules.settings.autoboost,
            tz_offset_min,
            budget_mb: rules.settings.budget_mb,
        };
        *crate::sys::lock(&app.snap) = Arc::new(snap);

        let elapsed = t0.elapsed();
        let period = if visible { Duration::from_millis(500) } else { Duration::from_secs(2) };
        if elapsed < period {
            std::thread::sleep(period - elapsed);
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn destroy_icon(h: usize) {
    if h != 0 {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon(h as _);
        }
    }
}

fn tcp_state(s: u32) -> &'static str {
    match s {
        1 => "Closed",
        2 => "Listening",
        3 => "SYN sent",
        4 => "SYN received",
        5 => "Established",
        6 | 7 => "Closing",
        8 => "Close wait",
        9 => "Closing",
        10 => "Last ACK",
        11 => "Time wait",
        _ => "",
    }
}

/// The app the user is in. Airo itself never counts: while you
/// look at Airo, Focus keeps protecting the app you came from
/// (it used to protect Airo and cap the game behind it).
fn foreground_path(cache: &mut proc::ProcCache, last: &mut Option<String>, alive: &dyn Fn(&str) -> bool) -> Option<String> {
    // A remembered foreground app that has exited must not keep
    // auto-boost (or Focus protection) alive from beyond the
    // grave, holding the capture open for nothing.
    if let Some(p) = last.as_deref() {
        if !alive(p) {
            *last = None;
        }
    }
    let pid = unsafe {
        let hwnd = windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if hwnd.is_null() {
            return last.clone();
        }
        let mut pid = 0u32;
        windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, &mut pid);
        pid
    };
    if pid == 0 || pid == proc::self_pid() {
        return last.clone();
    }
    if let Some(id) = cache.get(pid) {
        *last = Some(id.path);
    }
    last.clone()
}

/// The latency probe thread: round-robin echoes, baselines,
/// grade, and the Guard evaluation.
///
/// Reflectors sit at different distances, so every statistic is
/// kept per reflector and only compared within one: jitter is
/// the change between two samples of the same reflector, and the
/// graph shows each sample shifted onto the primary reflector's
/// baseline. Mixing them made jitter measure the distance between
/// servers and the graph saw-tooth.
pub fn latency_loop(app: Arc<App>) {
    let echo = match icmp::Echo::new() {
        Some(e) => e,
        None => return,
    };
    const N: usize = icmp::REFLECTORS.len();
    let mut active = [0usize, 1, 2];
    let mut rr = 0usize;
    let mut tick = 0u64;
    let mut ewma = [0.0f32; N];
    let mut baseline = [0.0f32; N];
    let mut samples = [0u32; N];
    let mut misses = [0u32; N];
    let mut last_rtt: [Option<f32>; N] = [None; N];
    let mut jitter = [0.0f32; N];
    let mut ring: VecDeque<(Option<f32>, bool)> = VecDeque::with_capacity(RING_LEN);
    // Recent probe outcomes for loss (true = answered).
    let mut outcomes: VecDeque<bool> = VecDeque::with_capacity(LOSS_WINDOW);
    let mut guard = guard::Guard::new();
    let epoch = Instant::now();
    let mut last_guard = Instant::now();
    let mut gateway: Option<f32> = None;
    let mut last_ok = Instant::now();

    loop {
        if app.stop.load(Ordering::Relaxed) {
            return;
        }
        let visible = app.visible.load(Ordering::Relaxed);
        let engine_on = *crate::sys::lock(&app.engine.state) == EngineState::Running;
        if !visible && !engine_on {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        tick += 1;
        let gi = crate::sys::lock(&app.guard_input).clone();
        let load = f64::from_bits(app.load_bps.load(Ordering::Relaxed));
        let loaded = load > LOADED_BPS || gi.load_bps > 5000.0;

        let idx = active[rr % active.len()];
        rr += 1;
        let rtt = echo.ping(icmp::REFLECTORS[idx]);
        outcomes.push_back(rtt.is_some());
        while outcomes.len() > LOSS_WINDOW {
            outcomes.pop_front();
        }
        match rtt {
            Some(ms) => {
                last_ok = Instant::now();
                misses[idx] = 0;
                samples[idx] += 1;
                ewma[idx] = if samples[idx] == 1 { ms } else { ewma[idx] + 0.25 * (ms - ewma[idx]) };
                if samples[idx] <= 5 {
                    baseline[idx] = if samples[idx] == 1 { ms } else { baseline[idx].min(ms) };
                } else if ms < baseline[idx] {
                    // Fast fall, slow rise.
                    baseline[idx] += 0.9 * (ms - baseline[idx]);
                } else {
                    // 1% per probe: a route change to a slower
                    // path re-baselines in about a minute. The
                    // old 0.1% took a quarter of an hour and
                    // read as permanent "added by load".
                    baseline[idx] += 0.01 * (ms - baseline[idx]);
                }
                if let Some(prev) = last_rtt[idx] {
                    // RFC 3550 style: smoothed |D| between
                    // consecutive samples of the same path.
                    jitter[idx] += ((ms - prev).abs() - jitter[idx]) / 16.0;
                }
                last_rtt[idx] = Some(ms);
            }
            None => {
                misses[idx] += 1;
                last_rtt[idx] = None;
                if misses[idx] >= 3 {
                    // Swap in a fresh spare reflector.
                    if let Some(spare) = (0..N).find(|i| !active.contains(i)) {
                        if let Some(pos) = active.iter().position(|&i| i == idx) {
                            active[pos] = spare;
                            misses[spare] = 0;
                            samples[spare] = 0;
                            last_rtt[spare] = None;
                            jitter[spare] = 0.0;
                        }
                    }
                }
            }
        }
        if tick.is_multiple_of(8) {
            // No gateway, no router tile: never keep showing a
            // stale value from before the route went away.
            gateway = icmp::gateway_ip().and_then(|gw| echo.ping(&gw));
        }

        // Primary: the closest reflector that has answered and is
        // still answering. A fresh reflector (no samples yet)
        // must never win — its zero baseline read as 0 ms.
        let healthy = |i: usize| samples[i] > 0 && misses[i] < 2;
        let primary = active
            .iter()
            .copied()
            .filter(|&i| healthy(i))
            .min_by(|&a, &b| baseline[a].partial_cmp(&baseline[b]).unwrap_or(std::cmp::Ordering::Equal));
        let (now_ms, idle_ms, jit) = match primary {
            Some(p) => (ewma[p], baseline[p], jitter[p]),
            None => (0.0, 0.0, 0.0),
        };
        // The graph sample, on the primary's scale.
        let shown = match (rtt, primary) {
            (Some(ms), Some(p)) if samples[idx] > 0 => Some((ms - baseline[idx] + baseline[p]).max(0.1)),
            (Some(ms), _) => Some(ms),
            (None, _) => None,
        };
        ring.push_back((shown, loaded));
        while ring.len() > RING_LEN {
            ring.pop_front();
        }
        let extra = (now_ms - idle_ms).max(0.0);
        let probe_alive = primary.is_some() && last_ok.elapsed() < Duration::from_secs(10);
        let answered = outcomes.iter().filter(|&&o| o).count();
        let loss_pct = if outcomes.is_empty() {
            0.0
        } else {
            (outcomes.len() - answered) as f32 * 100.0 / outcomes.len() as f32
        };

        let guard_on = crate::sys::lock(&app.state).settings.guard;
        if last_guard.elapsed() >= Duration::from_secs(1) {
            last_guard = Instant::now();
            guard.eval(&guard::Sample {
                now_ms: epoch.elapsed().as_millis() as u64,
                extra: if probe_alive { Some(extra) } else { None },
                load: if gi.budget_bps > 0 { (gi.load_bps / gi.budget_bps as f64) as f32 } else { 0.0 },
                budget_bps: gi.budget_bps,
                focus_on: gi.focus_on && guard_on,
                probe_alive,
            });
        }
        let mut lat = crate::sys::lock(&app.latency);
        lat.guard_mult = if guard_on { guard.multiplier() } else { 1.0 };
        lat.now_ms = now_ms;
        lat.idle_ms = idle_ms;
        lat.extra_ms = extra;
        lat.grade = Grade::from_extra(extra);
        lat.loss_pct = loss_pct;
        lat.jitter_ms = jit;
        lat.gateway_ms = gateway;
        lat.ring = ring.iter().copied().collect();
        lat.probe_alive = probe_alive;
        lat.guard_on = guard_on;
        drop(lat);
        std::thread::sleep(icmp::PROBE_INTERVAL);
    }
}

const RING_LEN: usize = crate::model::LATENCY_RING;
/// Loss is measured over the last minute of probes, not since
/// launch: a lifetime average hides a line that is dropping now.
const LOSS_WINDOW: usize = 150;
/// Total traffic above this marks a probe as "under load".
const LOADED_BPS: f64 = 64_000.0;
