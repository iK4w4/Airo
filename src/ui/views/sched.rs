//! The schedule editor: a small form for one app's window of the
//! week. Start and end are typed as HH:MM, days are toggled with
//! one click each, and the rule is either Limit or Boost.

use crate::core::layout::Rect;
use crate::core::settings::{Mode, Schedule};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, body: Rect, path: &str, draft: &Schedule, has_existing: bool) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let w = sc(520).min(body.w - sc(40));
    let h = sc(300).min(body.h - sc(20)).max(sc(120));
    let x = body.x + (body.w - w) / 2;
    let y = body.y + (body.h - h) / 2;
    let panel = Rect::new(x, y, w, h);
    p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
    // Swallow clicks on the panel itself (controls pushed
    // after win): a click on padding must not discard the
    // draft by falling through to a buried control.
    ui.push(panel, Act::None);

    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    p.text(Rect::new(panel.x + sc(20), panel.y + sc(16), panel.w - sc(40), sc(24)), &format!("Schedule for {name}"), p.fonts.title, theme::TEXT);
    p.text(
        Rect::new(panel.x + sc(20), panel.y + sc(44), panel.w - sc(40), sc(18)),
        "The rule applies only during these hours, every week.",
        p.fonts.small,
        theme::FAINT,
    );

    // Mode: Limit or Boost.
    let mut cy = panel.y + sc(76);
    p.text(Rect::new(panel.x + sc(20), cy, sc(80), sc(28)), "Rule", p.fonts.small, theme::MUTED);
    let mut bx = panel.x + sc(110);
    for (mode, label) in [(Mode::Limit, "Limit"), (Mode::Boost, "Boost")] {
        let bw = p.text_width(label, p.fonts.small) + sc(28);
        let on = draft.mode == mode;
        chrome::button(p, ui, Rect::new(bx, cy, bw, sc(28)), label, Act::SchedMode(mode), if on { chrome::BtnStyle::On } else { chrome::BtnStyle::Ghost });
        ui.tip("Click to choose this rule");
        bx += bw + sc(8);
    }
    cy += sc(44);

    // Start and end, typed HH:MM.
    p.text(Rect::new(panel.x + sc(20), cy, sc(80), sc(28)), "From", p.fonts.small, theme::MUTED);
    let fr = Rect::new(panel.x + sc(110), cy, sc(96), sc(28));
    p.round(fr, sc(7), theme::BG, Some(theme::BORDER));
    p.text_center(fr, &min_label(draft.start_min), p.fonts.num, theme::TEXT);
    ui.push(fr, Act::SchedTime(true));
    ui.tip("Click to type the start time (HH:MM)");
    p.text(Rect::new(fr.right() + sc(16), cy, sc(40), sc(28)), "To", p.fonts.small, theme::MUTED);
    let tr = Rect::new(fr.right() + sc(56), cy, sc(96), sc(28));
    p.round(tr, sc(7), theme::BG, Some(theme::BORDER));
    p.text_center(tr, &min_label(draft.end_min), p.fonts.num, theme::TEXT);
    ui.push(tr, Act::SchedTime(false));
    ui.tip("Click to type the end time (HH:MM)");
    cy += sc(44);

    // Days.
    p.text(Rect::new(panel.x + sc(20), cy, sc(80), sc(28)), "Days", p.fonts.small, theme::MUTED);
    let mut dx = panel.x + sc(110);
    for (i, label) in ["M", "T", "W", "T", "F", "S", "S"].iter().enumerate() {
        let on = draft.days & (1 << i) != 0;
        let dr = Rect::new(dx, cy, sc(34), sc(28));
        chrome::button(p, ui, dr, label, Act::SchedDay(1 << i), if on { chrome::BtnStyle::On } else { chrome::BtnStyle::Ghost });
        ui.tip(["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"][i]);
        dx += sc(38);
    }
    cy += sc(48);

    // Summary line, in plain words.
    let summary = format!(
        "{} {} from {} to {}, {}.",
        if draft.mode == Mode::Limit { "Limit" } else { "Boost" },
        name,
        min_label(draft.start_min),
        min_label(draft.end_min),
        draft.days_label().to_lowercase()
    );
    let invalid = draft.days == 0 || draft.start_min == draft.end_min;
    if draft.days == 0 {
        p.text(
            Rect::new(panel.x + sc(20), cy, panel.w - sc(40), sc(20)),
            "No days picked: this schedule would never run.",
            p.fonts.small,
            theme::WARN,
        );
    } else if draft.start_min == draft.end_min {
        p.text(
            Rect::new(panel.x + sc(20), cy, panel.w - sc(40), sc(20)),
            "Start and end are the same: pick a real window.",
            p.fonts.small,
            theme::WARN,
        );
    } else {
        p.text(Rect::new(panel.x + sc(20), cy, panel.w - sc(40), sc(20)), &summary, p.fonts.small, theme::ACCENT_SOFT);
    }

    // Buttons.
    let by = panel.bottom() - sc(52);
    let bw = p.text_width("Save schedule", p.fonts.small) + sc(28);
    let sr = Rect::new(panel.right() - sc(20) - bw, by, bw, sc(32));
    chrome::button(p, ui, sr, "Save schedule", Act::ConfirmAccept, if invalid { chrome::BtnStyle::Ghost } else { chrome::BtnStyle::On });
    ui.tip(if invalid { "Pick days and a real window first" } else { "Save this schedule" });
    let cw = p.text_width("Cancel", p.fonts.small) + sc(28);
    chrome::button(p, ui, Rect::new(sr.x - sc(8) - cw, by, cw, sc(32)), "Cancel", Act::ConfirmCancel, chrome::BtnStyle::Ghost);
    ui.tip("Close without saving");
    if has_existing {
        let rw = p.text_width("Remove", p.fonts.small) + sc(28);
        chrome::button(p, ui, Rect::new(panel.x + sc(20), by, rw, sc(32)), "Remove", Act::ScheduleClear(path.to_string()), chrome::BtnStyle::Ghost);
        ui.tip("Delete this schedule; the app keeps its manual rule");
    }
}

