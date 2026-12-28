//! The schedule editor: a small form for one app's window of the
//! week. Start and end are typed as HH:MM, days are toggled with
//! one click each, and the rule is either Limit or Boost.

use crate::core::layout::{self, Rect};
use crate::core::settings::{Mode, Schedule};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{panel_rect, sc as scale_px, Act, UiState};
use super::super::theme;

pub fn draw(
    p: &Paint,
    ui: &mut UiState,
    body: Rect,
    path: &str,
    draft: &Schedule,
    has_existing: bool,
) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    // Clamped inside the body (the old sc(120) floor could
    // overshoot over the status bar); the layout compresses
    // to the panel it gets instead of the summary painting
    // over the button row at minimum height with a banner.
    let panel = panel_rect(body, sc(520), sc(300), sc(40), sc(20));
    let lay = sched_layout(panel.h, s);
    p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
    // Swallow clicks on the panel itself (controls pushed
    // after win): a click on padding must not discard the
    // draft by falling through to a buried control.
    ui.push(panel, Act::None);

    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    p.text(
        Rect::new(
            panel.x + sc(20),
            panel.y + lay.title_y,
            panel.w - sc(40),
            sc(24),
        ),
        &format!("Schedule for {name}"),
        p.fonts.title,
        theme::TEXT,
    );
    if lay.subtitle {
        p.text(
            Rect::new(panel.x + sc(20), panel.y + sc(44), panel.w - sc(40), sc(18)),
            "The rule applies only during these hours, every week.",
            p.fonts.small,
            theme::FAINT,
        );
    }

    // Mode: Limit or Boost.
    let mut cy = panel.y + lay.row_tops[0];
    p.text(
        Rect::new(panel.x + sc(20), cy, sc(80), lay.row_h),
        "Rule",
        p.fonts.small,
        theme::MUTED,
    );
    // The content column fits the panel it gets: at 200%
    // in a clamped window the natural row painted the
    // Enabled switch past the panel edge (or hid it), the
    // end-time field past the inner edge, and Sunday off
    // the panel entirely. Widths shrink, labels ellipsize,
    // every control stays reachable.
    let content_x = panel.x + sc(110);
    let content_w = (panel.right() - sc(20) - content_x).max(0);
    let ew = p.text_width("Enabled", p.fonts.text) + sc(8) + sc(36);
    let mode_labels = [(Mode::Limit, "Limit"), (Mode::Boost, "Boost")];
    let natural: Vec<i32> = mode_labels
        .iter()
        .map(|(_, label)| p.text_width(label, p.fonts.small) + sc(28))
        .chain([ew])
        .collect();
    let shrunk: Vec<i32> = mode_labels
        .iter()
        .map(|(_, label)| p.text_width(label, p.fonts.small) + sc(12))
        .chain([ew])
        .collect();
    let (widths, gap) = layout::fit_row_widths(&natural, &shrunk, content_w, sc(8));
    let mut bx = content_x;
    for ((mode, label), bw) in mode_labels.into_iter().zip(&widths) {
        let on = draft.mode == mode;
        chrome::button(
            p,
            ui,
            Rect::new(bx, cy, *bw, lay.row_h),
            label,
            Act::SchedMode(mode),
            if on {
                chrome::BtnStyle::On
            } else {
                chrome::BtnStyle::Ghost
            },
        );
        ui.tip("Choose this rule");
        bx += bw + gap;
    }
    // Enabled switch, dead-center in the Rule row: a
    // disabled schedule used to be impossible to re-enable
    // here: Save kept it off and nothing on the panel said
    // so. The label is part of the switch rect; the ring
    // hugs the switch itself. Right-aligned when the
    // natural row fits, fitted in sequence when it does not.
    let er = if widths == natural {
        Rect::new(panel.right() - sc(20) - ew, cy, ew, lay.row_h)
    } else {
        Rect::new(bx, cy, widths[2], lay.row_h)
    };
    if er.w >= sc(36) {
        chrome::switch_labeled(p, ui, er, "Enabled", draft.enabled, Act::SchedEnabled);
        ui.tip(if draft.enabled {
            "This schedule runs in its window. Click to turn it off without deleting it"
        } else {
            "This schedule is off and never runs. Click to turn it on"
        });
    }
    cy = panel.y + lay.row_tops[1];

    // Start and end, typed HH:MM.
    p.text(
        Rect::new(panel.x + sc(20), cy, sc(80), lay.row_h),
        "From",
        p.fonts.small,
        theme::MUTED,
    );
    let (widths, _) = layout::fit_row_widths(
        &[sc(96), sc(56), sc(96)],
        &[sc(72), sc(40), sc(72)],
        content_w,
        0,
    );
    let fr = Rect::new(content_x, cy, widths[0], lay.row_h);
    p.round(fr, sc(7), theme::BG, Some(theme::BORDER));
    p.text_center(fr, &min_label(draft.start_min), p.fonts.num, theme::TEXT);
    ui.push(fr, Act::SchedTime(true));
    ui.tip("Type the start time (HH:MM)");
    p.text(
        Rect::new(
            fr.right() + sc(16),
            cy,
            (widths[1] - sc(16)).max(0),
            lay.row_h,
        ),
        "To",
        p.fonts.small,
        theme::MUTED,
    );
    let tr = Rect::new(fr.right() + widths[1], cy, widths[2], lay.row_h);
    p.round(tr, sc(7), theme::BG, Some(theme::BORDER));
    p.text_center(tr, &min_label(draft.end_min), p.fonts.num, theme::TEXT);
    ui.push(tr, Act::SchedTime(false));
    ui.tip("Type the end time (HH:MM)");
    cy = panel.y + lay.row_tops[2];

    // Days.
    p.text(
        Rect::new(panel.x + sc(20), cy, sc(80), lay.row_h),
        "Days",
        p.fonts.small,
        theme::MUTED,
    );
    let (widths, gap) = layout::fit_row_widths(&[sc(34); 7], &[sc(26); 7], content_w, sc(4));
    let mut dx = content_x;
    for (i, label) in ["M", "T", "W", "T", "F", "S", "S"].iter().enumerate() {
        let on = draft.days & (1 << i) != 0;
        let dr = Rect::new(dx, cy, widths[i], lay.row_h);
        chrome::button(
            p,
            ui,
            dr,
            label,
            Act::SchedDay(1 << i),
            if on {
                chrome::BtnStyle::On
            } else {
                chrome::BtnStyle::Ghost
            },
        );
        ui.tip(
            [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday",
            ][i],
        );
        dx += widths[i] + gap;
    }
    cy = panel.y + lay.summary_y.unwrap_or(lay.button_y);

    // Summary line, in plain words.
    let summary = format!(
        "{} {} from {} to {}, {}.",
        if draft.mode == Mode::Limit {
            "Limit"
        } else {
            "Boost"
        },
        name,
        min_label(draft.start_min),
        min_label(draft.end_min),
        draft.days_label().to_lowercase()
    );
    let invalid = draft.days == 0 || draft.start_min == draft.end_min;
    if lay.summary_y.is_some() {
        let (line, color) = if draft.days == 0 {
            (
                "No days picked: this schedule would never run.".to_string(),
                theme::WARN,
            )
        } else if draft.start_min == draft.end_min {
            (
                "Start and end are the same: pick a real window.".to_string(),
                theme::WARN,
            )
        } else if !draft.enabled {
            (
                "This schedule is off: it never runs until Enabled is on.".to_string(),
                theme::WARN,
            )
        } else {
            (summary, theme::ACCENT_SOFT)
        };
        let line_r = Rect::new(panel.x + sc(20), cy, panel.w - sc(40), sc(20));
        p.text(line_r, &line, p.fonts.small, color);
        // An ellipsized summary (a long app name) keeps its
        // full text one hover — or one Tab — away.
        if p.text_width(&line, p.fonts.small) > line_r.w {
            ui.push(line_r, Act::Info("sched-summary"));
            ui.tip(line);
        }
    }
    // Clamped too short for the summary line: the controls
    // keep the room, nothing overlaps.

    // Buttons: Remove at the left, Cancel and Save at the
    // right when they fit; fitted in sequence when a
    // clamped panel cannot hold all three naturally.
    let by = panel.y + lay.button_y;
    let save_w = p.text_width("Save schedule", p.fonts.small) + sc(28);
    let cancel_w = p.text_width("Cancel", p.fonts.small) + sc(28);
    let remove_w = p.text_width("Remove", p.fonts.small) + sc(28);
    let inner_w = (panel.w - sc(40)).max(0);
    let natural: Vec<i32> = if has_existing {
        vec![remove_w, cancel_w, save_w]
    } else {
        vec![cancel_w, save_w]
    };
    let shrunk: Vec<i32> = natural.iter().map(|&w| w - sc(16)).collect();
    let (widths, gap) = layout::fit_row_widths(&natural, &shrunk, inner_w, sc(8));
    let mut bx = panel.x + sc(20);
    let mut wi = 0;
    if has_existing {
        chrome::button(
            p,
            ui,
            Rect::new(bx, by, widths[wi], lay.button_h),
            "Remove",
            Act::ScheduleClear(path.to_string()),
            chrome::BtnStyle::Ghost,
        );
        ui.tip("Delete this schedule; the app keeps its manual rule");
        bx += widths[wi] + gap;
        wi += 1;
    }
    if widths == natural {
        // Right-aligned pair, exact old geometry.
        bx = panel.right() - sc(20) - cancel_w - sc(8) - save_w;
    }
    chrome::button(
        p,
        ui,
        Rect::new(bx, by, widths[wi], lay.button_h),
        "Cancel",
        Act::SchedCancel,
        chrome::BtnStyle::Ghost,
    );
    ui.tip("Close without saving");
    bx += widths[wi] + gap;
    wi += 1;
    chrome::button(
        p,
        ui,
        Rect::new(bx, by, widths[wi], lay.button_h),
        "Save schedule",
        Act::SchedSave,
        if invalid {
            chrome::BtnStyle::Disabled
        } else {
            chrome::BtnStyle::On
        },
    );
    ui.tip(if invalid {
        "Pick days and a real window first"
    } else {
        "Save this schedule"
    });
}

