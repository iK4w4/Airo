//! The shared picture of the machine, published by worker
//! threads and read by the UI. Plain data, no OS types.

use crate::core::fmt::cmp_lower;
use crate::core::settings::{Mode, SortKey};

/// Sparkline history length: 48 ticks at 500 ms = 24 seconds.
pub const HIST_LEN: usize = 48;

/// Latency graph history cap, in probes. The window itself
/// is two minutes of real time (samples are stamped and
/// pruned by age); this only bounds the count.
pub const LATENCY_RING: usize = 300;

/// Longer per-app history for the detail view: 720 ticks at
/// 500 ms = six minutes.
pub const LONG_HIST_LEN: usize = 720;

#[derive(Clone, Debug)]
pub struct AppRow {
    pub path: String,
    pub name: String,
    pub down: f64,
    pub up: f64,
    pub session_down: u64,
    pub session_up: u64,
    pub links: usize,
    pub mode: Mode,
    pub blocked: bool,
    /// The firewall filter is actually in force. False means
    /// the Block rule is saved but Windows refused it for now;
    /// Airo retries on its own and the row must not read as
    /// plain Blocked.
    pub block_live: bool,
    /// The rule the user set by hand, before schedules and
    /// auto-boost lay over it. Buttons toggle this; `mode` is
    /// what is effective. Confusing the two made a schedule's
    /// Boost button claim "click to stop" and stop nothing.
    pub manual_mode: Mode,
    /// This app's Limit rate in KB/s (its own, or the shared
    /// toolbar rate when it has none).
    pub limit_kb: u32,
    /// At least one of the app's processes is alive.
    pub running: bool,
    /// Auto cap from Focus, bytes/sec, when one applies.
    pub focus_share: Option<u64>,
    /// Total rate samples, bytes/sec, oldest first, one per
    /// 500 ms: six minutes for the detail view, whose last
    /// HIST_LEN samples are the row's sparkline (see hist()).
    pub long_hist: std::sync::Arc<[f32]>,
    /// A schedule is deciding this app's mode right now, and
    /// which one, so the row can say so.
    pub scheduled: Option<Mode>,
    /// Auto-boost is holding this app at Boost: it laid the
    /// Boost over the manual rule, or would keep holding it
    /// if the manual Boost were clicked away. Either way a
    /// click on Boost only toggles the manual rule, so the
    /// row must not promise "click to stop".
    pub autoboosted: bool,
}

impl AppRow {
    /// The row's sparkline: the newest HIST_LEN samples of
    /// long_hist. One stored history, not two copies of the
    /// same samples pushed side by side.
    pub fn hist(&self) -> &[f32] {
        let skip = self.long_hist.len().saturating_sub(HIST_LEN);
        &self.long_hist[skip..]
    }

    /// A real program file (rules can apply), as opposed to the
    /// "System" pseudo app.
    pub fn is_file(&self) -> bool {
        self.path.contains('\\')
    }

    /// An overlay (schedule or auto-boost) is holding Boost,
    /// so the Boost button gets the outline style, not the
    /// filled manual one: the click toggles the manual rule
    /// and the overlay keeps boosting either way.
    pub fn boost_held(&self) -> bool {
        !self.blocked && (self.scheduled == Some(Mode::Boost) || self.autoboosted)
    }

