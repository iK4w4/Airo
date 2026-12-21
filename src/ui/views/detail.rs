//! The app detail panel: one app's six-minute graph, its rules,
//! its schedule, and the actions that belong to it. Drawn over
//! the Apps list, so the list keeps its place behind it.

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::settings::Mode;
use crate::model::{AppRow, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, row: &AppRow) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let w = (body.w - pad * 2).min(sc(760));
    let x = body.x + (body.w - w) / 2;
    let h = (body.h - pad * 2).max(sc(240)).min((body.h - sc(8)).max(sc(80)));
    let panel = Rect::new(x, body.y + pad, w, h);
    p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
    // The panel itself swallows clicks: only a click outside it
    // (on the list behind) closes it.
    ui.push(panel, Act::None);

    // Header: name, state, close.
    let name = if row.name.len() > 4 && row.name[row.name.len() - 4..].eq_ignore_ascii_case(".exe") { &row.name[..row.name.len() - 4] } else { &row.name };
    p.text(Rect::new(panel.x + sc(20), panel.y + sc(14), panel.w - sc(80), sc(26)), name, p.fonts.title, theme::TEXT);
    let close = Rect::new(panel.right() - sc(20) - sc(28), panel.y + sc(13), sc(28), sc(28));
    let ci = ui.next();
    p.text_center(close, "\u{2715}", p.fonts.text, if ui.hovered(ci) { theme::TEXT } else { theme::MUTED });
    ui.push(close, Act::AppDetailClose);
    ui.tip("Close");

    let mut y = panel.y + sc(50);

    // Six-minute graph.
    let gh = sc(96);
    if gh > 0 && panel.h > sc(300) {
        let gr = Rect::new(panel.x + sc(20), y, panel.w - sc(40), gh);
        p.round(gr, sc(8), theme::BG, Some(theme::BORDER));
        p.text(Rect::new(gr.x + sc(12), gr.y + sc(8), sc(200), sc(16)), "LAST 6 MINUTES", p.fonts.small, theme::FAINT);
        graph(p, &row.long_hist, Rect::new(gr.x + sc(12), gr.y + sc(28), gr.w - sc(24), gr.h - sc(40)));
        y += gh + sc(14);
    }

    // Numbers: down, up, session, links.
    let (dv, du) = fmt::rate(row.down);
    let (uv, uu) = fmt::rate(row.up);
    let (sv, su) = fmt::bytes(row.session_down + row.session_up);
    let stats = [
        ("DOWN NOW", format!("{dv} {du}")),
        ("UP NOW", format!("{uv} {uu}")),
        ("THIS SESSION", format!("{sv} {su}")),
        ("OPEN LINKS", row.links.to_string()),
    ];
    let tw = (panel.w - sc(40) - sc(10) * 3) / 4;
    for (i, (label, value)) in stats.iter().enumerate() {
        let tx = panel.x + sc(20) + i as i32 * (tw + sc(10));
        let r = Rect::new(tx, y, if i == 3 { panel.right() - sc(20) - tx } else { tw }, sc(52));
        p.round(r, sc(8), theme::BG, Some(theme::BORDER));
        p.text(Rect::new(r.x + sc(10), r.y + sc(8), r.w - sc(16), sc(16)), label, p.fonts.small, theme::FAINT);
        p.text(Rect::new(r.x + sc(10), r.y + sc(26), r.w - sc(16), sc(20)), value, p.fonts.num, theme::TEXT);
    }
    y += sc(64);

    // Rules row: Boost / Limit / Block, the same controls as the row.
    let bh = sc(30);
    let rate = chrome::engine_ok(snap);
    let mut bx = panel.x + sc(20);
    if rate {
        for (mode, label) in [(Mode::Boost, "Boost"), (Mode::Limit, "Limit")] {
            let bw = p.text_width(label, p.fonts.small) + sc(28);
            let br = Rect::new(bx, y, bw, bh);
            let on = row.mode == mode && !row.blocked;
            let sched = row.scheduled == Some(mode) && row.manual_mode != mode && !row.blocked;
            chrome::button(p, ui, br, label, Act::Mode(row.path.clone(), mode), if sched { chrome::BtnStyle::OnSched } else if on { chrome::BtnStyle::On } else { chrome::BtnStyle::Ghost });
            ui.tip(if sched { "Driven by a schedule. Click sets a manual rule too." } else if on { "Click to remove this rule" } else { "Apply to this app" });
            bx += bw + sc(8);
        }
    }
    let bw = p.text_width("Block", p.fonts.small) + sc(28);
    let br = Rect::new(bx, y, bw, bh);
    chrome::button(p, ui, br, if row.blocked { "Blocked" } else { "Block" }, Act::Block(row.path.clone()), if row.blocked { chrome::BtnStyle::OnBad } else { chrome::BtnStyle::Ghost });
    ui.tip(if row.blocked && !row.block_live {
        "Block saved, not enforced yet — Airo keeps retrying. Click to allow."
    } else if row.blocked {
        "Blocked by the Windows firewall. Click to allow."
    } else {
        "Cut this app off the network"
    });
    bx += bw + sc(8);
    let sw = p.text_width("Schedule\u{2026}", p.fonts.small) + sc(28);
    chrome::button(p, ui, Rect::new(bx, y, sw, bh), "Schedule\u{2026}", Act::ScheduleEdit(row.path.clone()), chrome::BtnStyle::Ghost);
    ui.tip("Limit or Boost this app only during set hours");
    bx += sw + sc(8);
    if rate {
        let (v, u) = crate::core::fmt::rate(row.limit_kb as f64 * 1000.0);
        let label = format!("Rate {v} {u}\u{2026}");
        let rw = p.text_width(&label, p.fonts.small) + sc(28);
        chrome::button(p, ui, Rect::new(bx, y, rw, bh), &label, Act::AppLimitEdit(row.path.clone()), chrome::BtnStyle::Ghost);
        ui.tip("This app's own Limit rate. 0 goes back to the shared toolbar rate.");
    }
    y += bh + sc(14);

    // Schedule summary, when one exists.
    if let Some(sched_mode) = &row.scheduled {
        let what = if *sched_mode == Mode::Boost { "Boosted" } else { "Limited" };
        p.text(
            Rect::new(panel.x + sc(20), y, panel.w - sc(40), sc(20)),
            &format!("A schedule is {what} this app right now."),
            p.fonts.small,
            theme::ACCENT_SOFT,
        );
        y += sc(24);
    }
    if let Some(sched) = snap.schedule_for(&row.path) {
        // Schedules run on local time; the countdown must too.
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let (weekday, minute) = crate::core::sched::local_parts(secs, snap.tz_offset_min);
        let left = crate::core::sched::minutes_left(sched, weekday, minute);
        let tail = match left {
            Some(m) if m >= 60 => format!("{}h {}m left", m / 60, m % 60),
            Some(m) => format!("{m}m left"),
            None => "not active now".to_string(),
        };
        p.text(
            Rect::new(panel.x + sc(20), y, panel.w - sc(40), sc(20)),
            &format!("Schedule: {} {} \u{b7} {}", sched.mode.word(), sched.window_label(), tail),
            p.fonts.small,
            theme::MUTED,
        );
        y += sc(24);
    }

    // Path, at the bottom, wrapped to the panel.
    let path_y = panel.bottom() - sc(30);
    if path_y > y {
        p.text(Rect::new(panel.x + sc(20), path_y, panel.w - sc(40), sc(20)), &row.path, p.fonts.small, theme::FAINT);
    }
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
