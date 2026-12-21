//! Daily usage: bytes moved per day and per app, kept as a
//! small rolling history beside the exe. Pure arithmetic and
//! text, so the rollover and the export are testable.

/// Days of history kept. 30 days is a month of "what used my
/// connection", which is what the question is always about.
pub const KEEP_DAYS: usize = 30;
/// Apps kept per day; the tail is folded into "Other" so one
/// noisy day cannot grow the file without bound.
pub const APPS_PER_DAY: usize = 40;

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
    pub fn total(&self) -> u64 {
        if self.wire_known {
            self.wire_down + self.wire_up
        } else {
            self.row_total()
        }
    }

    pub fn row_total(&self) -> u64 {
        self.apps.iter().map(|a| a.down + a.up).sum()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub days: Vec<Day>,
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
                            a.down += down;
                            a.up += up;
                            if !name.is_empty() {
                                a.name = name.to_string();
                            }
                            return;
                        }
                    }
                }
            }
        }
        let di = match self.days.iter().position(|d| d.day == day) {
            Some(i) => i,
            None => {
                self.days.push(Day { day, ..Day::default() });
                self.days.sort_by_key(|d| d.day);
                self.days.iter().position(|d| d.day == day).unwrap()
            }
        };
        let d = &mut self.days[di];
        let ai = match d.apps.iter().position(|a| a.path == path) {
            Some(i) => {
                let a = &mut d.apps[i];
                a.down += down;
                a.up += up;
                if !name.is_empty() {
                    a.name = name.to_string();
                }
                i
            }
            None => {
                d.apps.push(DayApp { path: path.to_string(), name: name.to_string(), down, up });
                d.apps.len() - 1
            }
        };
        self.hint = Some((di, ai));
    }

    /// Charge wire bytes to a day (see Day::wire_down).
    pub fn add_wire(&mut self, day: u32, down: u64, up: u64) {
        if down == 0 && up == 0 {
            return;
        }
        let di = match self.days.iter().position(|d| d.day == day) {
            Some(i) => i,
            None => {
                self.days.push(Day { day, ..Day::default() });
                self.days.sort_by_key(|d| d.day);
                self.days.iter().position(|d| d.day == day).unwrap()
            }
        };
        let d = &mut self.days[di];
        if d.loaded && !d.wire_known {
            // First wire bytes for a day an older build already
            // counted per-app: seed from the rows, or today and
            // the budget would drop to only what crossed since
            // the upgrade.
            d.wire_down = d.apps.iter().map(|a| a.down).sum();
            d.wire_up = d.apps.iter().map(|a| a.up).sum();
            d.loaded = false;
        }
        d.wire_down += down;
        d.wire_up += up;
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
        self.days.retain(|d| d.day + KEEP_DAYS as u32 > today);
        for d in &mut self.days {
            let real = d.apps.iter().filter(|a| !a.path.is_empty()).count();
            if real <= APPS_PER_DAY {
                continue;
            }
            d.apps.sort_by_key(|a| std::cmp::Reverse(a.down + a.up));
            let mut kept: Vec<DayApp> = Vec::with_capacity(APPS_PER_DAY + 1);
            let (mut od, mut ou) = (0u64, 0u64);
            for a in d.apps.drain(..) {
                if a.path.is_empty() {
                    od += a.down;
                    ou += a.up;
                } else if kept.len() < APPS_PER_DAY {
                    kept.push(a);
                } else {
                    od += a.down;
                    ou += a.up;
                }
            }
            kept.push(DayApp { path: String::new(), name: "Other".into(), down: od, up: ou });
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
            .map(|d| d.total())
            .sum()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn total(&self) -> u64 {
        self.days.iter().map(|d| d.total()).sum()
    }

    /// The busiest apps over the whole window, biggest first.
    pub fn top_apps(&self, limit: usize) -> Vec<(String, String, u64, u64)> {
        let mut agg: std::collections::HashMap<String, (String, u64, u64)> = std::collections::HashMap::new();
        for d in &self.days {
            for a in &d.apps {
                let e = agg.entry(a.path.clone()).or_insert_with(|| (a.name.clone(), 0, 0));
                e.1 += a.down;
                e.2 += a.up;
                if !a.name.is_empty() {
                    e.0 = a.name.clone();
                }
            }
        }
        let mut v: Vec<(String, String, u64, u64)> = agg.into_iter().map(|(p, (n, d, u))| (p, n, d, u)).collect();
        v.sort_by(|a, b| (b.2 + b.3).cmp(&(a.2 + a.3)).then(a.0.cmp(&b.0)));
        v.truncate(limit);
        v
    }
}

/// Days since the Unix epoch for a local timestamp (seconds +
/// offset in minutes), floored to the local day.
pub fn local_day(unix_secs: u64, offset_min: i32) -> u32 {
    let local = unix_secs as i64 + offset_min as i64 * 60;
    local.div_euclid(86_400) as u32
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

/// CSV export: one row per app per day, newest day first.
/// Paths are quoted and internal quotes doubled, so a comma in a
/// folder name cannot shift a column.
pub fn export_csv(u: &Usage) -> String {
    let mut out = String::from("day,app,path,down_bytes,up_bytes,total_bytes\n");
    let mut days = u.days.clone();
    days.sort_by_key(|d| std::cmp::Reverse(d.day));
    for d in &days {
        let label = day_label(d.day);
        let mut apps = d.apps.clone();
        apps.sort_by_key(|a| std::cmp::Reverse(a.down + a.up));
        for a in &apps {
            out.push_str(&format!(
                "{},{},{},{},{},{}\n",
                label,
                csv_field(&a.name),
                csv_field(&a.path),
                a.down,
                a.up,
                a.down + a.up
            ));
        }
    }
    out
}

fn csv_field(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Text form beside the exe: one line per app per day, tab
/// separated, path hex-encoded so nothing can break a line.
pub fn serialize(u: &Usage) -> String {
    let mut out = String::from("usage 1\n");
    let mut days = u.days.clone();
    days.sort_by_key(|d| d.day);
    for d in &days {
        if d.wire_known {
            out.push_str(&format!("wire {} {} {}\n", d.day, d.wire_down, d.wire_up));
        }
        for a in &d.apps {
            // The folded "Other" row has no path; "-" is its
            // token, because an empty hex token does not parse
            // back and the row would vanish on reload.
            let path_token = if a.path.is_empty() { "-".to_string() } else { crate::core::codec::hex(&a.path) };
            out.push_str(&format!(
                "{} {} {} {} {}\n",
                d.day,
                path_token,
                a.down,
                a.up,
                crate::core::codec::hex(&a.name)
            ));
        }
    }
    out
}

pub fn parse(text: &str) -> Usage {
    let mut u = Usage::default();
    for line in text.lines() {
        let mut it = line.split(' ');
        match it.next() {
            Some("usage") => {}
            Some("wire") => {
                let day: u32 = match it.next().and_then(|v| v.parse().ok()) {
                    Some(v) => v,
                    None => continue,
                };
                let down: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let up: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                u.add_wire(day, down, up);
            }
            Some(day) => {
                let day: u32 = match day.parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let path = match it.next() {
                    Some("-") => String::new(),
                    Some(tok) => match crate::core::codec::dehex(tok) {
                        Some(p) => p,
                        None => continue,
                    },
                    None => continue,
                };
                let down: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let up: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let name = it.next().and_then(crate::core::codec::dehex).unwrap_or_default();
                u.add(day, &path, &name, down, up);
            }
            None => {}
        }
    }
    for d in &mut u.days {
        d.loaded = true;
    }
    u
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
        assert_eq!(u.days.first().unwrap().day, 30);
        assert_eq!(u.days.last().unwrap().day, 59);
    }

    #[test]
    fn trim_folds_the_tail_into_other() {
        let mut u = Usage::default();
        for i in 0..60 {
            u.add(5, &format!("c:\\app{i}.exe"), &format!("app{i}"), (i as u64 + 1) * 100, 0);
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
            u.add(5, &format!("c:\\app{i}.exe"), &format!("app{i}"), (i as u64 + 1) * 100, 0);
        }
        u.trim(5);
        let once = u.days[0].clone();
        for _ in 0..10 {
            u.trim(5);
        }
        assert_eq!(u.days[0], once);
        assert_eq!(u.days[0].apps.iter().filter(|a| a.name == "Other").count(), 1);
    }

    #[test]
    fn wire_total_wins_over_row_sum_and_round_trips() {
        // Behind a VPN the rows sum past the wire; the budget
        // must count the wire.
        let mut u = Usage::default();
        u.add(7, "c:\\vpn.exe", "vpn", 1000, 0);
        u.add(7, "c:\\app.exe", "app", 1000, 0);
        u.add_wire(7, 1000, 0);
        assert_eq!(u.days[0].row_total(), 2000);
        assert_eq!(u.days[0].total(), 1000);
        let back = parse(&serialize(&u));
        assert_eq!(back.days[0].total(), 1000);
        assert!(back.days[0].wire_known);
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
    fn other_row_survives_a_round_trip() {
        let mut u = Usage::default();
        for i in 0..60 {
            u.add(5, &format!("c:\\app{i}.exe"), &format!("app{i}"), (i as u64 + 1) * 100, 0);
        }
        u.trim(5);
        let back = parse(&serialize(&u));
        assert_eq!(back.total(), u.total(), "folded bytes must not vanish on reload");
        assert!(back.days[0].apps.iter().any(|a| a.name == "Other" && a.path.is_empty()));
    }

    #[test]
    fn top_apps_sums_across_days() {
        let mut u = Usage::default();
        u.add(1, "c:\\a.exe", "a.exe", 100, 0);
        u.add(2, "c:\\a.exe", "a.exe", 500, 0);
        u.add(2, "c:\\b.exe", "b.exe", 900, 0);
        let top = u.top_apps(5);
        assert_eq!(top[0].1, "b.exe");
        assert_eq!(top[1].1, "a.exe");
        assert_eq!(top[1].2, 600);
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
    fn day_label_is_iso() {
        assert_eq!(day_label(20_808), "2026-12-21");
        assert_eq!(day_label(0), "1970-01-01");
    }
}
