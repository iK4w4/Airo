//! The app detail panel: one app's six-minute graph, its rules,
//! its schedule, and the actions that belong to it. Drawn over
//! the Apps list, so the list keeps its place behind it.

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::settings::Mode;
use crate::model::{AppRow, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{panel_rect, sc as scale_px, Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, row: &AppRow) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    // Clamped inside the body: the old sc(240) floor let the
    // panel overshoot over the status bar when the work area
    // capped the window below the scaled minimum. Content
    // compresses to the panel it gets (see detail_layout).
    let panel = panel_rect(body, sc(760), (body.h - pad * 2).max(0), pad * 2, pad * 2);
    let lines_wanted =
        i32::from(row.scheduled.is_some()) + i32::from(snap.schedule_for(&row.path).is_some());
    let lay = detail_layout(panel.h, s, lines_wanted);
    p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
    // The panel itself swallows clicks: only a click outside it
    // (on the list behind) closes it.
    ui.push(panel, Act::None);

    // Header: name, state, close. Title and close center
    // in the header band as bounding rects: fixed sc(14) /
    // sc(13) tops drifted a pixel apart at 125%/175%.
    let name = strip_exe(&row.name);
    let header = Rect::new(panel.x, panel.y, panel.w, lay.header_h);
    // An extreme-clamped header shorter than the title
    // keeps both at the panel top instead of above it.
    let mut title_r =
        Rect::new(panel.x + sc(20), 0, panel.w - sc(80), sc(26)).center_in(header, sc(26));
    title_r.y = title_r.y.max(panel.y);
    p.text(title_r, name, p.fonts.title, theme::TEXT);
    if p.text_width(name, p.fonts.title) > title_r.w {
        ui.push(title_r, Act::Info("detail-title"));
        ui.tip(name.to_string());
    }
    let mut close =
        Rect::new(panel.right() - sc(20) - sc(28), 0, sc(28), sc(28)).center_in(header, sc(28));
    close.y = close.y.max(panel.y);
    let ci = ui.next();
    p.text_center(
        close,
        "\u{2715}",
        p.fonts.text,
        if ui.hovered(ci) {
            theme::TEXT
        } else {
            theme::MUTED
        },
    );
    ui.push(close, Act::AppDetailClose);
    ui.tip("Close");

    let mut y = panel.y + lay.header_h;

    // Six-minute graph, shrunk or dropped before anything
    // else when the panel is clamped short.
    let gh = lay.graph_h;
    if gh > 0 {
        let gr = Rect::new(panel.x + sc(20), y, panel.w - sc(40), gh);
        p.round(gr, sc(8), theme::BG, Some(theme::BORDER));
        p.text(
            Rect::new(gr.x + sc(12), gr.y + sc(8), sc(200), sc(16)),
            "LAST 6 MINUTES",
            p.fonts.small,
            theme::FAINT,
        );
        // Peak of the same samples the graph draws, so its
        // height means something. Skipped in a clamped
        // panel too narrow to hold it beside the title.
        if !row.long_hist.is_empty() && gr.w > sc(320) {
            let peak = row.long_hist.iter().cloned().fold(0.0f32, f32::max);
            let (pv, pu) = fmt::rate(peak as f64);
            p.text_right(
                Rect::new(gr.right() - sc(12) - sc(240), gr.y + sc(8), sc(240), sc(16)),
                &format!("peak {pv} {pu}"),
                p.fonts.small,
                theme::FAINT,
            );
        }
        graph(
            p,
            &row.long_hist,
            Rect::new(
                gr.x + sc(12),
                gr.y + sc(28),
                gr.w - sc(24),
                (gr.h - sc(40)).max(0),
            ),
        );
        if row.long_hist.len() < 2 {
            // An empty card read as a broken graph; say so,
            // dead-center in the plot area under the title.
            p.text_center(
                Rect::new(
                    gr.x + sc(12),
                    gr.y + sc(28),
                    gr.w - sc(24),
                    (gr.h - sc(40)).max(0),
                ),
                "No samples yet",
                p.fonts.small,
                theme::FAINT,
            );
        }
        y += gh + lay.graph_gap;
    }

    // Numbers: down, up, session, links.
    let (dv, du) = fmt::rate(row.down);
    let (uv, uu) = fmt::rate(row.up);
    let (sv, su) = fmt::bytes(row.session_down + row.session_up);
    let stats = [
        (fmt::DETAIL_TILES[0].0, format!("{dv} {du}")),
        (fmt::DETAIL_TILES[1].0, format!("{uv} {uu}")),
        (fmt::DETAIL_TILES[2].0, format!("{sv} {su}")),
        (fmt::DETAIL_TILES[3].0, row.links.to_string()),
    ];
    let tiles = Rect::new(panel.x + sc(20), y, panel.w - sc(40), lay.tile_h);
    for (i, (label, value)) in stats.iter().enumerate() {
        // Equal tiles: leftover pixels spread one per tile
        // instead of all landing on the last one.
        let (tx, tw) = layout::bar_slot(tiles, 4, i as i32, sc(10), 0);
        let r = Rect::new(tx, y, tw, lay.tile_h);
        p.round(r, sc(8), theme::BG, Some(theme::BORDER));
        // A tile explains itself in plain words, on hover
        // and on Tab alike (see the Latency tiles).
        ui.push(
            r,
            Act::Info(
                [
                    "detail-tile-0",
                    "detail-tile-1",
                    "detail-tile-2",
                    "detail-tile-3",
                ][i],
            ),
        );
        ui.tip(fmt::DETAIL_TILES[i].1);
        // Label and value centered as one block in the tile,
        // not at fixed offsets that sat low at every scale.
        let (label_y, value_y) = layout::tile_text_tops(lay.tile_h, s);
        // sc(10) on both sides, not sc(6) at the right.
        p.text(
            Rect::new(r.x + sc(10), r.y + label_y, r.w - sc(20), sc(16)),
            label,
            p.fonts.small,
            theme::FAINT,
        );
        p.text(
            Rect::new(r.x + sc(10), r.y + value_y, r.w - sc(20), sc(20)),
            value,
            p.fonts.num,
            theme::TEXT,
        );
    }
    y += lay.tile_h + lay.tile_gap;

    // Rules row: Boost / Limit / Block, the same controls
    // as the row, plus Schedule and the app's own rate.
    // The row fits the panel it gets: at 200% in a clamped
    // window the natural widths painted Schedule and Rate
    // past the panel's right edge, unreachable by mouse
    // and ringed only as a clipped slice by keyboard.
    let bh = lay.button_h;
    let rate = chrome::engine_ok(snap);
    let mut buttons: Vec<(String, Act, chrome::BtnStyle, String)> = Vec::new();
    if rate {
        for (mode, label) in [(Mode::Boost, "Boost"), (Mode::Limit, "Limit")] {
            let on = row.mode == mode && !row.blocked;
            let sched = (row.scheduled == Some(mode) && row.manual_mode != mode && !row.blocked)
                || (mode == Mode::Boost && row.boost_held());
            buttons.push((
                label.to_string(),
                Act::Mode(row.path.clone(), mode),
                if sched {
                    chrome::BtnStyle::OnSched
                } else if on {
                    chrome::BtnStyle::On
                } else {
                    chrome::BtnStyle::Ghost
                },
                if mode == Mode::Boost && row.boost_held() {
                    row.boost_tip().to_string()
                } else if sched {
                    "Driven by a schedule. Click sets a manual rule too.".to_string()
                } else if on {
                    "Click to remove this rule".to_string()
                } else {
                    "Apply to this app".to_string()
                },
            ));
        }
    }
    buttons.push((
        if row.blocked { "Blocked" } else { "Block" }.to_string(),
        Act::Block(row.path.clone()),
        if row.blocked {
            chrome::BtnStyle::OnBad
        } else {
            chrome::BtnStyle::Ghost
        },
        if row.blocked && !row.block_live {
            "Block saved, not enforced yet \u{2014} Airo keeps retrying. Click to allow."
                .to_string()
        } else if row.blocked {
            "Blocked by the Windows firewall. Click to allow.".to_string()
        } else {
            "Cut this app off the network".to_string()
        },
    ));
    buttons.push((
        "Schedule\u{2026}".to_string(),
        Act::ScheduleEdit(row.path.clone()),
        chrome::BtnStyle::Ghost,
        "Limit or Boost this app only during set hours".to_string(),
    ));
    if rate {
        let (v, u) = crate::core::fmt::rate(row.limit_kb as f64 * 1000.0);
        buttons.push((
            format!("Rate {v} {u}\u{2026}"),
            Act::AppLimitEdit(row.path.clone()),
            chrome::BtnStyle::Ghost,
            "This app's own Limit rate. 0 goes back to the shared toolbar rate.".to_string(),
        ));
    }
    let natural: Vec<i32> = buttons
        .iter()
        .map(|(label, ..)| p.text_width(label, p.fonts.small) + sc(28))
        .collect();
    let shrunk: Vec<i32> = buttons
        .iter()
        .map(|(label, ..)| p.text_width(label, p.fonts.small) + sc(12))
        .collect();
    let (widths, gap) = layout::fit_row_widths(&natural, &shrunk, (panel.w - sc(40)).max(0), sc(8));
    let mut bx = panel.x + sc(20);
    for ((label, act, style, tip), bw) in buttons.into_iter().zip(widths) {
        chrome::button(p, ui, Rect::new(bx, y, bw, bh), &label, act, style);
        ui.tip(tip);
        bx += bw + gap;
    }
    y += bh + lay.button_gap;

    // Schedule summary, when one exists and the clamped
    // panel still has room for it above the path.
    let mut lines_left = lay.lines_shown;
    if lines_left > 0 {
        if let Some(sched_mode) = &row.scheduled {
            let what = if *sched_mode == Mode::Boost {
                "boosting"
            } else {
                "limiting"
            };
            let line = format!("A schedule is {what} this app right now.");
            let line_r = Rect::new(panel.x + sc(20), y, panel.w - sc(40), sc(20));
            p.text(line_r, &line, p.fonts.small, theme::ACCENT_SOFT);
            if p.text_width(&line, p.fonts.small) > line_r.w {
                ui.push(line_r, Act::Info("detail-schedule-0"));
                ui.tip(line);
            }
            y += sc(24);
            lines_left -= 1;
        }
    }
    if lines_left > 0 {
        if let Some(sched) = snap.schedule_for(&row.path) {
            // Schedules run on local time; the countdown must too.
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let (weekday, minute) = crate::core::sched::local_parts(secs, snap.tz_offset_min);
            let left = crate::core::sched::minutes_left(sched, weekday, minute);
            let tail = match left {
                Some(m) if m >= 60 => format!("{}h {}m left", m / 60, m % 60),
                Some(m) => format!("{m}m left"),
                None => "not active now".to_string(),
            };
            let line = format!(
                "Schedule: {} {} \u{b7} {}",
                sched.mode.word(),
                sched.window_label(),
                if sched.enabled {
                    tail
                } else {
                    "off".to_string()
                }
            );
            let line_r = Rect::new(panel.x + sc(20), y, panel.w - sc(40), sc(20));
            p.text(line_r, &line, p.fonts.small, theme::MUTED);
            if p.text_width(&line, p.fonts.small) > line_r.w {
                ui.push(line_r, Act::Info("detail-schedule-1"));
                ui.tip(line);
            }
            y += sc(24);
        }
    }

    // Path, at the bottom, when the layout kept it. A long
    // path ellipsizes: the whole of it is one hover — or
    // one Tab — away.
    if lay.path_shown {
        let path_y = panel.bottom() - sc(30);
        if path_y >= y {
            let path_r = Rect::new(panel.x + sc(20), path_y, panel.w - sc(40), sc(20));
            p.text(path_r, &row.path, p.fonts.small, theme::FAINT);
            if p.text_width(&row.path, p.fonts.small) > path_r.w {
                ui.push(path_r, Act::Info("detail-path"));
                ui.tip(row.path.clone());
            }
        }
    }
}

