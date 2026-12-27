//! The sampler: turns raw counters into the published picture,
//! and the latency probe thread with its Guard. Neither ever
//! touches the UI thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::{App, Cmd, GuardInput};
use crate::core::loss::LossWatch;
use crate::core::rate::{
    baseline_step, jitter_step, ping_average_step, probe_gap_is_stale, probe_loss_pct, samples_due,
    RateHist, RateMeter, LOSS_WINDOW_SECS,
};
use crate::core::settings::Mode;
use crate::core::{attrib, diag, game, guard, pkt, sched, shape, usage};
use crate::model::{
    AppRow, ConnRow, EngineState, Grade, Snapshot, TweakId, TweakPhase, LONG_HIST_LEN,
};
use crate::sys::{icmp, proc, tables};

struct AppState {
    /// pid -> (create time, path, name) for every pid that has
    /// carried traffic, kept while the process lives. The
    /// create time is half the identity: traffic that arrives
    /// after a process exits is still charged to its app, and
    /// a recycled pid is never charged to its new owner.
    pid_paths: HashMap<u32, (u64, String, String)>,
    /// path -> rate meters + session totals.
    paths: HashMap<String, PathAgg>,
    proc_cache: proc::ProcCache,
    /// Connection first-seen times for age.
    conn_seen: HashMap<ConnKey, Instant>,
    /// Last connection scan, republished every tick (shared, so a
    /// republish costs a pointer copy).
    conns: Arc<Vec<ConnRow>>,
    lost_events: bool,
    loss_watch: LossWatch,
    /// Same watch for the host-name session's pool; its
    /// warning half is unused (diagnostics carry the
    /// dropped counts), only the growth ask matters.
    names_watch: LossWatch,
    /// Monotonic second of the last ETW loss poll; the
    /// cadence is time-based (core::loss::poll_due), so
    /// hiding to the tray cannot stretch it.
    last_loss_poll: Option<f64>,
    started: Instant,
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
    /// Last history-sample boundary (500 ms grid).
    last_hist: Instant,
    /// When the counters were last drained: a newly seen
    /// app's meters start here at zero, so the bytes that
    /// made it appear form its first measured interval.
    last_drain: Instant,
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
    /// Six minutes of total-rate samples, oldest first; the
    /// sparkline is its tail, so one deque serves both views.
    long_hist: RateHist,
}

impl PathAgg {
    fn new(name: String, since: Instant) -> Self {
        Self {
            down: RateMeter::born(since),
            up: RateMeter::born(since),
            session_down: 0,
            session_up: 0,
            pids: Vec::new(),
            name,
            last_active: Instant::now(),
            long_hist: RateHist::new(LONG_HIST_LEN),
        }
    }
}

/// Most per-app aggregates kept for a session. Each carries
/// a 720-sample history, and every app that ever moved a
/// byte used to keep one until Airo closed: a long session
/// (or a churn of short-lived processes) grew the list —
/// and the icon cache that follows it — without bound.
/// 1024 is far past any real app list; past it, the
/// least-recently-active unruled, idle apps go first.
const MAX_PATH_AGGS: usize = 1024;

/// Bound the aggregate table to `cap`, evicting the
/// least-recently-active apps that have no saved rule, no
/// live process, no open link and zero current rate. Ruled
/// and active apps are never evicted, so a table of only
/// those stays over the cap rather than losing a rule's
/// row or a running app's totals. An evicted app that moves
/// bytes again simply starts a fresh aggregate (its daily
/// usage history is kept separately and is untouched).
/// Returns how many were evicted.
fn bound_paths(
    paths: &mut HashMap<String, PathAgg>,
    ruled: &HashSet<&String>,
    links: &HashMap<String, usize>,
    cap: usize,
) -> usize {
    if paths.len() <= cap {
        return 0;
    }
    let excess = paths.len() - cap;
    let mut idle: Vec<(Instant, String)> = paths
        .iter()
        .filter(|(path, agg)| {
            !ruled.contains(*path)
                && agg.pids.is_empty()
                && links.get(*path).copied().unwrap_or(0) == 0
                && agg.down.value() == 0.0
                && agg.up.value() == 0.0
        })
        .map(|(path, agg)| (agg.last_active, path.clone()))
        .collect();
    // Least-recently-active first; path breaks ties so the
    // choice is deterministic.
    idle.sort();
    let mut evicted = 0;
    for (_, path) in idle.into_iter().take(excess) {
        if paths.remove(&path).is_some() {
            evicted += 1;
        }
    }
    evicted
}

type ConnKey = (u32, u8, [u8; 16], u16, [u8; 16], u16);