    /// The Boost button's tooltip, honest about who is
    /// holding Boost. A click only ever toggles the manual
    /// rule, so when a schedule or auto-boost holds Boost
    /// the tip must never promise that clicking stops it —
    /// with a manual Boost under the overlay it removes the
    /// manual rule and the overlay carries on, and without
    /// one it adds a manual rule beside the overlay.
    pub fn boost_tip(&self) -> &'static str {
        let manual = self.manual_mode == Mode::Boost;
        if self.scheduled == Some(Mode::Boost) {
            if manual {
                "Boosted by a schedule and a manual rule. Click removes the manual rule; the schedule keeps boosting."
            } else {
                "Boosted by a schedule. Click to also set a manual Boost rule; edit the schedule to stop it."
            }
        } else if self.autoboosted {
            if manual {
                "Boosted by auto-boost and a manual rule. Click removes the manual rule; auto-boost keeps boosting while the game is in front."
            } else {
                "Boosted by auto-boost while the game is in front. Click to also set a manual Boost rule; turn auto-boost off in the menu to stop it."
            }
        } else if self.mode == Mode::Boost && !self.blocked {
            "Boosted: its traffic goes first and is never slowed. Click to stop."
        } else {
            "Send this app's traffic first and keep Focus from slowing it"
        }
    }

    /// Sort comparison for the Apps table. One pure place, so the
    /// table's ordering logic is host-testable.
    pub fn cmp(a: &AppRow, b: &AppRow, key: SortKey) -> std::cmp::Ordering {
        use std::cmp::Ordering as Ord;
        match key {
            SortKey::Name => cmp_lower(&a.name, &b.name),
            SortKey::Down => a.down.partial_cmp(&b.down).unwrap_or(Ord::Equal),
            SortKey::Up => a.up.partial_cmp(&b.up).unwrap_or(Ord::Equal),
            SortKey::Session => {
                (a.session_down + a.session_up).cmp(&(b.session_down + b.session_up))
            }
            SortKey::Total => (a.down + a.up)
                .partial_cmp(&(b.down + b.up))
                .unwrap_or(Ord::Equal),
        }
    }

    /// The Apps table order: the chosen key, then name, then path,
    /// so equal rows (every idle app at 0 B/s) keep one stable
    /// order instead of reshuffling on every refresh.
    pub fn order(a: &AppRow, b: &AppRow, key: SortKey, desc: bool) -> std::cmp::Ordering {
        let primary = Self::cmp(a, b, key);
        let primary = if desc { primary.reverse() } else { primary };
        primary
            .then_with(|| cmp_lower(&a.name, &b.name))
            .then_with(|| a.path.cmp(&b.path))
    }
}

#[derive(Clone, Debug)]
pub struct ConnRow {
    pub path: String,
    pub app: String,
    pub proto: &'static str,
    /// TCP state in words ("Established"); empty for UDP.
    pub state: &'static str,
    pub remote_ip: String,
    pub remote_name: Option<String>,
    pub remote_port: u16,
    pub age_secs: u64,
}

/// Cap a sorted row list fairly across apps: every app keeps
/// its first row before any app keeps a second (round-robin),
/// so one app with a thousand connections cannot push every
/// alphabetically later app out of the list entirely. Kept
/// rows stay in their original order.
pub fn cap_fair<T>(rows: Vec<T>, cap: usize, key: impl Fn(&T) -> &str) -> Vec<T> {
    if rows.len() <= cap {
        return rows;
    }
    let mut seen: crate::core::hash::FxMap<&str, usize> = crate::core::hash::FxMap::default();
    let mut rank: Vec<usize> = Vec::with_capacity(rows.len());
    for r in &rows {
        let n = seen.entry(key(r)).or_insert(0);
        rank.push(*n);
        *n += 1;
    }
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|&i| (rank[i], i));
    let mut keep = vec![false; rows.len()];
    for &i in order.iter().take(cap) {
        keep[i] = true;
    }
    rows.into_iter()
        .zip(keep)
        .filter_map(|(r, k)| k.then_some(r))
        .collect()
}

/// Hold rows in a remembered order (the Apps list under the
/// pointer): rows in `frozen` keep their places, rows it does
/// not name keep their current order at the end. Positions are
/// resolved once into a map and each row's key is computed
/// once; looking every row up with a linear scan inside
/// `sort_by_key` recomputed that scan on every comparison, so
/// a long list paid a quadratic string search per repaint.
pub fn hold_order<T>(rows: &mut [T], frozen: &[String], key: impl Fn(&T) -> &str) {
    if rows.len() < 2 || frozen.is_empty() {
        return;
    }
    // FxMap: rebuilt per repaint over capped snapshot rows;
    // SipHash was half the cost (see core::hash).
    let mut pos: crate::core::hash::FxMap<&str, usize> =
        crate::core::hash::FxMap::with_capacity_and_hasher(frozen.len(), Default::default());
    for (i, p) in frozen.iter().enumerate() {
        // First occurrence wins, as a linear position() did.
        pos.entry(p.as_str()).or_insert(i);
    }
    rows.sort_by_cached_key(|r| pos.get(key(r)).copied().unwrap_or(usize::MAX));
}