/// "18:00" from minutes of the day.
pub fn min_label(m: u16) -> String {
    format!("{:02}:{:02}", (m / 60).min(23), m % 60)
}

/// Parse "HH:MM" (or "H:MM", or "HHMM") into minutes of the day.
pub fn parse_min(s: &str) -> Option<u16> {
    let s = s.trim();
    let (h, m) = if let Some((h, m)) = s.split_once(':') {
        (h.trim().parse::<u16>().ok()?, m.trim().parse::<u16>().ok()?)
    } else if s.len() == 4 && s.is_ascii() {
        // Byte-slicing a 4-byte non-ASCII string (the prompt
        // accepts any text) would split a character and panic.
        (s[..2].parse::<u16>().ok()?, s[2..].parse::<u16>().ok()?)
    } else {
        return None;
    };
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// The schedule editor's draft: a new one for this path, or the
/// existing one for it.
pub fn draft_for(schedules: &[Schedule], path: &str) -> Schedule {
    schedules
        .iter()
        .find(|s| s.path == path)
        .cloned()
        .unwrap_or(Schedule {
            path: path.to_string(),
            mode: Mode::Limit,
            start_min: 18 * 60,
            end_min: 23 * 60,
            days: 0x7f,
            enabled: true,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_parse_and_format() {
        assert_eq!(parse_min("18:00"), Some(1080));
        assert_eq!(parse_min("6:30"), Some(390));
        assert_eq!(parse_min("0630"), Some(390));
        assert_eq!(parse_min("24:00"), None);
        assert_eq!(parse_min("12:60"), None);
        assert_eq!(parse_min("nope"), None);
        assert_eq!(min_label(1080), "18:00");
        assert_eq!(min_label(0), "00:00");
        assert_eq!(min_label(1439), "23:59");
    }

    #[test]
    fn draft_defaults_to_evening_limit() {
        let d = draft_for(&[], "c:\\steam.exe");
        assert_eq!(d.mode, Mode::Limit);
        assert_eq!(d.start_min, 1080);
        assert_eq!(d.end_min, 1380);
        assert_eq!(d.days, 0x7f);
        assert!(d.enabled);
    }

    #[test]
    fn draft_reuses_an_existing_schedule() {
        let existing = Schedule {
            path: "c:\\steam.exe".into(),
            mode: Mode::Boost,
            start_min: 600,
            end_min: 700,
            days: 0x1f,
            enabled: true,
        };
        let d = draft_for(std::slice::from_ref(&existing), "c:\\steam.exe");
        assert_eq!(d, existing);
    }
}
