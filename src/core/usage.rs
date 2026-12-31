//! Daily usage: bytes moved per day and per app, kept as a
//! small rolling history beside the exe. Pure arithmetic and
//! text, so the rollover and the export are testable.

/// Days of history kept: 31, a full calendar month. At 30
/// the trim on the 31st of a 31-day month dropped the 1st
/// (day + 30 is not past the 31st), so the monthly budget
/// total silently lost its first day on exactly the day it
/// mattered most.
pub const KEEP_DAYS: usize = 31;
/// Apps kept per day; the tail is folded into "Other" so one
/// noisy day cannot grow the file without bound.
pub const APPS_PER_DAY: usize = 40;
/// Parse caps. The history file sits beside the exe where
/// unelevated software can write it and Airo parses it
/// elevated: a planted file must not make the per-row scan
/// quadratic or grow days/rows without bound. A real history
/// is 31 days of at most 41 rows. A line past a cap is kept
/// verbatim like an unknown line, not dropped or obeyed.
pub const MAX_DAYS: usize = 128;
pub const MAX_ROWS_PER_DAY: usize = 512;
pub const MAX_PATH_LEN: usize = 1_024;
pub const MAX_NAME_LEN: usize = 256;
pub const MAX_UNKNOWN_LINES: usize = 32_768;

/// One app's total for one day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayApp {
    pub path: String,
    pub name: String,
    pub down: u64,
    pub up: u64,
}

/// One day's usage. `day` is days since 1970-01-01, local time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Day {
    pub day: u32,
    pub apps: Vec<DayApp>,
    /// Bytes that actually crossed the physical adapter. Per-app
    /// rows charge max(wire, tunnel) so an app behind a VPN still
    /// shows its traffic — which means the rows sum to more than
    /// the wire when a VPN is up. Totals and the budget use the
    /// wire, never the row sum, or a VPN doubles the bill.
    pub wire_down: u64,
    pub wire_up: u64,
    pub wire_known: bool,
    /// Came from the history file: its rows may predate wire
    /// counting, so the first live wire bytes seed from them.
    pub loaded: bool,
}

impl Day {
    /// The day's down/up split, from the same source `total`
    /// reads: the wire when it is known (a VPN must not double
    /// it), else the per-app rows an older build counted.
    pub fn down_up(&self) -> (u64, u64) {
        if self.wire_known {
            (self.wire_down, self.wire_up)
        } else {
            (
                self.apps.iter().fold(0u64, |t, a| t.saturating_add(a.down)),
                self.apps.iter().fold(0u64, |t, a| t.saturating_add(a.up)),
            )
        }
    }

    pub fn total(&self) -> u64 {
        let (down, up) = self.down_up();
        down.saturating_add(up)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub days: Vec<Day>,
    /// Lines of airo-usage.txt this build did not understand,
    /// kept verbatim and written back on save, exactly like
    /// the config's unknown lines: a newer build's history
    /// lines must not be erased by this one.
    pub unknown: Vec<String>,
    /// Unknown lines past the cap that could not be kept.
    pub dropped_unknown: usize,
    /// Index of the day last added to, and the app within it:
    /// the sampler adds one app's delta at a time, so the common
    /// case is a single compare instead of two linear scans.
    hint: Option<(usize, usize)>,
}

impl Usage {
    /// Add a byte delta to today's row for this app.
    pub fn add(&mut self, day: u32, path: &str, name: &str, down: u64, up: u64) {
        if down == 0 && up == 0 {
            return;
        }
        // Fast path: same day and same app as the last call.
        if let Some((di, ai)) = self.hint {
            if let Some(d) = self.days.get_mut(di) {
                if d.day == day {
                    if let Some(a) = d.apps.get_mut(ai) {
                        if a.path == path {
                            a.down = a.down.saturating_add(down);
                            a.up = a.up.saturating_add(up);
                            // The sampler calls this every tick;
                            // reallocating the same name each time
                            // is pure allocator churn.
                            if !name.is_empty() && a.name != name {
                                a.name = name.to_string();
                            }
                            return;
                        }
                    }
                }
            }
        }
        let di = self.day_index(day);
        let d = &mut self.days[di];
        let ai = match d.apps.iter().position(|a| a.path == path) {
            Some(i) => {
                let a = &mut d.apps[i];
                a.down = a.down.saturating_add(down);
                a.up = a.up.saturating_add(up);
                if !name.is_empty() && a.name != name {
                    a.name = name.to_string();
                }
                i
            }
            None => {
                d.apps.push(DayApp {
                    path: path.to_string(),
                    name: name.to_string(),
                    down,
                    up,
                });
                d.apps.len() - 1
            }
        };
        self.hint = Some((di, ai));
    }

    /// Index of `day`, creating it in sorted place if new.
    /// Days are kept sorted by every path that adds one (this
    /// insert, `trim`'s retain, `parse` through `add`), so the
    /// fallback is a binary search, and the common case — the
    /// sampler charging wire bytes then the app row for the
    /// same day, per pid per tick — is the one hint compare.
    /// `add_wire` used to rescan all 30 days for every pid
    /// while the hint sat unused beside it.
    fn day_index(&mut self, day: u32) -> usize {
        if let Some((di, _)) = self.hint {
            if self.days.get(di).is_some_and(|d| d.day == day) {
                return di;
            }
        }
        match self.days.binary_search_by_key(&day, |d| d.day) {
            Ok(i) => {
                self.hint = Some((i, 0));
                i
            }
            Err(i) => {
                self.days.insert(
                    i,
                    Day {
                        day,
                        ..Day::default()
                    },
                );
                self.hint = Some((i, 0));
                i
            }
        }
    }

    /// Charge wire bytes to a day (see Day::wire_down).
    pub fn add_wire(&mut self, day: u32, down: u64, up: u64) {
        if down == 0 && up == 0 {
            return;
        }
        let di = self.day_index(day);
        let d = &mut self.days[di];
        if d.loaded && !d.wire_known {
            // First wire bytes for a day an older build already
            // counted per-app: seed from the rows, or today and
            // the budget would drop to only what crossed since
            // the upgrade.
            d.wire_down = d.apps.iter().fold(0u64, |t, a| t.saturating_add(a.down));
            d.wire_up = d.apps.iter().fold(0u64, |t, a| t.saturating_add(a.up));
            d.loaded = false;
        }
        d.wire_down = d.wire_down.saturating_add(down);
        d.wire_up = d.wire_up.saturating_add(up);
        d.wire_known = true;
    }