/// Whether the socket scan runs now: the 2 s cadence, or
/// an engine rescan ask (a packet for a port no table
/// claimed) once 200 ms have passed since the last scan.
/// The floor bounds scan cost under an unknown-port
/// flood; 200 ms is ten times tighter than the cadence a
/// new flow used to wait out unshaped.
fn ports_scan_due(since_last: Duration, wanted: bool) -> bool {
    since_last >= Duration::from_secs(2) || (wanted && since_last >= Duration::from_millis(200))
}

/// The engine's fallback key for one socket row, normalized
/// the way the engine normalizes packet addresses: an
/// IPv4-mapped IPv6 socket (dual-stack listener, mapped
/// local address) must claim the plain IPv4 key, or packets
/// for it -- unmapped at lookup -- never match the claim and
/// fall through to another app's wildcard or no cap at all.
fn sock_key(proto: u8, v6: bool, local: [u8; 16], lport: u16) -> crate::sys::engine::SockKey {
    let (v6, local) = pkt::unmapped(v6, local);
    (proto, v6, local, lport)
}

/// Connections + engine port fallback. The scan result
/// lives in state and is republished on every tick;
/// rebuilding it empty between scans made the
/// Connections view blink on and off. Extracted so the
/// sampler's sleep can run it the moment the engine asks
/// for a rescan, without a whole tick.
fn scan_sockets(app: &Arc<App>, st: &mut AppState, now: Instant, wanted: bool) {
    if ports_scan_due(st.last_conns.elapsed(), wanted) {
        st.last_conns = Instant::now();
        let mut conns: Vec<ConnRow> = Vec::new();
        let mut links: HashMap<String, usize> = HashMap::new();
        // A failed socket-table read keeps the previous
        // scan whole — port map, connections, links.
        // Publishing the empty map a failure used to
        // produce wiped engine attribution for a cycle:
        // capped and blocked apps passed unshaped until
        // the next scan landed.
        if let Some(socks) = tables::sockets_checked() {
            let mut portmap: HashMap<
                crate::sys::engine::SockKey,
                Option<crate::sys::engine::AppKey>,
            > = HashMap::new();
            let mut interned: HashMap<String, crate::sys::engine::AppKey> = HashMap::new();
            let mut seen_now: HashSet<ConnKey> = HashSet::new();
            let mut socket_pids: HashSet<u32> = HashSet::new();
            for s in &socks {
                // A TIME_WAIT row is kernel state left after
                // the socket closed, reported with pid 0
                // because it belongs to nobody. Treating it
                // as an unidentified live socket poisoned its
                // exact address:port for the minutes it
                // lingers, so a live connection reusing that
                // local port (or a wildcard claim on it)
                // attributed to neither app. It claims
                // nothing; a live endpoint whose owner is
                // merely unavailable still poisons below.
                if attrib::socket_claim(s.proto, s.state, s.pid) == attrib::SocketClaim::Ownerless {
                    continue;
                }
                let id = match st.proc_cache.get(s.pid) {
                    Some(i) => i,
                    None => {
                        // The socket is real even when its owner
                        // cannot be named. Skipping it left the
                        // exact key absent, so lookup fell through
                        // to another app's wildcard claim on the
                        // same port and shaped this app's packets
                        // by that app's rule.
                        attrib::claim_unresolved_port(
                            &mut portmap,
                            sock_key(s.proto, s.v6, s.local, s.lport),
                        );
                        continue;
                    }
                };
                socket_pids.insert(s.pid);
                *links.entry(id.path.clone()).or_insert(0) += 1;
                let key = sock_key(s.proto, s.v6, s.local, s.lport);
                let app_key = interned
                    .entry(id.path.clone())
                    .or_insert_with(|| Arc::from(id.path.as_str()))
                    .clone();
                // Two apps can share one local address:port
                // (SO_REUSEADDR); first-listed must not win
                // the whole port.
                attrib::claim_port(&mut portmap, key, app_key);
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
                crate::core::fmt::cmp_lower(&a.app, &b.app)
                    .then(b.age_secs.cmp(&a.age_secs))
                    .then(a.remote_ip.cmp(&b.remote_ip))
                    .then(a.remote_port.cmp(&b.remote_port))
            });
            let conns = crate::model::cap_fair(conns, 1000, |c| &c.path);
            app.engine.publish_ports(Arc::new(portmap));
            st.conns = Arc::new(conns);
            st.links = links;
            st.socket_pids = socket_pids;
        }
    }
}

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
        loss_watch: LossWatch::default(),
        names_watch: LossWatch::with_pool(
            crate::core::loss::NAMES_START_BUFFERS,
            crate::core::loss::NAMES_MAX_BUFFERS,
        ),
        last_loss_poll: None,
        started: Instant::now(),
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
        last_hist: Instant::now() - Duration::from_millis(500),
        last_drain: Instant::now(),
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
            // Borrow the record to decide; cloning it up front
            // copied path and name per pid per tick even when
            // the live process made the record irrelevant, and
            // re-inserting it copied them again over themselves.
            let current = st.proc_cache.get(pid);
            let verdict = attrib::charge(
                st.pid_paths.get(&pid).map(|(c, p, _)| (*c, p.as_str())),
                current.as_ref().map(|id| (id.created, id.path.as_str())),
            );
            let (path, name) = match verdict {
                attrib::Charge::Current => {
                    let id = current.expect("charge Current implies a process");
                    attrib::record_pid(&mut st.pid_paths, pid, id.created, &id.path, &id.name);
                    (id.path, id.name)
                }
                attrib::Charge::Known => {
                    let (_, path, name) = st
                        .pid_paths
                        .get(&pid)
                        .expect("charge Known implies a record");
                    (path.clone(), name.clone()) // exited: still its app's bytes
                }
                attrib::Charge::Ambiguous => {
                    // The pid changed hands mid-interval; the
                    // wire totals above already count these
                    // bytes, but no app can honestly claim
                    // them. Track the new owner from here on.
                    let id = current.expect("charge Ambiguous implies a process");
                    attrib::record_pid(&mut st.pid_paths, pid, id.created, &id.path, &id.name);
                    continue;
                }
                attrib::Charge::Unknown => continue,
            };
            // entry(path.clone()) allocated the key on every
            // drain even when the app was already tracked, and
            // the name was re-cloned over itself; both happen
            // per pid per tick, so only pay on a real change.
            if !st.paths.contains_key(&path) {
                st.paths
                    .insert(path.clone(), PathAgg::new(name.clone(), st.last_drain));
            }
            let agg = st.paths.get_mut(&path).expect("just ensured present");
            if agg.name != name {
                agg.name = name.clone();
            }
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
        st.last_drain = now;
        let total_down = st.wire_down.feed(now, st.session_wire.0);
        let total_up = st.wire_up.feed(now, st.session_wire.1);
        app.load_bps
            .store((total_down + total_up).to_bits(), Ordering::Relaxed);

        // 2. Live processes per app. A pid leaves once the
        // process is gone (the cache re-verifies every 10 s).
        let pids: Vec<u32> = st.pid_paths.keys().copied().collect();
        for pid in pids {
            match st.proc_cache.get(pid) {
                None => {
                    st.pid_paths.remove(&pid);
                }
                Some(id) => {
                    // A reused pid belongs to its new process,
                    // even when the same app restarted on it.
                    if st
                        .pid_paths
                        .get(&pid)
                        .map(|(c, p, _)| *c != id.created || p != &id.path)
                        .unwrap_or(false)
                    {
                        st.pid_paths.insert(pid, (id.created, id.path, id.name));
                    }
                }
            }
        }
        for agg in st.paths.values_mut() {
            agg.pids.clear();
        }
        for (&pid, (_, path, _)) in &st.pid_paths {
            if let Some(agg) = st.paths.get_mut(path) {
                agg.pids.push(pid);
            }
        }
        // Every meter is fed every tick, so an app that went
        // quiet or exited decays to zero instead of freezing at
        // its last speed.
        // History is one sample per 500 ms of real time. A
        // hidden 2 s tick owes four samples, not one, or the
        // graphs silently stretch. The boundary advances by
        // whole steps so the remainder is never lost; after a
        // long sleep the cap ages old samples out instead of
        // replaying hours.
        let due = samples_due(now.duration_since(st.last_hist).as_secs_f64()).min(LONG_HIST_LEN);
        if due > 0 {
            st.last_hist += Duration::from_millis(500 * due as u64);
            if now.duration_since(st.last_hist) >= Duration::from_secs(1) {
                st.last_hist = now;
            }
        }
        for agg in st.paths.values_mut() {
            agg.pids.sort_unstable();
            if !agg.pids.is_empty() {
                agg.last_active = now;
            }
            agg.down.feed(now, agg.session_down);
            agg.up.feed(now, agg.session_up);
            let total = (agg.down.value() + agg.up.value()) as f32;
            agg.long_hist.push_ramp(total, due);
        }
        // Session totals are cumulative for the whole run: an
        // app that moved bytes keeps its aggregate (and its
        // total) even after it exits. Only silent, zero-byte
        // entries age out here; the table as a whole is
        // bounded below, once the ruled set is known.
        st.paths.retain(|_, a| {
            a.session_down + a.session_up > 0 || a.last_active.elapsed() < Duration::from_secs(60)
        });
        if tick.is_multiple_of(20) {
            let mut live: HashSet<u32> = st.pid_paths.keys().copied().collect();
            live.extend(st.socket_pids.iter().copied());
            st.proc_cache.prune(&live);
        }

        // 3. Adapters every 5 s. A failed read keeps the
        // previous address class: publishing the empty class
        // a failure used to produce classified every physical
        // address as tunnel traffic until the next scan.
        if st.last_adapters.elapsed() >= Duration::from_secs(5) {
            st.last_adapters = Instant::now();
            if let Some(adapters) = tables::adapters_checked() {
                app.traffic.set_class(tables::ip_class(&adapters));
            }
        }

        // 4. Connections + engine port fallback (2 s
        // cadence, or at once when the engine asked).
        scan_sockets(&app, &mut st, now, app.engine.take_ports_want());

        // 5. Rules and focus. Schedules lay over the manual rules
        // for this local minute, so what the rows show and what
        // the engine runs are the same effective set.
        // Captured before the rules read: a manual Block
        // landing after this must not be undone by this
        // tick's publish (see engine::publish_block).
        let seen_block_version = app.engine.block_version();
        let rules = crate::sys::lock(&app.state).tick_rules();
        let engine_state = crate::sys::lock(&app.engine.state).clone();
        let engine_running = matches!(engine_state, EngineState::Running);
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
                    .unwrap_or_else(|| {
                        sc.path
                            .rsplit(['\\', '/'])
                            .next()
                            .unwrap_or(&sc.path)
                            .to_string()
                    });
                sched_active.push((name, sc.mode));
            }
        }

        // Opt-in auto-boost: while a game is the foreground app
        // it is boosted as an overlay on the effective modes,
        // exactly like a schedule. It never writes a saved rule,
        // so it can never replace or delete one the user set,
        // and turning it off (or quitting) leaves nothing behind.
        // A manual or schedule rule for the game always wins.
        // The app auto-boost is holding at Boost, so its row
        // can say so: the overlay laid Boost over the manual
        // rule, or a manual Boost is already there and the
        // overlay would keep holding it if that rule were
        // clicked away. A manual or schedule Limit wins and
        // the overlay holds nothing.
        let mut autoboosted: Option<String> = None;
        if rules.settings.autoboost {
            let fg = foreground_path(&mut st.proc_cache, &mut st.last_fg, &|p| {
                st.paths.get(p).is_some_and(|a| !a.pids.is_empty())
            });
            if let Some(g) = fg.as_deref().filter(|p| game::is_game(p)) {
                if !rules.blocked.contains_key(g)
                    && matches!(eff_modes.get(g), None | Some(Mode::Boost))
                {
                    eff_modes.entry(g.to_string()).or_insert(Mode::Boost);
                    autoboosted = Some(g.to_string());
                }
            }
        }

        // Apps with a saved rule stay listed even while they
        // are not running, so a blocked app can always be
        // unblocked (it used to vanish a minute after it went
        // quiet, and only "Remove all rules" could free it).
        // The set is built before the rows so the aggregate
        // bound can spare every ruled app.
        let ruled: HashSet<&String> = rules
            .modes
            .keys()
            .chain(rules.blocked.keys())
            .chain(rules.schedules.iter().map(|s| &s.path))
            .chain(rules.limits.keys())
            .collect();
        bound_paths(&mut st.paths, &ruled, &st.links, MAX_PATH_AGGS);
        let unenforced = crate::sys::lock(&app.unenforced_blocks).clone();
        let mut apps: Vec<AppRow> = Vec::with_capacity(st.paths.len());
        for (path, agg) in &mut st.paths {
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
                limit_kb: rules
                    .limits
                    .get(path)
                    .copied()
                    .unwrap_or(rules.settings.limit_kb),
                running: !agg.pids.is_empty(),
                focus_share: None,
                long_hist: agg.long_hist.snapshot(),
                scheduled: sched::firing(&rules.schedules, path, weekday, minute).map(|s| s.mode),
                autoboosted: autoboosted.as_deref() == Some(path.as_str()),
            });
        }

        for path in &ruled {
            if !st.paths.contains_key(*path) {
                apps.push(AppRow {
                    path: (*path).clone(),
                    name: path.rsplit(['\\', '/']).next().unwrap_or(path).to_string(),
                    down: 0.0,
                    up: 0.0,
                    session_down: 0,
                    session_up: 0,
                    links: 0,
                    mode: eff_modes.get(*path).copied().unwrap_or(Mode::Free),
                    blocked: rules.blocked.contains_key(*path),
                    block_live: !unenforced.contains(*path),
                    manual_mode: rules.modes.get(*path).copied().unwrap_or(Mode::Free),
                    limit_kb: rules
                        .limits
                        .get(*path)
                        .copied()
                        .unwrap_or(rules.settings.limit_kb),
                    running: false,
                    focus_share: None,
                    long_hist: Arc::default(),
                    scheduled: sched::firing(&rules.schedules, path, weekday, minute)
                        .map(|s| s.mode),
                    autoboosted: autoboosted.as_deref() == Some(path.as_str()),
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
            let boosted: Vec<String> = apps
                .iter()
                .filter(|a| a.mode == Mode::Boost)
                .map(|a| a.path.clone())
                .collect();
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
            // The engine enforces a cap per direction (one
            // pacer each way at the full cap), so the budget
            // being split is a per-direction budget: demand
            // is the busier direction, not down+up. Splitting
            // the total and enforcing it each way handed the
            // background twice the Focus budget.
            let demands: Vec<u64> = bg.iter().map(|a| a.down.max(a.up) as u64).collect();
            // Quantized to small steps: raw shares move every tick,
            // and every move republishes the policy and rebuilds
            // the engine's rule map for a difference nobody can
            // feel. The step shrinks when there are more apps
            // than steps, so no background app quantizes to a
            // zero share and slips out of Focus uncapped.
            let raw = shape::split_budget(&demands, budget);
            let shares = shape::quantize_shares(&raw, budget);
            for (a, share) in bg.iter().zip(shares) {
                caps_extra.push((a.path.clone(), share));
            }
            // Publish for the Guard, in the same per-direction
            // terms as the budget it is compared against.
            let load: f64 = bg.iter().map(|a| a.down.max(a.up)).sum();
            *crate::sys::lock(&app.guard_input) = GuardInput {
                focus_on: true,
                budget_bps: budget,
                load_bps: load,
            };
            for a in &mut apps {
                if let Some((_, c)) = caps_extra.iter().find(|(p, _)| *p == a.path) {
                    a.focus_share = Some(*c);
                }
            }
        } else {
            *crate::sys::lock(&app.guard_input) = GuardInput::default();
        }
        let blocked_all: Vec<String> = rules.blocked.keys().cloned().collect();
        let policy = crate::core::policy::build_modes(
            &eff_modes,
            &rules.limits,
            rules.settings.limit_kb,
            &caps_extra,
            &blocked_all,
        );
        app.engine
            .publish_if_block_version(policy.clone(), seen_block_version);
        // Drift check, every few seconds: the saved rules against
        // the policy the running session actually built its rules
        // from — comparing against the desired policy would be a
        // tautology that can never catch a stale session.
        if st.last_drift.elapsed() >= Duration::from_secs(3) {
            st.last_drift = Instant::now();
            let applied = crate::sys::lock(&app.engine.applied).clone();
            st.drift = match &applied {
                Some(live) => diag::drift(
                    &eff_modes,
                    &blocked_all,
                    // The desired caps as built for the engine,
                    // amounts included: Focus shares alone would
                    // leave a stale manual Limit rate unchecked.
                    &policy.caps,
                    live,
                    engine_ok && matches!(engine_state, EngineState::Running),
                ),
                None => Vec::new(),
            };
        }

        // 6. App priority tweak follows the boosted set. Never
        // wait on the Tweaks lock: a tweak in progress holds it
        // for seconds.
        if tick.is_multiple_of(4) {
            let tweak_rows = crate::sys::lock(&app.tweak_rows).clone();
            let on = tweak_rows
                .iter()
                .any(|r| r.id == TweakId::AppPriority && r.phase == TweakPhase::On);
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
                // Re-check under the lock: shutdown restore
                // may have run while the boosted set computed;
                // never re-raise priority after it.
                if !app.stop.load(std::sync::atomic::Ordering::Relaxed) {
                    t.sync_priority(on, &boosted);
                }
            }
        }

        // 7. Icons for new apps (this thread, never the UI). The
        // map owns its handles; past its bound, icons of apps no
        // longer listed are destroyed. The UI holds this lock for
        // the whole paint, so no handle dies mid-draw.
        {
            let missing: Vec<String> = {
                let cache = crate::sys::lock(&app.icons);
                apps.iter()
                    .filter(|a| !cache.contains_key(&a.path))
                    .map(|a| a.path.clone())
                    .collect()
            };
            let fresh: Vec<(String, usize)> = missing
                .into_iter()
                .map(|p| {
                    let h = proc::extract_icon(&p) as usize;
                    (p, h)
                })
                .collect();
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
        if st.last_usage_save.elapsed() >= Duration::from_secs(60)
            && !app
                .shutdown_sealed
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            st.last_usage_save = Instant::now();
            let today = usage::local_day(unix_now(), tz_offset_min);
            let mut u = crate::sys::lock(&app.usage);
            u.trim(today);
            let text = usage::serialize(&u);
            drop(u);
            if let Err(e) = crate::sys::persist::save_usage(&app.store, &text) {
                app.store.log_line(&format!("usage save failed: {e}"));
            }
        }

        // 8. Publish the snapshot: built off-lock, then swapped in
        // as one Arc, so readers clone a pointer, not the data.
        let loss_now = st.started.elapsed().as_secs_f64();
        if crate::core::loss::poll_due(st.last_loss_poll, loss_now) {
            st.last_loss_poll = Some(loss_now);
            // The ETW loss counters are cumulative for the
            // session; warn on recent increases only, or one
            // bad moment banners the window forever.
            let now = loss_now;
            let (warn, grow) = st.loss_watch.observe(now, app.traffic.loss());
            st.lost_events = warn;
            // Loss still climbing: raise the pool ceiling so
            // the next burst has somewhere to go, instead of
            // only warning about the last one.
            if let Some(max) = grow {
                if !app.traffic.grow_pool(max) {
                    st.loss_watch.grow_failed();
                }
            }
            // The host-name session drops lookups the same
            // way under a burst; grow its pool too instead
            // of only reporting the loss in diagnostics.
            let (_, grow) = st.names_watch.observe(now, app.names.reading());
            if let Some(max) = grow {
                if !app.names.grow_pool(max) {
                    st.names_watch.grow_failed();
                }
            }
        }
        let (today_bytes, month_bytes) = {
            let u = crate::sys::lock(&app.usage);
            let today = usage::local_day(unix_now(), tz_offset_min);
            (
                u.days
                    .iter()
                    .find(|d| d.day == today)
                    .map(|d| d.total())
                    .unwrap_or(0),
                u.month_total(today),
            )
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
            profiles: rules.profile_names,
            active_profile: rules.settings.profile.clone(),
            schedules_active: sched_active,
            schedules: rules.schedules,
            autoboost: rules.settings.autoboost,
            tz_offset_min,
            budget_mb: rules.settings.budget_mb,
        };
        *crate::sys::lock(&app.snap) = Arc::new(snap);

        let elapsed = t0.elapsed();
        // Hidden ticks stretch to 2 s only while nothing
        // is being shaped: with the engine running, a
        // rule change (or a manual Block the publish hook
        // has not covered, e.g. a schedule flip) waited
        // that whole window in the tray. 500 ms while
        // running costs the same tick the visible window
        // already pays, and only while traffic is shaped.
        let period = if visible || engine_running {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        if elapsed < period {
            // Sleep in slices so an engine rescan ask (a
            // packet for an unclaimed port) runs the
            // socket scan at once instead of at the next
            // tick; the scan's own 200 ms floor bounds it.
            let deadline = Instant::now() + (period - elapsed);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || app.stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(25)));
                if app.engine.ports_want.load(Ordering::Acquire) {
                    scan_sockets(&app, &mut st, Instant::now(), app.engine.take_ports_want());
                }
            }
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
fn foreground_path(
    cache: &mut proc::ProcCache,
    last: &mut Option<String>,
    alive: &dyn Fn(&str) -> bool,
) -> Option<String> {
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
        None => {
            // No echo handle at all: nothing will ever
            // answer, so the view must not sit on "waiting
            // for replies" — mark the reply clock long past
            // waiting and let it say no replies.
            let mut lat = crate::sys::lock(&app.latency);
            lat.ever_answered = false;
            lat.since_reply_secs = 60.0;
            return;
        }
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
    // When each reflector last answered, so its ping average
    // can weight by real elapsed time, not per answer.
    let mut last_answer: [Option<Instant>; N] = [None; N];
    let mut jitter: [Option<f32>; N] = [None; N];
    let mut ring: VecDeque<(f64, Option<f32>, bool)> = VecDeque::with_capacity(RING_LEN);
    // Recent probe outcomes for loss: (monotonic second,
    // answered). Stamped, because a timeout stretches the
    // probe cycle and a plain count stretched the minute
    // with it.
    let mut outcomes: VecDeque<(f64, bool)> = VecDeque::new();
    let mut guard = guard::Guard::new();
    let epoch = Instant::now();
    let mut last_guard = Instant::now();
    let mut gateway: Option<f32> = None;
    // When a test server last answered, or when probing
    // (re)started: the view's "waiting for replies" is
    // only honest for the first seconds of this clock.
    let mut last_ok = Instant::now();
    let mut ever_answered = false;
    let mut last_probe: Option<Instant> = None;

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
        // Probing pauses while hidden with the engine off (and
        // across sleep). Statistics from before the pause
        // describe a different network by the time it ends:
        // start fresh instead of mixing the two — jitter would
        // compare against a pre-pause sample, loss would report
        // the old minute, and the graph would show hours-old
        // samples as the last two minutes.
        if last_probe
            .map(|t| probe_gap_is_stale(t.elapsed().as_secs_f64()))
            .unwrap_or(false)
        {
            active = [0, 1, 2];
            rr = 0;
            ewma = [0.0; N];
            baseline = [0.0; N];
            samples = [0; N];
            misses = [0; N];
            last_rtt = [None; N];
            last_answer = [None; N];
            jitter = [None; N];
            ring.clear();
            outcomes.clear();
            gateway = None;
            // The Guard too: its multiplier and bloat ring
            // describe the pre-pause network, and a cut earned
            // there must not throttle the background on a
            // network it has never measured.
            guard = guard::Guard::new();
            last_guard = Instant::now();
            // The reply clock too: answers from before the
            // pause say nothing about this network, and the
            // view gets its honest waiting seconds again.
            last_ok = Instant::now();
            ever_answered = false;
        }
        last_probe = Some(Instant::now());
        let gi = crate::sys::lock(&app.guard_input).clone();
        let load = f64::from_bits(app.load_bps.load(Ordering::Relaxed));
        let loaded = load > LOADED_BPS || gi.load_bps > 5000.0;

        let idx = active[rr % active.len()];
        rr += 1;
        let rtt = echo.ping(icmp::REFLECTORS[idx]);
        let now_secs = epoch.elapsed().as_secs_f64();
        outcomes.push_back((now_secs, rtt.is_some()));
        while outcomes
            .front()
            .is_some_and(|(at, _)| *at <= now_secs - LOSS_WINDOW_SECS)
        {
            outcomes.pop_front();
        }
        match rtt {
            Some(ms) => {
                last_ok = Instant::now();
                ever_answered = true;
                misses[idx] = 0;
                samples[idx] += 1;
                // Weighted by the real gap since this
                // reflector's last answer: probes block for
                // their round trip, so answers space out
                // exactly when the line slows, and a fixed
                // per-answer weight kept the stale average
                // alive longest then.
                let gap = last_answer[idx]
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);
                ewma[idx] = ping_average_step((samples[idx] > 1).then_some(ewma[idx]), ms, gap);
                last_answer[idx] = Some(Instant::now());
                // Fast fall, slow rise — and no rise at all
                // under load, or the baseline absorbs the
                // queueing delay "added by load" reports.
                baseline[idx] = baseline_step(samples[idx], baseline[idx], ms, loaded);
                if let Some(prev) = last_rtt[idx] {
                    // RFC 3550 style: smoothed |D| between
                    // consecutive samples of the same path.
                    jitter[idx] = Some(jitter_step(jitter[idx], (ms - prev).abs()));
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
                            last_answer[spare] = None;
                            jitter[spare] = None;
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
            .min_by(|&a, &b| {
                baseline[a]
                    .partial_cmp(&baseline[b])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        let (now_ms, idle_ms, jit) = match primary {
            Some(p) => (ewma[p], baseline[p], jitter[p].unwrap_or(0.0)),
            None => (0.0, 0.0, 0.0),
        };
        // The graph sample, on the primary's scale.
        let shown = match (rtt, primary) {
            (Some(ms), Some(p)) if samples[idx] > 0 => {
                Some((ms - baseline[idx] + baseline[p]).max(0.1))
            }
            (Some(ms), _) => Some(ms),
            (None, _) => None,
        };
        ring.push_back((now_secs, shown, loaded));
        // Two minutes of real time, not a probe count: a
        // timeout stretches the cycle to about 1.4 s, so a
        // count-only ring showed seven minutes under a
        // "LAST 2 MINUTES" heading exactly when it mattered.
        while ring
            .front()
            .is_some_and(|(at, _, _)| *at <= now_secs - crate::core::rate::LATENCY_WINDOW_SECS)
        {
            ring.pop_front();
        }
        while ring.len() > RING_LEN {
            ring.pop_front();
        }
        let extra = (now_ms - idle_ms).max(0.0);
        let probe_alive = primary.is_some() && last_ok.elapsed() < Duration::from_secs(10);
        let loss_pct = probe_loss_pct(outcomes.iter().copied(), epoch.elapsed().as_secs_f64());

        let guard_on = crate::sys::lock(&app.state).settings.guard;
        if last_guard.elapsed() >= Duration::from_secs(1) {
            last_guard = Instant::now();
            guard.eval(&guard::Sample {
                now_ms: epoch.elapsed().as_millis() as u64,
                extra: if probe_alive { Some(extra) } else { None },
                load: if gi.budget_bps > 0 {
                    (gi.load_bps / gi.budget_bps as f64) as f32
                } else {
                    0.0
                },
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
        lat.ever_answered = ever_answered;
        lat.since_reply_secs = last_ok.elapsed().as_secs_f32();
        lat.guard_on = guard_on;
        drop(lat);
        std::thread::sleep(icmp::PROBE_INTERVAL);
    }
}

const RING_LEN: usize = crate::model::LATENCY_RING;
/// Total traffic above this marks a probe as "under load".
const LOADED_BPS: f64 = 64_000.0;

#[cfg(test)]
mod tests {
    use super::*;

    fn agg_at(base: Instant, idle_secs: u64) -> PathAgg {
        let mut agg = PathAgg::new("app".into(), base);
        agg.last_active = base - Duration::from_secs(idle_secs);
        agg.session_down = 100;
        agg
    }

    #[test]
    fn ports_scan_due_cadence_and_ask_floor_exactly() {
        assert!(!ports_scan_due(Duration::from_millis(199), true));
        assert!(ports_scan_due(Duration::from_millis(200), true));
        assert!(!ports_scan_due(Duration::from_millis(1999), false));
        assert!(ports_scan_due(Duration::from_secs(2), false));
        assert!(ports_scan_due(Duration::from_secs(2), true));
        assert!(!ports_scan_due(Duration::ZERO, true));
    }

    #[test]
    fn mapped_v6_socket_claims_the_ipv4_key() {
        // Dual-stack socket row: local ::ffff:192.168.1.5.
        let mut mapped = [0u8; 16];
        mapped[10] = 0xff;
        mapped[11] = 0xff;
        mapped[12..].copy_from_slice(&[192, 168, 1, 5]);
        let mut v4 = [0u8; 16];
        v4[..4].copy_from_slice(&[192, 168, 1, 5]);
        // The claim/poison key is exactly the key the engine
        // builds from the packet's unmapped local address.
        assert_eq!(sock_key(6, true, mapped, 51000), (6, false, v4, 51000));
        assert_eq!(sock_key(17, true, mapped, 53), (17, false, v4, 53));
        // Plain v4 and real v6 rows pass through untouched.
        assert_eq!(sock_key(6, false, v4, 51000), (6, false, v4, 51000));
        let mut v6 = [0u8; 16];
        v6[0] = 0x20;
        v6[15] = 1;
        assert_eq!(sock_key(6, true, v6, 51000), (6, true, v6, 51000));
        // A mapped wildcard claims the v4 wildcard.
        let mut wild = [0u8; 16];
        wild[10] = 0xff;
        wild[11] = 0xff;
        assert_eq!(sock_key(6, true, wild, 8080), (6, false, [0; 16], 8080));
    }

    #[test]
    fn bound_paths_evicts_least_recently_active_idle_unruled_exactly() {
        let base = Instant::now();
        let ruled_owned = ["c:\\ruled.exe".to_string()];
        let ruled: HashSet<&String> = ruled_owned.iter().collect();
        let mut links: HashMap<String, usize> = HashMap::new();
        links.insert("c:\\linked.exe".into(), 2);
        let mut paths: HashMap<String, PathAgg> = HashMap::new();
        // Protected, however old: ruled, running, linked,
        // and currently moving bytes.
        paths.insert("c:\\ruled.exe".into(), agg_at(base, 900));
        let mut running = agg_at(base, 800);
        running.pids.push(42);
        paths.insert("c:\\running.exe".into(), running);
        paths.insert("c:\\linked.exe".into(), agg_at(base, 700));
        let mut moving = agg_at(base, 600);
        moving.down.feed(base + Duration::from_secs(1), 1_000);
        assert!(moving.down.value() > 0.0);
        paths.insert("c:\\moving.exe".into(), moving);
        // Idle and unruled, oldest to newest.
        paths.insert("c:\\idle1.exe".into(), agg_at(base, 500));
        paths.insert("c:\\idle2.exe".into(), agg_at(base, 400));
        paths.insert("c:\\idle3.exe".into(), agg_at(base, 300));
        assert_eq!(paths.len(), 7);
        // Cap 5: exactly the two oldest idle apps go.
        assert_eq!(bound_paths(&mut paths, &ruled, &links, 5), 2);
        let mut kept: Vec<&String> = paths.keys().collect();
        kept.sort();
        assert_eq!(
            kept,
            vec![
                "c:\\idle3.exe",
                "c:\\linked.exe",
                "c:\\moving.exe",
                "c:\\ruled.exe",
                "c:\\running.exe",
            ]
        );
        // At the cap nothing moves; under it nothing moves.
        assert_eq!(bound_paths(&mut paths, &ruled, &links, 5), 0);
        assert_eq!(bound_paths(&mut paths, &ruled, &links, 1024), 0);
        assert_eq!(paths.len(), 5);
        // Only protected apps over a smaller cap: the last
        // idle app goes, then the bound stops rather than
        // evicting a ruled or active app.
        assert_eq!(bound_paths(&mut paths, &ruled, &links, 2), 1);
        assert_eq!(paths.len(), 4);
        assert!(paths.contains_key("c:\\ruled.exe"));
        assert!(paths.contains_key("c:\\running.exe"));
        assert!(paths.contains_key("c:\\linked.exe"));
        assert!(paths.contains_key("c:\\moving.exe"));
    }
}