/// "chrome.exe" reads as "chrome". Boundary-safe like the
/// Usage rows: a name ending in a multi-byte character
/// where len-4 would split it used to panic the panel.
fn strip_exe(name: &str) -> &str {
    name.get(..name.len().saturating_sub(4))
        .filter(|_| {
            name.len() > 4
                && name
                    .get(name.len() - 4..)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"))
        })
        .unwrap_or(name)
}

fn graph(p: &Paint, hist: &[f32], r: Rect) {
    if r.w < 20 || r.h < 10 || hist.len() < 2 {
        return;
    }
    let max = hist.iter().cloned().fold(0.0f32, f32::max);
    let base = r.bottom() - 1;
    if max < 1.0 {
        p.line(r.x, base, r.right(), base, theme::BORDER);
        return;
    }
    let n = hist.len();
    let step = (r.w - 1) as f32 / (crate::model::LONG_HIST_LEN as f32 - 1.0);
    let x0 = r.right() - 1 - ((n - 1) as f32 * step) as i32;
    let pts: Vec<(i32, i32)> = hist
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = x0 + (i as f32 * step) as i32;
            let y = base - ((v / max).min(1.0) * (r.h - 2) as f32) as i32;
            (x, y)
        })
        .collect();
    let mut area = pts.clone();
    area.push((pts[pts.len() - 1].0, base));
    area.push((pts[0].0, base));
    p.area_aa(&area, theme::DOWN_C, 36);
    p.polyline_aa(&pts, theme::DOWN_C, 1.5);
}