/// Remember `paths` as the held order, reusing the storage
/// already there: an unchanged order costs only the compare,
/// and a changed one rewrites the existing strings in place
/// instead of cloning every path again on every repaint.
pub fn remember_order<T>(frozen: &mut Option<Vec<String>>, rows: &[T], key: impl Fn(&T) -> &str) {
    let held = frozen.get_or_insert_with(Vec::new);
    if held.len() == rows.len() && held.iter().zip(rows).all(|(h, r)| h == key(r)) {
        return;
    }
    for (slot, row) in held.iter_mut().zip(rows) {
        let path = key(row);
        if slot != path {
            slot.clear();
            slot.push_str(path);
        }
    }
    if held.len() > rows.len() {
        held.truncate(rows.len());
    } else {
        let start = held.len();
        held.extend(rows[start..].iter().map(|r| key(r).to_string()));
    }
}

/// Ordered best to worst, so `max` is the worse grade.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Grade {
    APlus,
    A,
    B,
    C,
    D,
    F,
}

impl Grade {
    pub fn label(self) -> &'static str {
        match self {
            Grade::APlus => "A+",
            Grade::A => "A",
            Grade::B => "B",
            Grade::C => "C",
            Grade::D => "D",
            Grade::F => "F",
        }
    }
    pub fn from_extra(extra_ms: f32) -> Self {
        if extra_ms < 5.0 {
            Grade::APlus
        } else if extra_ms < 30.0 {
            Grade::A
        } else if extra_ms < 60.0 {
            Grade::B
        } else if extra_ms < 200.0 {
            Grade::C
        } else if extra_ms < 400.0 {
            Grade::D
        } else {
            Grade::F
        }
    }

    /// Grade for the idle (absolute) ping alone. A quiet
    /// line at 250 ms is not an A line for games, however
    /// little load adds to it.
    pub fn from_idle(idle_ms: f32) -> Self {
        if idle_ms < 20.0 {
            Grade::APlus
        } else if idle_ms < 40.0 {
            Grade::A
        } else if idle_ms < 70.0 {
            Grade::B
        } else if idle_ms < 120.0 {
            Grade::C
        } else if idle_ms < 200.0 {
            Grade::D
        } else {
            Grade::F
        }
    }

    /// The grade the user sees: the worse of what load adds
    /// and where the ping starts. An unknown idle (0, no
    /// baseline yet) grades on the extra alone.
    pub fn from_ping(extra_ms: f32, idle_ms: f32) -> Self {
        if idle_ms > 0.0 {
            Self::from_extra(extra_ms).max(Self::from_idle(idle_ms))
        } else {
            Self::from_extra(extra_ms)
        }
    }
}

#[derive(Clone, Debug)]
pub struct LatencySnap {
    /// Smoothed round-trip to the primary reflector, ms.
    pub now_ms: f32,
    /// Idle baseline, ms.
    pub idle_ms: f32,
    pub extra_ms: f32,
    pub grade: Grade,
    pub loss_pct: f32,
    pub jitter_ms: f32,
    pub gateway_ms: Option<f32>,
    /// Recent samples: (monotonic seconds, rtt ms or None
    /// for timeout, loaded), oldest first, last two minutes.
    pub ring: Vec<(f64, Option<f32>, bool)>,
    pub guard_on: bool,
    pub guard_mult: f32,
    pub probe_alive: bool,
    /// A test server has answered at least once since
    /// probing (re)started. Without it the view cannot
    /// tell "just started, waiting" from "never answered".
    pub ever_answered: bool,
    /// Seconds since the last answer, or since probing
    /// (re)started when nothing has answered yet. Past a
    /// few seconds of this, "waiting for replies" stops
    /// being true and the view says so.
    pub since_reply_secs: f32,
}

impl Default for LatencySnap {
    fn default() -> Self {
        Self {
            now_ms: 0.0,
            idle_ms: 0.0,
            extra_ms: 0.0,
            grade: Grade::APlus,
            loss_pct: 0.0,
            jitter_ms: 0.0,
            gateway_ms: None,
            ring: Vec::new(),
            guard_on: false,
            guard_mult: 1.0,
            probe_alive: false,
            ever_answered: false,
            since_reply_secs: 0.0,
        }
    }
}