/// Vertical layout of the schedule editor at a given panel
/// height. Full size is the old layout; a shorter panel
/// compresses row pitch first — at minimum height with a
/// banner the summary used to overlap the button row by
/// sc(6), sc(12) at 200% — then yields the summary, the
/// subtitle and row height, so nothing ever overlaps and
/// the buttons stay inside the panel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SchedLayout {
    title_y: i32,
    subtitle: bool,
    row_tops: [i32; 3],
    row_h: i32,
    summary_y: Option<i32>,
    button_y: i32,
    button_h: i32,
}

fn sched_layout(panel_h: i32, s: f32) -> SchedLayout {
    let sc = |v: i32| scale_px(v, s);
    let mut header_h = sc(76);
    let mut pitches = [sc(44), sc(44), sc(48)];
    let mut row_h = sc(28);
    let mut summary = true;
    let mut summary_gap = sc(16);
    let mut subtitle = true;
    let mut button_h = sc(32);
    let mut button_pad = sc(20);
    let total = |header_h: i32,
                 pitches: [i32; 3],
                 summary: bool,
                 summary_gap: i32,
                 button_h: i32,
                 button_pad: i32| {
        header_h
            + pitches.iter().sum::<i32>()
            + if summary { sc(20) + summary_gap } else { 0 }
            + button_h
            + button_pad
    };
    let over = |header_h, pitches, summary, summary_gap, button_h, button_pad| {
        total(
            header_h,
            pitches,
            summary,
            summary_gap,
            button_h,
            button_pad,
        ) > panel_h
    };
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        summary_gap = sc(8);
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        pitches = [sc(38), sc(38), sc(42)];
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        header_h = sc(68);
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        pitches = [sc(34), sc(34), sc(38)];
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        header_h = sc(64);
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        pitches = [sc(32), sc(32), sc(36)];
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        summary = false;
        summary_gap = 0;
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        subtitle = false;
        header_h = sc(46);
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        row_h = sc(24);
        pitches = [sc(28), sc(28), sc(32)];
        button_h = sc(28);
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        header_h = sc(42);
        row_h = sc(20);
        pitches = [sc(24), sc(24), sc(28)];
        button_h = sc(24);
        button_pad = sc(12);
    }
    // Extreme clamp: rows and header shrink to whatever is
    // left rather than painting past the bottom border.
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        let excess = total(
            header_h,
            pitches,
            summary,
            summary_gap,
            button_h,
            button_pad,
        ) - panel_h;
        let cut = ((excess + 2) / 3).min(row_h);
        row_h -= cut;
        for pitch in &mut pitches {
            *pitch = (*pitch - cut).max(row_h);
        }
    }
    if over(
        header_h,
        pitches,
        summary,
        summary_gap,
        button_h,
        button_pad,
    ) {
        let excess = total(
            header_h,
            pitches,
            summary,
            summary_gap,
            button_h,
            button_pad,
        ) - panel_h;
        let cut = excess.min(header_h);
        header_h -= cut;
        button_h = (button_h - (excess - cut)).max(0);
        button_pad = 0;
    }
    let row_tops = [
        header_h,
        header_h + pitches[0],
        header_h + pitches[0] + pitches[1],
    ];
    SchedLayout {
        title_y: sc(16).min(((header_h - sc(24)) / 2).max(0)),
        subtitle,
        row_tops,
        row_h,
        summary_y: summary.then_some(row_tops[2] + pitches[2]),
        button_y: panel_h - button_pad - button_h,
        button_h,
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
    fn schedule_content_fits_every_clamped_panel() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for panel_h in (0..=scale_px(400, s)).step_by(5) {
                let lay = sched_layout(panel_h, s);
                // Rows never overlap each other or the header.
                assert!(lay.row_tops[0] >= 0, "scale {s} h {panel_h}");
                assert!(
                    lay.row_tops[1] >= lay.row_tops[0] + lay.row_h,
                    "scale {s} h {panel_h}: {lay:?}"
                );
                assert!(
                    lay.row_tops[2] >= lay.row_tops[1] + lay.row_h,
                    "scale {s} h {panel_h}: {lay:?}"
                );
                // Summary clears the button row; buttons are
                // inside the panel.
                if let Some(y) = lay.summary_y {
                    assert!(y >= lay.row_tops[2] + lay.row_h, "scale {s} h {panel_h}");
                    assert!(
                        y + scale_px(20, s) <= lay.button_y,
                        "scale {s} h {panel_h}: {lay:?}"
                    );
                }
                assert!(lay.button_y >= lay.row_tops[2] + lay.row_h || lay.button_h == 0);
                assert!(
                    lay.button_y + lay.button_h <= panel_h,
                    "scale {s} h {panel_h}"
                );
                if lay.subtitle {
                    assert!(lay.row_tops[0] >= scale_px(62, s), "scale {s} h {panel_h}");
                }
            }
            // Full size is the old layout exactly.
            let lay = sched_layout(scale_px(300, s), s);
            assert_eq!(
                lay.row_tops,
                [scale_px(76, s), scale_px(120, s), scale_px(164, s)]
            );
            assert_eq!(lay.summary_y, Some(scale_px(212, s)));
            assert_eq!(lay.button_y, scale_px(248, s));
            // Minimum height with a two-line banner: the
            // summary used to overlap the buttons by sc(6)
            // (sc(12) at 200%); now pitch compresses and the
            // summary stays, clear of the buttons.
            let body_h = scale_px(500, s)
                - scale_px(56, s)
                - scale_px(52, s)
                - scale_px(30, s)
                - scale_px(64, s);
            let panel_h = scale_px(300, s).min(body_h - scale_px(20, s));
            let lay = sched_layout(panel_h, s);
            let summary_y = lay.summary_y.expect("summary kept at minimum height");
            assert!(
                summary_y + scale_px(20, s) <= lay.button_y,
                "scale {s}: {lay:?}"
            );
        }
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
    fn draft_keeps_a_disabled_schedule_disabled_until_toggled() {
        // The Enabled switch flips draft.enabled; opening
        // the editor alone must not silently re-enable (or
        // keep hiding) an off schedule.
        let mut existing = Schedule {
            path: "c:\\steam.exe".into(),
            mode: Mode::Limit,
            start_min: 600,
            end_min: 700,
            days: 0x1f,
            enabled: false,
        };
        let mut d = draft_for(std::slice::from_ref(&existing), "c:\\steam.exe");
        assert!(!d.enabled);
        d.enabled = !d.enabled;
        assert!(d.enabled);
        existing.enabled = true;
        assert_eq!(d, existing);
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