    /// Drop days older than the window and cap each day's app
    /// list, folding the smallest into one "Other" row. Folding
    /// is idempotent: trimming an already-folded day changes
    /// nothing (it used to fold one more app every minute until
    /// the day's detail was gone).
    pub fn trim(&mut self, today: u32) {
        self.hint = None;
        // Future days (clock moved back, timezone change) are
        // kept, not deleted: they fall out of totals on their
        // own and become today again.
        // Saturating: a planted day near u32::MAX overflowed
        // the addition (panic in debug, wrap-and-delete in
        // release) instead of reading as the future day it is.
        self.days
            .retain(|d| d.day.saturating_add(KEEP_DAYS as u32) > today);
        for d in &mut self.days {
            let real = d.apps.iter().filter(|a| !a.path.is_empty()).count();
            if real <= APPS_PER_DAY {
                continue;
            }
            // Saturating throughout: the history file is
            // planted-input territory, and a u64::MAX row must
            // saturate totals, never wrap them small.
            d.apps
                .sort_by_key(|a| std::cmp::Reverse(a.down.saturating_add(a.up)));
            let mut kept: Vec<DayApp> = Vec::with_capacity(APPS_PER_DAY + 1);
            let (mut od, mut ou) = (0u64, 0u64);
            for a in d.apps.drain(..) {
                if a.path.is_empty() {
                    od = od.saturating_add(a.down);
                    ou = ou.saturating_add(a.up);
                } else if kept.len() < APPS_PER_DAY {
                    kept.push(a);
                } else {
                    od = od.saturating_add(a.down);
                    ou = ou.saturating_add(a.up);
                }
            }
            kept.push(DayApp {
                path: String::new(),
                name: "Other".into(),
                down: od,
                up: ou,
            });
            d.apps = kept;
        }
    }

    /// Total bytes moved in the current calendar month, for the
    /// budget alert. `today` is days since the epoch.
    pub fn month_total(&self, today: u32) -> u64 {
        let ym = year_month(today);
        self.days
            .iter()
            .filter(|d| d.day <= today && year_month(d.day) == ym)
            .fold(0u64, |t, d| t.saturating_add(d.total()))
    }

    #[cfg(test)]
    pub fn total(&self) -> u64 {
        self.days
            .iter()
            .fold(0u64, |t, d| t.saturating_add(d.total()))
    }

    /// Every app over the whole window, biggest first, filtered
    /// by an already-lowercased search, plus the grand total of
    /// all apps before filtering. No rank cutoff: 30 days can
    /// hold far more than any display cap of distinct apps, and
    /// cutting first made the tail unsearchable and inflated
    /// every shown share.
    pub fn ranked_apps(&self, query_lower: &str) -> (Vec<(String, String, u64, u64)>, u64) {
        // Borrowed keys and names while aggregating: this runs
        // per Usage repaint, and cloning every row's path and
        // name (1200 rows for a full window) to throw all but
        // the distinct apps away was most of its 110 us
        // (bench, Wave2 Lane F). Only the survivors clone.
        // The sort below is total (path breaks every tie), so
        // the map's iteration order cannot leak into the rows.
        let rows: usize = self.days.iter().map(|d| d.apps.len()).sum();
        // FxMap: per-repaint aggregation over capped rows
        // (see core::hash for why not in the parsers).
        let mut agg: crate::core::hash::FxMap<&str, (&str, u64, u64)> =
            crate::core::hash::FxMap::with_capacity_and_hasher(rows, Default::default());
        for d in &self.days {
            for a in &d.apps {
                let e = agg
                    .entry(a.path.as_str())
                    .or_insert((a.name.as_str(), 0, 0));
                e.1 = e.1.saturating_add(a.down);
                e.2 = e.2.saturating_add(a.up);
                if !a.name.is_empty() {
                    e.0 = a.name.as_str();
                }
            }
        }
        let mut v: Vec<(String, String, u64, u64)> = agg
            .into_iter()
            .map(|(p, (n, d, u))| (p.to_string(), n.to_string(), d, u))
            .collect();
        let grand: u64 = v.iter().fold(0u64, |t, (_, _, d, u)| {
            t.saturating_add(d.saturating_add(*u))
        });
        v.sort_by(|a, b| {
            b.2.saturating_add(b.3)
                .cmp(&a.2.saturating_add(a.3))
                .then(a.0.cmp(&b.0))
        });
        if !query_lower.is_empty() {
            v.retain(|(path, name, _, _)| {
                crate::core::fmt::contains_lower(name, query_lower)
                    || crate::core::fmt::contains_lower(path, query_lower)
            });
        }
        (v, grand)
    }
}

/// Days since the Unix epoch for a local timestamp (seconds +
/// offset in minutes), floored to the local day.
pub fn local_day(unix_secs: u64, offset_min: i32) -> u32 {
    // A clock set before the epoch (or unreadable, which
    // callers report as 0) with a negative offset used to
    // wrap to a day near u32::MAX, and today's bytes were
    // charged to the far future. Day zero is the floor.
    let local = (unix_secs.min(i64::MAX as u64) as i64).saturating_add(offset_min as i64 * 60);
    local.div_euclid(86_400).clamp(0, u32::MAX as i64) as u32
}

/// (year, month) for a day count since 1970-01-01, by the
/// civil-from-days algorithm. Months are calendar months: a
/// budget that resets on an arbitrary 30-day block boundary is
/// not a monthly budget.
fn year_month(day: u32) -> (i64, u32) {
    let z = day as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32)
}

/// "2026-12-21" from days since the epoch.
pub fn day_label(day: u32) -> String {
    crate::core::fmt::utc_stamp(day as u64 * 86_400)[..10].to_string()
}

/// Hover text for one bar of the per-day chart: which day it
/// is and what moved, split by direction. The chart itself
/// only scales bars against the busiest day, so without this
/// a spike bar names neither its date nor its size.
pub fn day_tip(d: &Day) -> String {
    let (down, up) = d.down_up();
    let (dv, du) = crate::core::fmt::bytes(down);
    let (uv, uu) = crate::core::fmt::bytes(up);
    format!(
        "{} \u{b7} {dv} {du} down \u{b7} {uv} {uu} up",
        day_label(d.day)
    )
}

/// The budget bar's numbers in one line: used of budget, the
/// share spent, and what is left (or how far over). Used/of
/// alone made the reader do the subtraction that decides
/// whether the month is safe. The percent floors, so it never
/// reads 100% while bytes remain; a nonzero spend under 1%
/// says so instead of reading as nothing spent.
pub fn budget_line(used: u64, budget: u64) -> String {
    let (uv, uu) = crate::core::fmt::bytes(used);
    let (bv, bu) = crate::core::fmt::bytes(budget);
    if budget == 0 {
        return format!("{uv} {uu} of {bv} {bu}");
    }
    // Saturate, never wrap: a saturated history total over
    // a tiny budget exceeds u64 percent, and a truncating
    // cast displayed a wrapped, tiny-looking share.
    let pct = (used as u128 * 100 / budget as u128).min(u64::MAX as u128) as u64;
    let pct = if pct == 0 && used > 0 {
        "<1%".to_string()
    } else {
        format!("{pct}%")
    };
    let (rest, word) = if used > budget {
        (used - budget, "over")
    } else {
        (budget - used, "left")
    };
    let (rv, ru) = crate::core::fmt::bytes(rest);
    format!("{uv} {uu} of {bv} {bu} \u{b7} {pct} \u{b7} {rv} {ru} {word}")
}