impl LatencySnap {
    /// Grade counting the absolute idle ping, not only the
    /// load-added extra the sampler stored in `grade`.
    pub fn effective_grade(&self) -> Grade {
        Grade::from_ping(self.extra_ms, self.idle_ms)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TweakId {
    NicPower,
    IntMod,
    GameDvr,
    PowerPlan,
    AppPriority,
}

pub const TWEAK_IDS: [TweakId; 5] = [
    TweakId::NicPower,
    TweakId::IntMod,
    TweakId::GameDvr,
    TweakId::PowerPlan,
    TweakId::AppPriority,
];

impl TweakId {
    pub fn label(self) -> &'static str {
        match self {
            TweakId::NicPower => "Adapter power saving",
            TweakId::IntMod => "Interrupt moderation",
            TweakId::GameDvr => "Game DVR",
            TweakId::PowerPlan => "Power plan",
            TweakId::AppPriority => "App priority",
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            TweakId::NicPower => "Stops the network adapter from dozing mid-game. Restarts the network adapter \u{2014} connection drops for a few seconds.",
            TweakId::IntMod => "The adapter reports packets at once instead of batching. Restarts the network adapter \u{2014} connection drops for a few seconds.",
            TweakId::GameDvr => "Turns off background recording while you play.",
            TweakId::PowerPlan => "Switches to the high performance plan.",
            TweakId::AppPriority => "Boosted apps get high CPU priority too.",
        }
    }
    /// What "on" means for the row's value word.
    pub fn on_word(self) -> &'static str {
        match self {
            TweakId::NicPower | TweakId::IntMod | TweakId::GameDvr => "Off",
            TweakId::PowerPlan => "High",
            TweakId::AppPriority => "High",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TweakPhase {
    Off,
    On,
    Working,
    Failed,
}

#[derive(Clone, Debug)]
pub struct TweakRow {
    pub id: TweakId,
    pub phase: TweakPhase,
    /// One short line of truth: what Windows actually has now.
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineState {
    /// No rate policy active: driver not loaded, zero cost.
    Idle,
    Running,
    /// Rate controls unavailable; one human sentence why.
    Unavailable(String),
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Increments with every publish; the UI repaints on change.
    pub seq: u64,
    pub apps: Vec<AppRow>,
    pub total_down: f64,
    pub total_up: f64,
    pub session_down: u64,
    pub session_up: u64,
    pub conns: std::sync::Arc<Vec<ConnRow>>,
    pub latency: LatencySnap,
    pub tweaks: Vec<TweakRow>,
    pub engine: EngineState,
    pub focus: bool,
    pub limit_kb: u32,
    /// The app Focus is protecting right now, when it is one.
    pub protected: Option<String>,
    pub folder_writable: bool,
    pub lost_events: bool,
    /// Why traffic measurement is not running, when it is not.
    pub traffic_error: Option<String>,
    /// The WFP filter engine could not be opened: saved Block
    /// rules are on disk but not enforced right now.
    pub filter_error: Option<String>,
    /// Drift between the saved rules and what the engine runs.
    pub drift: Vec<String>,
    /// Today's total bytes moved (all apps), for the budget bar.
    pub today_bytes: u64,
    /// This month's total bytes moved, for the budget alert.
    pub month_bytes: u64,
    /// Names of the saved profiles, for the profile menu.
    pub profiles: Vec<String>,
    /// The profile last applied, if any.
    pub active_profile: String,
    /// Schedules that are firing right now, as (app name, mode).
    pub schedules_active: Vec<(String, Mode)>,
    /// Every saved schedule, for the detail panel.
    pub schedules: Vec<crate::core::settings::Schedule>,
    /// Opt-in auto-boost of a foreground game.
    pub autoboost: bool,
    /// Local UTC offset in minutes, for schedule copy in the UI.
    pub tz_offset_min: i32,
    /// Monthly budget in MB (0 = none).
    pub budget_mb: u32,
}

impl Snapshot {
    /// The schedule saved for this path, if any.
    pub fn schedule_for(&self, path: &str) -> Option<&crate::core::settings::Schedule> {
        self.schedules.iter().find(|s| s.path == path)
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            seq: 0,
            apps: Vec::new(),
            total_down: 0.0,
            total_up: 0.0,
            session_down: 0,
            session_up: 0,
            conns: std::sync::Arc::new(Vec::new()),
            latency: LatencySnap::default(),
            tweaks: TWEAK_IDS
                .iter()
                .map(|&id| TweakRow {
                    id,
                    phase: TweakPhase::Off,
                    detail: String::new(),
                })
                .collect(),
            engine: EngineState::Idle,
            focus: false,
            limit_kb: 100,
            protected: None,
            folder_writable: true,
            lost_events: false,
            traffic_error: None,
            filter_error: None,
            drift: Vec::new(),
            today_bytes: 0,
            month_bytes: 0,
            profiles: Vec::new(),
            active_profile: String::new(),
            schedules_active: Vec::new(),
            schedules: Vec::new(),
            autoboost: false,
            tz_offset_min: 0,
            budget_mb: 0,
        }
    }
}

/// What the engine thread needs to know, versioned so it can
/// cache cheaply between packets.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Policy {
    /// path -> cap bytes/sec (Limit and Focus shares).
    pub caps: Vec<(String, u64)>,
    /// Paths whose traffic goes first and gets DSCP EF.
    pub boosted: Vec<String>,
    /// Paths to drop outright (only honored while running).
    pub blocked: Vec<String>,
    pub any: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, down: f64, up: f64, links: usize) -> AppRow {
        AppRow {
            path: format!("C:\\{name}.exe"),
            name: name.into(),
            down,
            up,
            session_down: 0,
            session_up: 0,
            links,
            mode: Mode::Free,
            blocked: false,
            block_live: true,
            manual_mode: Mode::Free,
            limit_kb: 100,
            running: true,
            focus_share: None,
            long_hist: std::sync::Arc::default(),
            scheduled: None,
            autoboosted: false,
        }
    }

    #[test]
    fn boost_tip_never_promises_a_click_stops_an_overlay() {
        let mut a = row("game.exe", 0.0, 0.0, 1);
        a.mode = Mode::Boost;
        // Plain manual Boost: click really does stop it.
        a.manual_mode = Mode::Boost;
        assert!(a.boost_tip().contains("Click to stop."));
        assert!(!a.boost_held());
        // Auto-boost alone: click adds a manual rule.
        a.manual_mode = Mode::Free;
        a.autoboosted = true;
        assert!(a.boost_tip().contains("auto-boost"), "{}", a.boost_tip());
        assert!(!a.boost_tip().contains("Click to stop."));
        assert!(a.boost_held());
        // Manual under auto-boost: click removes the manual
        // rule and the overlay keeps boosting.
        a.manual_mode = Mode::Boost;
        assert!(a.boost_tip().contains("removes the manual rule"));
        assert!(!a.boost_tip().contains("Click to stop."));
        // Schedule plus manual, same shape.
        a.autoboosted = false;
        a.scheduled = Some(Mode::Boost);
        assert!(a.boost_tip().contains("schedule keeps boosting"));
        assert!(a.boost_held());
        // Nothing holding it and not boosted: the plain offer.
        a.scheduled = None;
        a.manual_mode = Mode::Free;
        a.mode = Mode::Free;
        assert!(a.boost_tip().starts_with("Send this app's traffic first"));
    }

    #[test]
    fn sort_keys_order() {
        let a = row("b.exe", 100.0, 5.0, 2);
        let b = row("a.exe", 50.0, 10.0, 7);
        assert_eq!(
            AppRow::cmp(&a, &b, SortKey::Name),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            AppRow::cmp(&a, &b, SortKey::Down),
            std::cmp::Ordering::Greater
        );
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Up), std::cmp::Ordering::Less);
        assert_eq!(
            AppRow::cmp(&a, &b, SortKey::Session),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            AppRow::cmp(&a, &b, SortKey::Total),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn ties_keep_a_stable_order() {
        let a = row("zeta", 0.0, 0.0, 0);
        let b = row("alpha", 0.0, 0.0, 0);
        // Equal speeds: name decides, in both directions.
        assert_eq!(
            AppRow::order(&a, &b, SortKey::Total, true),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            AppRow::order(&a, &b, SortKey::Total, false),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn sort_key_total_reversed_is_stable_mirror() {
        let a = row("a", 10.0, 0.0, 1);
        let b = row("b", 20.0, 0.0, 1);
        let ord = AppRow::cmp(&a, &b, SortKey::Total);
        assert_eq!(AppRow::cmp(&b, &a, SortKey::Total), ord.reverse());
    }

    #[test]
    fn sparkline_is_the_tail_of_the_long_history() {
        let mut a = row("a.exe", 0.0, 0.0, 0);
        assert_eq!(a.hist(), &[] as &[f32]);
        a.long_hist = (0..10).map(|i| i as f32).collect::<Vec<_>>().into();
        assert_eq!(a.hist(), &*a.long_hist);
        a.long_hist = (0..720).map(|i| i as f32).collect::<Vec<_>>().into();
        assert_eq!(a.hist().len(), HIST_LEN);
        assert_eq!(a.hist()[0], 672.0);
        assert_eq!(a.hist()[47], 719.0);
    }
    #[test]
    fn the_held_order_is_kept_without_recloning_it() {
        let frozen: Vec<String> = ["c", "a", "c", "b"].iter().map(|s| s.to_string()).collect();
        // Sorted order in, held order out; the duplicate "c"
        // keeps its first place, and new rows keep their
        // current order at the end.
        let mut rows = vec!["a", "b", "c", "y", "x"];
        hold_order(&mut rows, &frozen, |r| r);
        assert_eq!(rows, ["c", "a", "b", "y", "x"]);
        // An empty held order changes nothing.
        let mut rows = vec!["b", "a"];
        hold_order(&mut rows, &[], |r| r);
        assert_eq!(rows, ["b", "a"]);

        // Remembering the same order reuses every buffer; a
        // same-length change rewrites in place, and growing
        // or shrinking keeps the slots that stay.
        let mut held: Option<Vec<String>> = None;
        remember_order(&mut held, &["aaa", "bbb"], |r| r);
        let ptrs: Vec<*const u8> = held.as_ref().unwrap().iter().map(|s| s.as_ptr()).collect();
        remember_order(&mut held, &["aaa", "bbb"], |r| r);
        assert_eq!(
            held.as_ref()
                .unwrap()
                .iter()
                .map(|s| s.as_ptr())
                .collect::<Vec<_>>(),
            ptrs
        );
        remember_order(&mut held, &["ccc", "bbb", "ddd"], |r| r);
        assert_eq!(
            held.as_deref(),
            Some(["ccc", "bbb", "ddd"].map(String::from).as_slice())
        );
        assert_eq!(held.as_ref().unwrap()[0].as_ptr(), ptrs[0]);
        assert_eq!(held.as_ref().unwrap()[1].as_ptr(), ptrs[1]);
        remember_order(&mut held, &["ccc"], |r| r);
        assert_eq!(held.as_deref(), Some(["ccc"].map(String::from).as_slice()));
    }

    #[test]
    fn grade_counts_the_absolute_ping_not_only_the_extra() {
        // Quiet but far away: no load-added extra, still
        // not an A line.
        assert_eq!(Grade::from_ping(0.0, 15.0), Grade::APlus);
        assert_eq!(Grade::from_ping(0.0, 35.0), Grade::A);
        assert_eq!(Grade::from_ping(0.0, 100.0), Grade::C);
        assert_eq!(Grade::from_ping(0.0, 250.0), Grade::F);
        // Busy but near: the extra still decides.
        assert_eq!(Grade::from_ping(300.0, 15.0), Grade::D);
        assert_eq!(Grade::from_ping(10.0, 15.0), Grade::A);
        // No baseline yet: extra alone, as before.
        assert_eq!(Grade::from_ping(0.0, 0.0), Grade::APlus);
        let snap = LatencySnap {
            extra_ms: 2.0,
            idle_ms: 180.0,
            ..LatencySnap::default()
        };
        assert_eq!(snap.effective_grade(), Grade::D);
    }

    #[test]
    fn the_connection_cap_never_erases_a_whole_app() {
        // Sorted A-Z: 8 rows for aaa, then one each for mmm/zzz.
        let mut rows: Vec<(&str, usize)> = (0..8).map(|i| ("aaa", i)).collect();
        rows.push(("mmm", 0));
        rows.push(("zzz", 0));
        // A plain truncate(4) would keep only aaa rows.
        let kept = cap_fair(rows.clone(), 4, |r| r.0);
        assert_eq!(kept, vec![("aaa", 0), ("aaa", 1), ("mmm", 0), ("zzz", 0)]);
        // Under the cap nothing changes; cap 0 keeps nothing.
        assert_eq!(cap_fair(rows.clone(), 10, |r| r.0), rows);
        assert!(cap_fair(rows, 0, |r| r.0).is_empty());
    }
}
