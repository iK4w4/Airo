//! The shared picture of the machine, published by worker
//! threads and read by the UI. Plain data, no OS types.

use crate::core::settings::{Mode, SortKey};

/// Sparkline history length: 48 ticks at 500 ms = 24 seconds.
pub const HIST_LEN: usize = 48;

/// Latency graph history: 300 probes at 400 ms = two minutes.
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
    /// Recent total rate samples, bytes/sec, oldest first: the
    /// row's sparkline. One sample per sampler tick (500 ms).
    pub hist: Vec<f32>,
    /// Longer history for the app detail view (six minutes).
    pub long_hist: Vec<f32>,
    /// A schedule is deciding this app's mode right now, and
    /// which one, so the row can say so.
    pub scheduled: Option<Mode>,
}

impl AppRow {
    /// A real program file (rules can apply), as opposed to the
    /// "System" pseudo app.
    pub fn is_file(&self) -> bool {
        self.path.contains('\\')
    }

    /// Sort comparison for the Apps table. One pure place, so the
    /// table's ordering logic is host-testable.
    pub fn cmp(a: &AppRow, b: &AppRow, key: SortKey) -> std::cmp::Ordering {
        use std::cmp::Ordering as Ord;
        match key {
            SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortKey::Down => a.down.partial_cmp(&b.down).unwrap_or(Ord::Equal),
            SortKey::Up => a.up.partial_cmp(&b.up).unwrap_or(Ord::Equal),
            SortKey::Session => (a.session_down + a.session_up).cmp(&(b.session_down + b.session_up)),
            SortKey::Total => (a.down + a.up).partial_cmp(&(b.down + b.up)).unwrap_or(Ord::Equal),
        }
    }

    /// The Apps table order: the chosen key, then name, then path,
    /// so equal rows (every idle app at 0 B/s) keep one stable
    /// order instead of reshuffling on every refresh.
    pub fn order(a: &AppRow, b: &AppRow, key: SortKey, desc: bool) -> std::cmp::Ordering {
        let primary = Self::cmp(a, b, key);
        let primary = if desc { primary.reverse() } else { primary };
        primary
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
    /// Recent samples: (rtt ms or None for timeout, loaded).
    pub ring: Vec<(Option<f32>, bool)>,
    pub guard_on: bool,
    pub guard_mult: f32,
    pub probe_alive: bool,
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
        }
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
            TweakId::NicPower => "Stops the network adapter from dozing mid-game.",
            TweakId::IntMod => "The adapter reports packets at once instead of batching.",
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
                .map(|&id| TweakRow { id, phase: TweakPhase::Off, detail: String::new() })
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
            hist: Vec::new(),
            long_hist: Vec::new(),
            scheduled: None,
        }
    }

    #[test]
    fn sort_keys_order() {
        let a = row("b.exe", 100.0, 5.0, 2);
        let b = row("a.exe", 50.0, 10.0, 7);
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Name), std::cmp::Ordering::Greater);
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Down), std::cmp::Ordering::Greater);
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Up), std::cmp::Ordering::Less);
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Session), std::cmp::Ordering::Equal);
        assert_eq!(AppRow::cmp(&a, &b, SortKey::Total), std::cmp::Ordering::Greater);
    }

    #[test]
    fn ties_keep_a_stable_order() {
        let a = row("zeta", 0.0, 0.0, 0);
        let b = row("alpha", 0.0, 0.0, 0);
        // Equal speeds: name decides, in both directions.
        assert_eq!(AppRow::order(&a, &b, SortKey::Total, true), std::cmp::Ordering::Greater);
        assert_eq!(AppRow::order(&a, &b, SortKey::Total, false), std::cmp::Ordering::Greater);
    }

    #[test]
    fn sort_key_total_reversed_is_stable_mirror() {
        let a = row("a", 10.0, 0.0, 1);
        let b = row("b", 20.0, 0.0, 1);
        let ord = AppRow::cmp(&a, &b, SortKey::Total);
        assert_eq!(AppRow::cmp(&b, &a, SortKey::Total), ord.reverse());
    }
}