/// Vertical layout of the detail panel at a given height.
/// Full size is the old layout; a clamped panel compresses
/// in order — graph shrinks, then goes, gaps and tiles
/// shrink, the path and schedule lines yield — so sections
/// never overlap and the buttons always stay inside.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DetailLayout {
    header_h: i32,
    graph_h: i32,
    graph_gap: i32,
    tile_h: i32,
    tile_gap: i32,
    button_h: i32,
    button_gap: i32,
    lines_shown: i32,
    path_shown: bool,
}

impl DetailLayout {
    fn total(&self, s: f32) -> i32 {
        let graph = if self.graph_h > 0 {
            self.graph_h + self.graph_gap
        } else {
            0
        };
        self.header_h
            + graph
            + self.tile_h
            + self.tile_gap
            + self.button_h
            + self.button_gap
            + self.lines_shown * scale_px(24, s)
            + if self.path_shown { scale_px(30, s) } else { 0 }
    }
}

fn detail_layout(panel_h: i32, s: f32, lines_wanted: i32) -> DetailLayout {
    let sc = |v: i32| scale_px(v, s);
    let mut lay = DetailLayout {
        header_h: sc(50),
        graph_h: if panel_h > sc(300) { sc(96) } else { 0 },
        graph_gap: sc(14),
        tile_h: sc(52),
        tile_gap: sc(12),
        button_h: sc(30),
        button_gap: sc(14),
        lines_shown: lines_wanted.clamp(0, 2),
        path_shown: true,
    };
    // The graph gives first: shrink to sc(48), then drop.
    if lay.total(s) > panel_h && lay.graph_h > sc(48) {
        let cut = (lay.total(s) - panel_h).min(lay.graph_h - sc(48));
        lay.graph_h -= cut;
    }
    if lay.total(s) > panel_h {
        lay.graph_h = 0;
    }
    if lay.total(s) > panel_h {
        lay.tile_gap = sc(6);
        lay.button_gap = sc(8);
    }
    if lay.total(s) > panel_h {
        lay.tile_h = sc(44);
    }
    if lay.total(s) > panel_h {
        lay.header_h = sc(44);
    }
    if lay.total(s) > panel_h {
        lay.path_shown = false;
    }
    while lay.total(s) > panel_h && lay.lines_shown > 0 {
        lay.lines_shown -= 1;
    }
    if lay.total(s) > panel_h {
        lay.button_h = sc(24);
        lay.tile_h = sc(38);
        lay.header_h = sc(42);
    }
    // Extreme clamp: tiles, then header and buttons, shrink
    // to whatever is left rather than painting past the
    // panel's bottom border.
    if lay.total(s) > panel_h {
        let cut = (lay.total(s) - panel_h).min(lay.tile_h);
        lay.tile_h -= cut;
        lay.tile_gap = 0;
    }
    if lay.total(s) > panel_h {
        let over = lay.total(s) - panel_h;
        let cut = over.min(lay.header_h);
        lay.header_h -= cut;
        lay.button_h = (lay.button_h - (over - cut)).max(0);
        lay.button_gap = 0;
    }
    lay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_exe_never_splits_a_character() {
        assert_eq!(strip_exe("chrome.exe"), "chrome");
        assert_eq!(strip_exe("Steam.EXE"), "Steam");
        assert_eq!(strip_exe(".exe"), ".exe");
        assert_eq!(strip_exe("svchost"), "svchost");
        // len-4 lands inside the first \u{e9}: the old slice
        // panicked on exactly this shape.
        assert_eq!(strip_exe("\u{e9}\u{e9}x"), "\u{e9}\u{e9}x");
        assert_eq!(strip_exe("\u{e9}app.exe"), "\u{e9}app");
    }

    #[test]
    fn header_title_and_close_share_the_exact_center() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let header = Rect::new(0, 0, scale_px(760, s), scale_px(50, s));
            let title = Rect::new(scale_px(20, s), 0, scale_px(680, s), scale_px(26, s))
                .center_in(header, scale_px(26, s));
            let close = Rect::new(0, 0, scale_px(28, s), scale_px(28, s))
                .center_in(header, scale_px(28, s));
            assert!(
                ((2 * title.y + title.h) - header.h).abs() <= 1,
                "scale {s} title"
            );
            assert!(
                ((2 * close.y + close.h) - header.h).abs() <= 1,
                "scale {s} close"
            );
            assert!(
                ((2 * title.y + title.h) - (2 * close.y + close.h)).abs() <= 1,
                "scale {s} drift"
            );
        }
    }

    #[test]
    fn detail_content_fits_every_clamped_panel() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for lines in 0..=2 {
                for panel_h in (0..=scale_px(640, s)).step_by(7) {
                    let lay = detail_layout(panel_h, s, lines);
                    assert!(
                        lay.total(s) <= panel_h,
                        "scale {s} lines {lines} panel_h {panel_h}: {lay:?}"
                    );
                    assert!(lay.lines_shown <= lines);
                    assert!(lay.graph_h == 0 || lay.graph_h >= scale_px(48, s));
                }
            }
            // Full size is the old layout exactly.
            let lay = detail_layout(scale_px(400, s), s, 2);
            assert_eq!(lay.header_h, scale_px(50, s));
            assert_eq!(lay.graph_h, scale_px(96, s));
            assert_eq!(lay.tile_h, scale_px(52, s));
            assert_eq!(lay.button_h, scale_px(30, s));
            assert_eq!(lay.lines_shown, 2);
            assert!(lay.path_shown);
            // Just over sc(300) with both schedule lines the
            // graph shrinks instead of the lines painting
            // over the path, as they used to.
            let lay = detail_layout(scale_px(310, s), s, 2);
            assert!(lay.total(s) <= scale_px(310, s), "scale {s}");
            assert_eq!(lay.lines_shown, 2, "scale {s}");
            assert!(lay.path_shown, "scale {s}");
        }
    }
}