/// CSV export: one row per app per day, newest day first.
/// Paths are quoted and internal quotes doubled, so a comma in a
/// folder name cannot shift a column.
pub fn export_csv(u: &Usage) -> String {
    use std::fmt::Write as _;
    // References sorted, one output string: cloning every day
    // and app (paths and names included) just to order them
    // was most of this export's 0.93 ms on a full window
    // (bench, Wave2 Lane F). sort_by_key is stable either
    // way, so tied rows keep their stored order as before.
    let rows: usize = u.days.iter().map(|d| d.apps.len()).sum();
    let mut out = String::with_capacity(48 + rows * 64);
    out.push_str("day,app,path,down_bytes,up_bytes,total_bytes\n");
    let mut days: Vec<&Day> = u.days.iter().collect();
    days.sort_by_key(|d| std::cmp::Reverse(d.day));
    for d in days {
        let label = day_label(d.day);
        let mut apps: Vec<&DayApp> = d.apps.iter().collect();
        apps.sort_by_key(|a| std::cmp::Reverse(a.down.saturating_add(a.up)));
        for a in apps {
            out.push_str(&label);
            out.push(',');
            push_csv_field(&mut out, &a.name);
            out.push(',');
            push_csv_field(&mut out, &a.path);
            let _ = writeln!(out, ",{},{},{}", a.down, a.up, a.down.saturating_add(a.up));
        }
    }
    out
}

#[cfg(test)]
fn csv_field(s: &str) -> String {
    let mut out = String::new();
    push_csv_field(&mut out, s);
    out
}

fn push_csv_field(out: &mut String, s: &str) {
    // A spreadsheet reads a cell starting with =, +, -, @ (or a
    // tab/CR/LF, or the full-width forms) as a formula, and an
    // app's file name can start with any of them. The leading
    // apostrophe keeps the cell text; it is added only here, at
    // export, so the stored name is untouched.
    let formula = s
        .trim_start_matches([' ', '\t'])
        .chars()
        .next()
        .is_some_and(|c| {
            matches!(
                c,
                '=' | '+' | '-' | '@' | '\r' | '\n' | '＝' | '＋' | '－' | '＠'
            )
        })
        || s.starts_with(['\t', '\r', '\n']);
    // The apostrophe never triggers quoting and is never
    // doubled, so the quote test reads `s` alone.
    if s.contains([',', ';', '"', '\n', '\r']) {
        out.push('"');
        if formula {
            out.push('\'');
        }
        for part in s.split('"') {
            // split yields the pieces between quotes; joining
            // with a doubled quote is replace('"', "\"\"").
            out.push_str(part);
            out.push_str("\"\"");
        }
        out.truncate(out.len() - 2);
        out.push('"');
    } else {
        if formula {
            out.push('\'');
        }
        out.push_str(s);
    }
}

