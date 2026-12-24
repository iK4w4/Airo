//! Schedules: a rule that only applies during a window of the
//! week. Pure resolution, so the effective rules can be computed
//! and tested without a clock or a network.

use std::collections::HashMap;

use crate::core::settings::{Mode, Schedule};

/// Effective modes: the saved manual rules, with every schedule
/// that is in force at this local time laid over the top.
///
/// A schedule is the more specific rule (it names hours), so while
/// it is active it decides the app's mode; when the window closes
/// the app falls back to whatever manual rule it had. A schedule
/// for an app with no manual rule is simply a temporary rule.
pub fn resolve(
    modes: &HashMap<String, Mode>,
    schedules: &[Schedule],
    weekday: u8,
    minute: u16,
) -> HashMap<String, Mode> {
    let mut out = modes.clone();
    for sc in schedules {
        if sc.active(weekday, minute) && sc.mode != Mode::Free {
            out.insert(sc.path.clone(), sc.mode);
        }
    }
    out
}

/// The schedule firing for this path right now, if one is.
/// Last active wins, exactly as resolve() applies them: the
/// schedule the UI names must be the one being enforced.
pub fn firing<'a>(
    schedules: &'a [Schedule],
    path: &str,
    weekday: u8,
    minute: u16,
) -> Option<&'a Schedule> {
    schedules
        .iter()
        .rev()
        .find(|s| s.path == path && s.active(weekday, minute))
}

/// Minutes until this schedule's window closes, for "until 23:00"
/// style copy. None when it is not in force right now — disabled
/// and wrong-day schedules have no countdown.
pub fn minutes_left(sc: &Schedule, weekday: u8, minute: u16) -> Option<u16> {
    if !sc.active(weekday, minute) {
        return None;
    }
    if sc.start_min < sc.end_min {
        if minute >= sc.start_min && minute < sc.end_min {
            Some(sc.end_min - minute)
        } else {
            None
        }
    } else if minute >= sc.start_min {
        Some(1440 - minute + sc.end_min)
    } else if minute < sc.end_min {
        Some(sc.end_min - minute)
    } else {
        None
    }
}

/// Local weekday (0 = Monday) and minute of the day from a Unix
/// timestamp and a UTC offset in minutes. Pure, so the schedule
/// clock is testable without touching the system time zone.
pub fn local_parts(unix_secs: u64, offset_min: i32) -> (u8, u16) {
    let local = unix_secs as i64 + offset_min as i64 * 60;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400) as u32;
    // 1970-01-01 was a Thursday; Monday is 0, so Thursday is 3.
    let weekday = ((days + 3).rem_euclid(7)) as u8;
    (weekday, (rem / 60) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sc(path: &str, mode: Mode, start: u16, end: u16, days: u8) -> Schedule {
        Schedule {
            path: path.into(),
            mode,
            start_min: start,
            end_min: end,
            days,
            enabled: true,
        }
    }

    #[test]
    fn inactive_schedule_leaves_the_manual_rule_alone() {
        let mut modes = HashMap::new();
        modes.insert("c:\\steam.exe".to_string(), Mode::Boost);
        let s = vec![sc("c:\\steam.exe", Mode::Limit, 1080, 1380, 0x7f)];
        // 10:00 — outside the window.
        let eff = resolve(&modes, &s, 0, 600);
        assert_eq!(eff["c:\\steam.exe"], Mode::Boost);
        // 19:00 — inside: the schedule decides.
        let eff = resolve(&modes, &s, 0, 1140);
        assert_eq!(eff["c:\\steam.exe"], Mode::Limit);
    }

    #[test]
    fn schedule_works_for_an_app_with_no_manual_rule() {
        let modes = HashMap::new();
        let s = vec![sc("c:\\steam.exe", Mode::Limit, 1080, 1380, 0x7f)];
        let eff = resolve(&modes, &s, 2, 1200);
        assert_eq!(eff["c:\\steam.exe"], Mode::Limit);
        assert!(resolve(&modes, &s, 2, 100).is_empty());
    }

    #[test]
    fn weekday_mask_is_respected() {
        let modes = HashMap::new();
        let s = vec![sc("c:\\x.exe", Mode::Limit, 0, 600, 0x1f)]; // weekdays
        assert!(resolve(&modes, &s, 4, 100).contains_key("c:\\x.exe")); // Friday
        assert!(!resolve(&modes, &s, 5, 100).contains_key("c:\\x.exe")); // Saturday
    }

    #[test]
    fn firing_names_the_schedule() {
        let s = vec![sc("c:\\x.exe", Mode::Limit, 1080, 1380, 0x7f)];
        assert!(firing(&s, "c:\\x.exe", 0, 1200).is_some());
        assert!(firing(&s, "c:\\y.exe", 0, 1200).is_none());
        assert!(firing(&s, "c:\\x.exe", 0, 60).is_none());
    }

    #[test]
    fn minutes_left_counts_to_the_end_of_the_window() {
        let day = sc("x", Mode::Limit, 1080, 1380, 0x7f);
        assert_eq!(minutes_left(&day, 0, 1080), Some(300));
        assert_eq!(minutes_left(&day, 0, 1379), Some(1));
        assert_eq!(minutes_left(&day, 0, 600), None);
        // Wrapping: 22:00 -> 06:00.
        let night = sc("x", Mode::Limit, 1320, 360, 0x7f);
        assert_eq!(minutes_left(&night, 0, 1320), Some(480));
        assert_eq!(minutes_left(&night, 0, 1439), Some(361));
        assert_eq!(minutes_left(&night, 0, 0), Some(360));
        assert_eq!(minutes_left(&night, 0, 359), Some(1));
        assert_eq!(minutes_left(&night, 0, 600), None);
    }

    #[test]
    fn local_parts_maps_epoch_to_weekday_and_minute() {
        // 1970-01-01 00:00 UTC was a Thursday (weekday 3).
        assert_eq!(local_parts(0, 0), (3, 0));
        // 2026-12-21 00:00 UTC is a Monday (weekday 0).
        let monday = 20_808u64 * 86_400;
        assert_eq!(local_parts(monday, 0), (0, 0));
        assert_eq!(local_parts(monday + 13 * 3600 + 30 * 60, 0), (0, 810));
        // A +02:00 offset moves 23:00 UTC to 01:00 the next day.
        assert_eq!(local_parts(monday + 23 * 3600, 120), (1, 60));
        // A negative offset moves 01:00 UTC back to the previous day.
        assert_eq!(local_parts(monday + 3600, -120), (6, 1380));
    }
}