/// Text form beside the exe: one line per app per day, tab
/// separated, path hex-encoded so nothing can break a line.
pub fn serialize(u: &Usage) -> String {
    use std::fmt::Write as _;
    // References sorted, hex written in place: the deep clone
    // of every day plus a format! per byte of hex made a full
    // window's save 2.2 ms (bench, Wave2 Lane F).
    let rows: usize = u.days.iter().map(|d| d.apps.len()).sum();
    let mut out = String::with_capacity(8 + rows * 96);
    out.push_str("usage 1\n");
    let mut days: Vec<&Day> = u.days.iter().collect();
    days.sort_by_key(|d| d.day);
    for d in days {
        if d.wire_known {
            let _ = writeln!(out, "wire {} {} {}", d.day, d.wire_down, d.wire_up);
        }
        for a in &d.apps {
            let _ = write!(out, "{} ", d.day);
            // The folded "Other" row has no path; "-" is its
            // token, because an empty hex token does not parse
            // back and the row would vanish on reload.
            if a.path.is_empty() {
                out.push('-');
            } else {
                crate::core::codec::push_hex(&mut out, &a.path);
            }
            let _ = write!(out, " {} {} ", a.down, a.up);
            crate::core::codec::push_hex(&mut out, &a.name);
            out.push('\n');
        }
    }
    for line in &u.unknown {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
pub fn parse(text: &str) -> Usage {
    parse_full(text).0
}

/// Parse, handing back how many lines were recognised, so
/// recovery can tell a history from junk. A line is consumed
/// only in the exact shape serialize writes (exact token
/// count, every value readable, within the caps); anything
/// else is kept verbatim in `unknown` and written back on
/// save, the config treatment. Files 0.3.2 wrote are already
/// in the exact shape and parse identically.
fn parse_full(text: &str) -> (Usage, usize) {
    use std::collections::HashMap;
    let mut u = Usage::default();
    let mut recognised = 0usize;
    // Day and row indexes: add() scans a day's rows for every
    // row, which a planted file turned quadratic.
    let mut day_at: HashMap<u32, usize> = HashMap::new();
    let mut row_at: HashMap<(u32, String), usize> = HashMap::new();
    // The day a validated line belongs to, minting it unless
    // the day cap is already reached.
    macro_rules! day_for {
        ($day:expr) => {{
            match day_at.get(&$day) {
                Some(&i) => Some(i),
                None if u.days.len() < MAX_DAYS => {
                    let i = u.days.len();
                    u.days.push(Day {
                        day: $day,
                        ..Day::default()
                    });
                    day_at.insert($day, i);
                    Some(i)
                }
                None => None,
            }
        }};
    }
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let tok: Vec<&str> = line.split(' ').collect();
        let mut keep = true;
        match tok[0] {
            "usage" if tok.len() == 2 && tok[1] == "1" => {
                keep = false;
            }
            "wire" if tok.len() == 4 => {
                let parsed = (
                    tok[1].parse::<u32>().ok(),
                    tok[2].parse::<u64>().ok(),
                    tok[3].parse::<u64>().ok(),
                );
                if let (Some(day), Some(down), Some(up)) = parsed {
                    if down == 0 && up == 0 {
                        // add_wire's old answer: recognised,
                        // but no day is minted for nothing.
                        keep = false;
                    } else if let Some(i) = day_for!(day) {
                        let d = &mut u.days[i];
                        d.wire_down = d.wire_down.saturating_add(down);
                        d.wire_up = d.wire_up.saturating_add(up);
                        d.wire_known = true;
                        keep = false;
                    }
                }
            }
            _ if tok.len() == 5 => {
                let parsed = (
                    tok[0].parse::<u32>().ok(),
                    match tok[1] {
                        "-" => Some(String::new()),
                        t => crate::core::codec::dehex(t),
                    },
                    tok[2].parse::<u64>().ok(),
                    tok[3].parse::<u64>().ok(),
                    // An empty name token is the shape
                    // serialize writes for a nameless row.
                    if tok[4].is_empty() {
                        Some(String::new())
                    } else {
                        crate::core::codec::dehex(tok[4])
                    },
                );
                if let (Some(day), Some(path), Some(down), Some(up), Some(name)) = parsed {
                    if path.len() <= MAX_PATH_LEN && name.len() <= MAX_NAME_LEN {
                        if down == 0 && up == 0 {
                            keep = false;
                        } else {
                            let key = (day, path.clone());
                            match row_at.get(&key) {
                                Some(&ai) => {
                                    let di = day_at[&day];
                                    let a = &mut u.days[di].apps[ai];
                                    a.down = a.down.saturating_add(down);
                                    a.up = a.up.saturating_add(up);
                                    if !name.is_empty() && a.name != name {
                                        a.name = name;
                                    }
                                    keep = false;
                                }
                                None => {
                                    let full = day_at.get(&day).is_some_and(|&di| {
                                        u.days[di].apps.len() >= MAX_ROWS_PER_DAY
                                    });
                                    if !full {
                                        if let Some(di) = day_for!(day) {
                                            row_at.insert(key, u.days[di].apps.len());
                                            u.days[di].apps.push(DayApp {
                                                path,
                                                name,
                                                down,
                                                up,
                                            });
                                            keep = false;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if keep {
            if u.unknown.len() < MAX_UNKNOWN_LINES {
                u.unknown.push(line.to_string());
            } else {
                u.dropped_unknown += 1;
            }
        } else {
            recognised += 1;
        }
    }
    // Days are kept sorted by every path that adds one;
    // day_index binary-searches on that promise.
    u.days.sort_by_key(|d| d.day);
    for d in &mut u.days {
        d.loaded = true;
    }
    u.hint = None;
    (u, recognised)
}

/// What loading airo-usage.txt decided. "Not there" and "there
/// but unreadable" must never collapse: only the first is safe
/// to save over, and a file that is not text at all is copied
/// aside before the next save replaces it.
#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    Missing,
    Ok(Usage),
    /// Present but unusable: back it up, start fresh.
    Corrupt(Usage),
    /// Present but could not be read: start fresh in memory,
    /// but never save over it this run.
    Unreadable(Usage),
}

impl Loaded {
    pub fn usage(&self) -> Usage {
        match self {
            Loaded::Missing => Usage::default(),
            Loaded::Ok(u) | Loaded::Corrupt(u) | Loaded::Unreadable(u) => u.clone(),
        }
    }
    pub fn needs_backup(&self) -> bool {
        matches!(self, Loaded::Corrupt(_))
    }
    pub fn save_blocked(&self) -> bool {
        matches!(self, Loaded::Unreadable(_))
    }
}

pub fn recover(read: crate::core::config::Read) -> Loaded {
    use crate::core::config::Read;
    let bytes = match read {
        Read::Missing => return Loaded::Missing,
        Read::Failed => return Loaded::Unreadable(Usage::default()),
        Read::Bytes(b) => b,
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return Loaded::Corrupt(Usage::default()),
    };
    let (u, recognised) = parse_full(&text);
    if u.dropped_unknown > 0 {
        // Lines past the keep cap could not be held, so the
        // next save would erase them silently. Treat the
        // file like a damaged one: copied aside first (and
        // saving blocked if the copy fails), while the
        // history that was understood still loads.
        return Loaded::Corrupt(u);
    }
    if recognised == 0 && text.lines().any(|l| !l.trim().is_empty()) {
        // Content with no readable history line at all — one
        // junk line included — is corrupt, not empty: keep a
        // copy before the next save overwrites it. A file
        // partly understood keeps its unknown lines instead.
        Loaded::Corrupt(u)
    } else {
        Loaded::Ok(u)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_and_accumulates_per_day_and_app() {
        let mut u = Usage::default();
        u.add(100, "c:\\a.exe", "a.exe", 1000, 500);
        u.add(100, "c:\\a.exe", "a.exe", 200, 100);
        u.add(100, "c:\\b.exe", "b.exe", 50, 0);
        u.add(101, "c:\\a.exe", "a.exe", 1, 1);
        assert_eq!(u.days.len(), 2);
        let d = u.days.iter().find(|d| d.day == 100).unwrap();
        assert_eq!(d.total(), 1850);
        assert_eq!(d.apps.len(), 2);
        assert_eq!(u.total(), 1852);
    }

    #[test]
    fn a_steady_name_is_not_reallocated_every_tick() {
        let mut u = Usage::default();
        u.add(100, "c:\\a.exe", "a.exe", 10, 0);
        let buf = u.days[0].apps[0].name.as_ptr();
        // Same name again (fast path, then slow path via
        // another app in between): the buffer must survive.
        u.add(100, "c:\\a.exe", "a.exe", 10, 0);
        u.add(100, "c:\\b.exe", "b.exe", 10, 0);
        u.add(100, "c:\\a.exe", "a.exe", 10, 0);
        assert_eq!(u.days[0].apps[0].name.as_ptr(), buf);
        assert_eq!(u.days[0].apps[0].down, 30);
        // A real rename still lands; an empty name never erases.
        u.add(100, "c:\\a.exe", "A Renamed", 1, 0);
        assert_eq!(u.days[0].apps[0].name, "A Renamed");
        u.add(100, "c:\\a.exe", "", 1, 0);
        assert_eq!(u.days[0].apps[0].name, "A Renamed");
    }

    #[test]
    fn wire_bytes_reuse_the_day_hint_instead_of_rescanning() {
        let mut u = Usage::default();
        // A full 31-day window, added newest-first so the
        // sorted invariant is earned by insertion, not input.
        for day in (100..130).rev() {
            u.add(day, "c:\\a.exe", "a.exe", 10, 1);
        }
        let order: Vec<u32> = u.days.iter().map(|d| d.day).collect();
        assert_eq!(order, (100..130).collect::<Vec<_>>());
        // The sampler's shape: app row, then wire, same day.
        u.add(129, "c:\\b.exe", "b.exe", 5, 5);
        assert_eq!(u.hint, Some((29, 1)));
        u.add_wire(129, 100, 50);
        // Hint untouched: the wire charge found its day by the
        // one compare, and the app hint survives for the next
        // pid's row.
        assert_eq!(u.hint, Some((29, 1)));
        assert_eq!(u.days[29].wire_down, 100);
        assert_eq!(u.days[29].wire_up, 50);
        // An older day still lands exactly, and a brand-new
        // day inserts in sorted place without duplicating.
        u.add_wire(100, 7, 3);
        assert_eq!((u.days[0].wire_down, u.days[0].wire_up), (7, 3));
        u.add_wire(115, 1, 1);
        assert_eq!(u.days.len(), 30);
        u.add(99, "c:\\a.exe", "a.exe", 2, 2);
        assert_eq!(u.days.len(), 31);
        assert_eq!(u.days[0].day, 99);
        assert_eq!(u.days[1].day, 100);
        u.add_wire(99, 4, 4);
        assert_eq!((u.days[0].wire_down, u.days[0].wire_up), (4, 4));
    }

    #[test]
    fn zero_deltas_do_not_create_rows() {
        let mut u = Usage::default();
        u.add(1, "x", "x", 0, 0);
        assert!(u.days.is_empty());
    }

    #[test]
    fn trim_drops_old_days_and_keeps_recent() {
        let mut u = Usage::default();
        for d in 0..60u32 {
            u.add(d, "c:\\a.exe", "a.exe", 10, 0);
        }
        u.trim(59);
        assert_eq!(u.days.len(), KEEP_DAYS);
        assert_eq!(u.days.first().unwrap().day, 29);
        assert_eq!(u.days.last().unwrap().day, 59);
    }

    #[test]
    fn month_total_keeps_the_first_on_a_31_day_month_end() {
        // 2026-01-01 is day 20454; the 31st is 20484.
        let jan1 = 20_454;
        assert_eq!(day_label(jan1), "2026-01-01");
        assert_eq!(day_label(jan1 + 30), "2026-01-31");
        let mut u = Usage::default();
        for d in 0..31u32 {
            u.add_wire(jan1 + d, 100, 0);
        }
        u.trim(jan1 + 30);
        assert_eq!(u.days.len(), 31);
        assert_eq!(u.days.first().unwrap().day, jan1);
        assert_eq!(u.month_total(jan1 + 30), 3_100);
        // February starts a new month and the 1st of January
        // may finally fall out of the window.
        u.add_wire(jan1 + 31, 7, 0);
        u.trim(jan1 + 31);
        assert_eq!(u.month_total(jan1 + 31), 7);
        assert_eq!(u.days.first().unwrap().day, jan1 + 1);
    }

    #[test]
    fn trim_folds_the_tail_into_other() {
        let mut u = Usage::default();
        for i in 0..60 {
            u.add(
                5,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}"),
                (i as u64 + 1) * 100,
                0,
            );
        }
        u.trim(5);
        let d = &u.days[0];
        assert_eq!(d.apps.len(), APPS_PER_DAY + 1);
        let other = d.apps.iter().find(|a| a.name == "Other").unwrap();
        assert!(other.path.is_empty());
        // Nothing was lost in the fold.
        assert_eq!(d.total(), (1..=60u64).map(|i| i * 100).sum::<u64>());
    }

    #[test]
    fn trim_is_idempotent_and_never_eats_more_detail() {
        // The minute timer trims forever; the second trim must
        // change nothing (it used to fold one more app each run).
        let mut u = Usage::default();
        for i in 0..60 {
            u.add(
                5,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}"),
                (i as u64 + 1) * 100,
                0,
            );
        }
        u.trim(5);
        let once = u.days[0].clone();
        for _ in 0..10 {
            u.trim(5);
        }
        assert_eq!(u.days[0], once);
        assert_eq!(
            u.days[0].apps.iter().filter(|a| a.name == "Other").count(),
            1
        );
    }

    #[test]
    fn wire_total_wins_over_row_sum_and_round_trips() {
        // Behind a VPN the rows sum past the wire; the budget
        // must count the wire.
        let mut u = Usage::default();
        u.add(7, "c:\\vpn.exe", "vpn", 1000, 0);
        u.add(7, "c:\\app.exe", "app", 1000, 0);
        u.add_wire(7, 1000, 0);
        assert_eq!(
            u.days[0].apps.iter().map(|a| a.down + a.up).sum::<u64>(),
            2000
        );
        assert_eq!(u.days[0].total(), 1000);
        let back = parse(&serialize(&u));
        assert_eq!(back.days[0].total(), 1000);
        assert!(back.days[0].wire_known);
    }

    #[test]
    fn planted_u64_max_rows_saturate_never_wrap() {
        // The history file can be planted beside the exe:
        // u64::MAX rows must pin every total at MAX, never
        // wrap it back to a small believable number.
        let mut u = Usage::default();
        u.add(100, "c:\\a.exe", "a.exe", u64::MAX, u64::MAX);
        u.add(101, "c:\\a.exe", "a.exe", u64::MAX, 0);
        u.add(101, "c:\\b.exe", "b.exe", 5, 5);
        let (ranked, grand) = u.ranked_apps("");
        assert_eq!(grand, u64::MAX);
        assert_eq!(ranked.len(), 2);
        // The MAX app ranks first (its sort key saturates,
        // it does not wrap under the 10-byte app).
        assert_eq!(ranked[0].0, "c:\\a.exe");
        assert_eq!((ranked[0].2, ranked[0].3), (u64::MAX, u64::MAX));
        assert_eq!(ranked[1].0, "c:\\b.exe");
        assert_eq!(u.total(), u64::MAX);
        // CSV total column saturates too, biggest first.
        let csv = export_csv(&u);
        assert!(csv.contains(&format!("{},{},{}", u64::MAX, u64::MAX, u64::MAX)));
        // Trim's fold into "Other": 41 MAX apps keep 40, the
        // folded one saturates Other instead of wrapping it.
        let mut u = Usage::default();
        for i in 0..=APPS_PER_DAY {
            u.add(
                5,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}"),
                u64::MAX,
                u64::MAX,
            );
        }
        u.add(5, "c:\\small.exe", "small", 7, 7);
        u.trim(5);
        let d = &u.days[0];
        assert_eq!(d.apps.len(), APPS_PER_DAY + 1);
        let other = d.apps.iter().find(|a| a.name == "Other").unwrap();
        assert_eq!((other.down, other.up), (u64::MAX, u64::MAX));
        assert_eq!(d.total(), u64::MAX);
    }

    #[test]
    fn month_total_counts_only_this_calendar_month() {
        // 2026-12-21 is day 20808; December starts at 20788,
        // November's last day is 20787, 2027-01-01 is 20819.
        let mut u = Usage::default();
        u.add(20_787, "a", "a", 100, 0); // Nov 30
        u.add(20_788, "a", "a", 200, 0); // Dec 1
        u.add(20_808, "a", "a", 400, 0); // Dec 21
        assert_eq!(u.month_total(20_808), 600);
        assert_eq!(u.month_total(20_788), 200);
        // January sees none of December.
        assert_eq!(u.month_total(20_819), 0);
        assert_eq!(year_month(20_808), (2026, 12));
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(20_819), (2027, 1));
    }

    #[test]
    fn the_budget_line_says_what_is_left() {
        // Exact: 1.2 GB of 10 GB is 12% with 8.8 GB left.
        assert_eq!(
            budget_line(1_200_000_000, 10_000_000_000),
            "1.20 GB of 10.0 GB \u{b7} 12% \u{b7} 8.80 GB left"
        );
        // Over budget names the excess, not a negative left.
        assert_eq!(
            budget_line(12_000_000_000, 10_000_000_000),
            "12.0 GB of 10.0 GB \u{b7} 120% \u{b7} 2.00 GB over"
        );
        // 99.9% spent floors to 99, never 100 while bytes remain.
        assert_eq!(
            budget_line(999_000_000, 1_000_000_000),
            "999 MB of 1.00 GB \u{b7} 99% \u{b7} 1.00 MB left"
        );
        // A nonzero spend under 1% is not 0%; nothing spent is.
        assert_eq!(
            budget_line(1_000_000, 1_000_000_000),
            "1.00 MB of 1.00 GB \u{b7} <1% \u{b7} 999 MB left"
        );
        assert_eq!(
            budget_line(0, 1_000_000_000),
            "0 B of 1.00 GB \u{b7} 0% \u{b7} 1.00 GB left"
        );
        // Exactly spent: 100%, nothing left, not over.
        assert_eq!(
            budget_line(1_000_000_000, 1_000_000_000),
            "1.00 GB of 1.00 GB \u{b7} 100% \u{b7} 0 B left"
        );
        // A saturated total over a 1-byte budget saturates
        // the percent instead of wrapping it small.
        assert!(budget_line(u64::MAX, 1).contains(&format!("{}%", u64::MAX)));
    }

    #[test]
    fn other_row_survives_a_round_trip() {
        let mut u = Usage::default();
        for i in 0..60 {
            u.add(
                5,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}"),
                (i as u64 + 1) * 100,
                0,
            );
        }
        u.trim(5);
        let back = parse(&serialize(&u));
        assert_eq!(
            back.total(),
            u.total(),
            "folded bytes must not vanish on reload"
        );
        assert!(back.days[0]
            .apps
            .iter()
            .any(|a| a.name == "Other" && a.path.is_empty()));
    }

    #[test]
    fn top_apps_sums_across_days() {
        let mut u = Usage::default();
        u.add(1, "c:\\a.exe", "a.exe", 100, 0);
        u.add(2, "c:\\a.exe", "a.exe", 500, 0);
        u.add(2, "c:\\b.exe", "b.exe", 900, 0);
        let (top, grand) = u.ranked_apps("");
        assert_eq!(grand, 1500);
        assert_eq!(top[0].1, "b.exe");
        assert_eq!(top[1].1, "a.exe");
        assert_eq!(top[1].2, 600);
    }

    #[test]
    fn usage_search_reaches_past_the_busiest_two_hundred() {
        // 250 distinct apps: the smallest must still be found by
        // name, and the share denominator must count all 250.
        let mut u = Usage::default();
        for i in 0..250u64 {
            u.add(
                1,
                &format!("c:\\app{i}.exe"),
                &format!("app{i}.exe"),
                250 - i,
                0,
            );
        }
        let (found, grand) = u.ranked_apps("app249");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "app249.exe");
        assert_eq!(found[0].2, 1);
        assert_eq!(grand, (1..=250u64).sum::<u64>());
        let (all, _) = u.ranked_apps("");
        assert_eq!(all.len(), 250);
        assert_eq!(all[0].1, "app0.exe");
        assert_eq!(all[249].1, "app249.exe");
    }

    #[test]
    fn round_trip_and_csv() {
        let mut u = Usage::default();
        u.add(20_000, "c:\\a, b\\x.exe", "x.exe", 1000, 500);
        u.add(20_001, "c:\\y.exe", "y.exe", 10, 20);
        let back = parse(&serialize(&u));
        assert_eq!(back.total(), u.total());
        let csv = export_csv(&u);
        assert!(csv.starts_with("day,app,path,down_bytes,up_bytes,total_bytes\n"));
        // Newest day first.
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        // Newest day (20001, y.exe 10+20) first, then 20000.
        assert!(lines[1].ends_with(",30"), "{}", lines[1]);
        assert!(lines[2].contains("1500"), "{}", lines[2]);
        // A comma in the path is quoted, not a new column.
        assert!(lines[2].contains("\"c:\\a, b\\x.exe\""), "{}", lines[2]);
    }

    #[test]
    fn csv_cells_never_open_as_formulas() {
        for raw in [
            "=1+1.exe",
            "+1+1.exe",
            "-1+1.exe",
            "@SUM(A1).exe",
            "\t=1+1.exe",
            " =1+1.exe",
            "＝1+1.exe",
        ] {
            assert_eq!(csv_field(raw), format!("'{raw}"), "{raw:?}");
        }
        // Ordinary names and paths pass through untouched, and a
        // separator or quote still cannot break out of the cell.
        assert_eq!(csv_field("steam.exe"), "steam.exe");
        assert_eq!(csv_field("c:\\a;b\\x.exe"), "\"c:\\a;b\\x.exe\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("=a,b"), "\"'=a,b\"");
    }

    #[test]
    fn local_day_rolls_at_local_midnight() {
        // 2026-12-21 00:00 UTC = day 20808.
        let t = 20_808u64 * 86_400;
        assert_eq!(local_day(t, 0), 20_808);
        assert_eq!(local_day(t - 1, 0), 20_807);
        // +02:00 makes 23:00 UTC the next local day.
        assert_eq!(local_day(t + 23 * 3600, 120), 20_809);
        // -05:00 makes 02:00 UTC the previous local day.
        assert_eq!(local_day(t + 7200, -300), 20_807);
    }

    #[test]
    fn a_planted_far_future_day_survives_trim() {
        // The history file is planted-input territory: a day
        // at u32::MAX is a future day, kept like any other,
        // and trim must not overflow on it.
        let mut u = Usage::default();
        u.add(u32::MAX, "c:\\a.exe", "a.exe", 10, 0);
        u.add(100, "c:\\a.exe", "a.exe", 10, 0);
        u.trim(100);
        assert_eq!(u.days.len(), 2);
        assert_eq!(u.days[1].day, u32::MAX);
        // A pre-epoch clock floors at day zero, never wraps.
        assert_eq!(local_day(0, -300), 0);
        assert_eq!(local_day(0, 0), 0);
    }

    #[test]
    fn day_label_is_iso() {
        assert_eq!(day_label(20_808), "2026-12-21");
        assert_eq!(day_label(0), "1970-01-01");
    }

    #[test]
    fn a_chart_bar_names_its_day_and_split() {
        // Wire-known day: the tip reads the wire, not the rows
        // (rows charge max(wire, tunnel), so behind a VPN they
        // sum past what crossed the adapter).
        let mut u = Usage::default();
        u.add(20_808, "c:\\a.exe", "a.exe", 2_400_000_000, 600_000_000);
        u.add_wire(20_808, 1_200_000_000, 300_000_000);
        assert_eq!(
            day_tip(&u.days[0]),
            "2026-12-21 \u{b7} 1.20 GB down \u{b7} 300 MB up"
        );
        // A day counted before wire totals existed falls back
        // to its rows, summed across apps.
        let mut old = Usage::default();
        old.add(20_807, "c:\\a.exe", "a.exe", 1_500, 250);
        old.add(20_807, "c:\\b.exe", "b.exe", 500, 250);
        assert_eq!(
            day_tip(&old.days[0]),
            "2026-12-20 \u{b7} 2.00 KB down \u{b7} 500 B up"
        );
        // An empty day still names itself with real zeroes.
        let empty = Day {
            day: 20_806,
            ..Day::default()
        };
        assert_eq!(day_tip(&empty), "2026-12-19 \u{b7} 0 B down \u{b7} 0 B up");
    }

    #[test]
    fn an_unreadable_history_is_never_saved_over() {
        use crate::core::config::Read;
        // Locked / permission-denied: fresh in memory, saves
        // blocked, so the minute timer cannot erase the month.
        let l = recover(Read::Failed);
        assert!(l.save_blocked());
        assert!(!l.needs_backup());
        assert!(l.usage().days.is_empty());
        // Not text at all: copied aside, then saving may resume.
        let l = recover(Read::Bytes(vec![0xff, 0xfe, 0x00]));
        assert!(l.needs_backup());
        assert!(!l.save_blocked());
        // Text that parses to nothing is corrupt, not empty.
        let l = recover(Read::Bytes(b"junk\nmore junk\n".to_vec()));
        assert!(l.needs_backup());
        // Missing and a real history both save freely.
        assert!(!recover(Read::Missing).save_blocked());
        let mut u = Usage::default();
        u.add(100, "c:\\a.exe", "a.exe", 10, 5);
        let l = recover(Read::Bytes(serialize(&u).into_bytes()));
        assert!(!l.save_blocked() && !l.needs_backup());
        assert_eq!(l.usage().total(), 15);
    }

    #[test]
    fn unknown_lines_survive_a_round_trip() {
        // The config treatment: a line this build does not
        // understand is kept verbatim and written back, and
        // the rows beside it still load.
        let mut u = Usage::default();
        u.add(100, "c:\\a.exe", "a.exe", 10, 5);
        let text = serialize(&u) + "future 1 2 3\nwire 100 7 3 extra\n";
        let back = parse(&text);
        assert_eq!(back.total(), 15);
        assert_eq!(back.unknown, vec!["future 1 2 3", "wire 100 7 3 extra"]);
        let out = serialize(&back);
        assert!(out.contains("future 1 2 3\n"), "{out}");
        assert_eq!(parse(&out).unknown.len(), 2);
        // Partly understood is Ok, not corrupt.
        let l = recover(crate::core::config::Read::Bytes(text.into_bytes()));
        assert!(!l.needs_backup() && !l.save_blocked());
    }

    #[test]
    fn one_junk_line_is_corrupt_not_empty() {
        use crate::core::config::Read;
        // A single junk line used to read as Ok-empty with no
        // backup, and the minute save erased it.
        let l = recover(Read::Bytes(b"junk\n".to_vec()));
        assert!(l.needs_backup());
        // Banner-only and empty files are real empty histories.
        assert!(!recover(Read::Bytes(b"usage 1\n".to_vec())).needs_backup());
        assert!(!recover(Read::Bytes(b"".to_vec())).needs_backup());
        assert!(!recover(Read::Bytes(b"\n\n".to_vec())).needs_backup());
    }

    #[test]
    fn a_usage_line_with_junk_values_is_kept_not_zeroed() {
        // Bad numbers used to read as 0 and the line was
        // consumed; exact tokens and readable values only.
        let row = format!(
            "100 {} 10 5 {}",
            crate::core::codec::hex("c:\\a.exe"),
            crate::core::codec::hex("a.exe")
        );
        let text = format!(
            "{row} extra\n100 {} xx 5 {}\nwire 100 7\nusage 2\n{row}\n",
            crate::core::codec::hex("c:\\a.exe"),
            crate::core::codec::hex("a.exe"),
        );
        let u = parse(&text);
        assert_eq!(u.total(), 15);
        assert_eq!(u.unknown.len(), 4, "{:?}", u.unknown);
    }

    #[test]
    fn parse_caps_keep_the_excess_verbatim() {
        // Days: exactly MAX_DAYS load, the next is kept.
        let mut text = String::from("usage 1\n");
        for day in 0..=MAX_DAYS as u32 {
            text.push_str(&format!("wire {day} 1 1\n"));
        }
        let u = parse(&text);
        assert_eq!(u.days.len(), MAX_DAYS);
        assert_eq!(u.unknown.len(), 1);
        // Rows per day: exactly MAX_ROWS_PER_DAY load.
        let mut text = String::from("usage 1\n");
        for i in 0..=MAX_ROWS_PER_DAY {
            text.push_str(&format!(
                "100 {} 1 1 {}\n",
                crate::core::codec::hex(&format!("c:\\a{i}.exe")),
                crate::core::codec::hex("a.exe")
            ));
        }
        let u = parse(&text);
        assert_eq!(u.days[0].apps.len(), MAX_ROWS_PER_DAY);
        assert_eq!(u.unknown.len(), 1);
        // Merging into an existing row at the cap still loads,
        // and sums saturate instead of wrapping.
        let text = format!(
            "usage 1\n100 {0} {1} 0 {2}\n100 {0} {1} 0 {2}\n",
            crate::core::codec::hex("c:\\a.exe"),
            u64::MAX,
            crate::core::codec::hex("a.exe"),
        );
        let u = parse(&text);
        assert_eq!(u.days[0].apps[0].down, u64::MAX);
        assert!(u.unknown.is_empty());
    }
    #[test]
    fn lines_past_the_keep_cap_force_a_backup_not_silent_erasure() {
        use crate::core::config::Read;
        // One real history line plus more unknown lines than
        // the cap keeps: the overflow must not vanish on the
        // next save, so recovery demands a backup copy (and
        // persist blocks saving if that copy fails) while
        // the understood history still loads.
        let mut text = String::from("usage 1\n20454 - 100 50 61\n");
        for i in 0..=MAX_UNKNOWN_LINES {
            text.push_str(&format!("future {i}\n"));
        }
        let loaded = recover(Read::Bytes(text.into_bytes()));
        assert!(loaded.needs_backup(), "{loaded:?}");
        assert!(!loaded.save_blocked());
        let u = loaded.usage();
        assert_eq!(u.unknown.len(), MAX_UNKNOWN_LINES);
        assert_eq!(u.dropped_unknown, 1);
        assert_eq!(u.days.len(), 1);
        assert_eq!(u.days[0].total(), 150);
        // Exactly at the cap nothing is dropped and the file
        // is simply Ok.
        let mut text = String::from("usage 1\n");
        for i in 0..MAX_UNKNOWN_LINES {
            text.push_str(&format!("future {i}\n"));
        }
        let loaded = recover(Read::Bytes(text.into_bytes()));
        assert!(matches!(loaded, Loaded::Ok(_)), "{loaded:?}");
        assert!(!loaded.needs_backup());
    }

    // Deterministic mutation fuzz (Wave2 Lane F): the parsers
    // read files/network text an elevated process must never
    // crash on. A fixed-seed xorshift mutates a valid seed —
    // replace, insert, delete, truncate, duplicate a line —
    // and every result must parse without panicking and
    // reach a serialize fixed point. No new dependency, and
    // a failure reproduces from the seed alone.
    fn mutate(seed: &str, rng: &mut u64) -> String {
        fn next(rng: &mut u64) -> u64 {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            *rng
        }
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '9', ' ', '\t', '\n', ':', '-', '_', '.', '/', '\\', '"', '{', '}', '[',
            ']', ',', '=', '+', '\u{20ac}', '\u{0}', '\u{7f}',
        ];
        let mut chars: Vec<char> = seed.chars().collect();
        for _ in 0..1 + next(rng) % 6 {
            if chars.is_empty() {
                break;
            }
            let at = (next(rng) as usize) % chars.len();
            match next(rng) % 5 {
                0 => chars[at] = ALPHABET[(next(rng) as usize) % ALPHABET.len()],
                1 => chars.insert(at, ALPHABET[(next(rng) as usize) % ALPHABET.len()]),
                2 => {
                    chars.remove(at);
                }
                3 => chars.truncate(at),
                _ => {
                    // Duplicate the line holding `at`.
                    let start = chars[..at]
                        .iter()
                        .rposition(|c| *c == '\n')
                        .map_or(0, |i| i + 1);
                    let end = chars[at..]
                        .iter()
                        .position(|c| *c == '\n')
                        .map_or(chars.len(), |i| at + i + 1);
                    let line: Vec<char> = chars[start..end].to_vec();
                    for (k, c) in line.into_iter().enumerate() {
                        chars.insert(end + k, c);
                    }
                }
            }
        }
        chars.into_iter().collect()
    }

    #[test]
    fn mutated_history_never_panics_and_round_trips_to_a_fixed_point() {
        let mut u = Usage::default();
        u.add(20_000, "c:\\a.exe", "a.exe", 1_000_000, 200_000);
        u.add(20_000, "c:\\b.exe", "b.exe", 500, 5);
        u.add(20_001, "c:\\a.exe", "a.exe", 7, 8);
        u.add_wire(20_001, 100, 10);
        let seed = format!("{}future line\n", serialize(&u));
        let mut rng = 0x1234_5678_9abc_def0u64;
        for i in 0..4000 {
            let text = mutate(&seed, &mut rng);
            let once = serialize(&parse(&text));
            let twice = serialize(&parse(&once));
            assert_eq!(once, twice, "iteration {i}, input {text:?}");
            let _ = recover(crate::core::config::Read::Bytes(text.into_bytes()));
        }
    }

    #[test]
    fn soak_random_add_trim_round_trip() {
        fn next(rng: &mut u64) -> u64 {
            let mut x = *rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *rng = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        for seed in 1..=6u64 {
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut u = Usage::default();
            let today = 20_500u32;
            for step in 0..3_000 {
                let day = today - 60 + (next(&mut rng) % 90) as u32;
                match next(&mut rng) % 5 {
                    0 => u.add_wire(day, next(&mut rng) % 1_000_000, next(&mut rng) % 1_000_000),
                    1 => u.trim(today),
                    _ => {
                        let app = next(&mut rng) % 80;
                        u.add(
                            day,
                            &format!("c:\\apps\\app{app}.exe"),
                            &format!("app{app}.exe"),
                            next(&mut rng) % 1_000_000,
                            next(&mut rng) % 1_000_000,
                        );
                    }
                }
                if step % 500 == 499 {
                    // Days sorted and unique, always.
                    assert!(u.days.windows(2).all(|w| w[0].day < w[1].day));
                    // Serialize/parse is a fixed point and
                    // keeps the totals.
                    let text = serialize(&u);
                    let back = parse(&text);
                    assert_eq!(serialize(&back), text, "seed {seed} step {step}");
                    assert_eq!(back.total(), u.total());
                    // Ranked apps sum to the grand total
                    // they report (rows only, wire excluded
                    // from both sides).
                    let (ranked, grand) = u.ranked_apps("");
                    let row_sum: u64 = u
                        .days
                        .iter()
                        .flat_map(|d| d.apps.iter())
                        .fold(0u64, |t, a| t.saturating_add(a.down).saturating_add(a.up));
                    assert_eq!(grand, row_sum);
                    assert_eq!(
                        ranked
                            .iter()
                            .fold(0u64, |t, r| t.saturating_add(r.2).saturating_add(r.3)),
                        grand
                    );
                    assert!(ranked.windows(2).all(|w| {
                        w[0].2.saturating_add(w[0].3) >= w[1].2.saturating_add(w[1].3)
                    }));
                    assert!(u.month_total(today) <= u.total());
                    // Trim caps detail and is idempotent.
                    let mut t = u.clone();
                    t.trim(today);
                    assert!(t.days.iter().all(|d| d.apps.len() <= APPS_PER_DAY + 1));
                    assert!(t.days.iter().all(|d| d.day + (KEEP_DAYS as u32) > today));
                    let once = serialize(&t);
                    t.trim(today);
                    assert_eq!(serialize(&t), once, "trim not idempotent");
                }
            }
        }
        // Saturating totals at the extremes, no wrap.
        let mut u = Usage::default();
        u.add(20_000, "c:\\a.exe", "a.exe", u64::MAX, u64::MAX);
        u.add(20_000, "c:\\a.exe", "a.exe", u64::MAX, 1);
        u.add_wire(20_000, u64::MAX, u64::MAX);
        assert_eq!(u.total(), u64::MAX);
        let text = serialize(&u);
        assert_eq!(serialize(&parse(&text)), text);
        // Day math at the edges.
        assert_eq!(local_day(0, -720), 0);
        assert_eq!(local_day(86_400, 0), 1);
        assert_eq!(local_day(u64::MAX, 720), u32::MAX);
        assert_eq!(day_label(0), "1970-01-01");
        assert_eq!(day_label(20_500).len(), 10);
        let _ = day_label(u32::MAX); // must not panic
        for day in [0u32, 1, 365, 20_500, 100_000] {
            let (y, m) = year_month(day);
            assert!((1..=12).contains(&m), "day {day} -> {y}-{m}");
            assert!(day_label(day).starts_with(&format!("{y:04}-{m:02}-")));
        }
    }
}
