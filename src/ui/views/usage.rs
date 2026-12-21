//! Usage: bytes per day and per app over the last 30 days, the
//! monthly budget bar, and a CSV export. One surface for the
//! question "what has been using my connection".

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::usage;
use crate::model::Snapshot;

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, usage: &usage::Usage) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    // Reserve the scrollbar gutter: content ends before it,
    // the thumb never paints over values.
    let inner = Rect::new(body.x + pad, body.y + sc(14), body.w - pad * 2 - sc(14), (body.h - sc(14)).max(0));
    if inner.w <= 0 || inner.h <= 0 {
        return;
    }

    // Budget bar, when a budget is set.
    let mut y = inner.y;
    if snap.budget_mb > 0 {
        let bh = sc(58);
        let bar = Rect::new(inner.x, y, inner.w, bh);
        p.round(bar, sc(10), theme::SURFACE, Some(theme::BORDER));
        let budget_bytes = snap.budget_mb as u64 * 1_000_000;
        let used = snap.month_bytes;
        let frac = (used as f64 / budget_bytes as f64).clamp(0.0, 1.0);
        let over = used > budget_bytes;
        let (uv, uu) = fmt::bytes(used);
        let (bv, bu) = fmt::bytes(budget_bytes);
        p.text(Rect::new(bar.x + sc(16), bar.y + sc(10), sc(240), sc(18)), "THIS MONTH", p.fonts.small, theme::FAINT);
        p.text_right(
            Rect::new(bar.right() - sc(16) - sc(240), bar.y + sc(10), sc(240), sc(18)),
            &format!("{uv} {uu} of {bv} {bu}"),
            p.fonts.small,
            if over { theme::BAD } else { theme::MUTED },
        );
        let track = Rect::new(bar.x + sc(16), bar.y + sc(32), bar.w - sc(32), sc(8));
        p.round(track, sc(4), theme::SURFACE_HI, None);
        let fill_w = ((track.w as f64 * frac) as i32).max(if frac > 0.0 { sc(4) } else { 0 });
        if fill_w > 0 {
            p.round(Rect::new(track.x, track.y, fill_w, track.h), sc(4), if over { theme::BAD } else if frac > 0.8 { theme::WARN } else { theme::ACCENT }, None);
        }
        y += bh + sc(10);
    }

    // 30-day chart: one bar per day, wire bytes, today lit.
    // The shape of the month at a glance — a spike day should
    // not need a spreadsheet to notice.
    if usage.days.len() > 1 {
        let ch = sc(86);
        let card = Rect::new(inner.x, y, inner.w, ch);
        p.round(card, sc(10), theme::SURFACE, Some(theme::BORDER));
        let max = usage.days.iter().map(|d| d.total()).max().unwrap_or(0).max(1);
        let (mv, mu) = fmt::bytes(max);
        p.text(Rect::new(card.x + sc(16), card.y + sc(8), sc(240), sc(16)), "PER DAY", p.fonts.small, theme::FAINT);
        p.text_right(
            Rect::new(card.right() - sc(16) - sc(240), card.y + sc(8), sc(240), sc(16)),
            &format!("busiest {mv} {mu}"),
            p.fonts.small,
            theme::FAINT,
        );
        let plot = Rect::new(card.x + sc(16), card.y + sc(30), card.w - sc(32), ch - sc(42));
        let n = usage.days.len() as i32;
        let last_day = usage.days.iter().map(|d| d.day).max().unwrap_or(0);
        for (i, d) in usage.days.iter().enumerate() {
            let frac = d.total() as f64 / max as f64;
            let bh2 = ((plot.h as f64 * frac) as i32).max(sc(2));
            // Float slot: bars reach the plot's right edge
            // exactly, no dead space after the last bar.
            let bx = plot.x + (i as f32 * plot.w as f32 / n.max(1) as f32) as i32;
            let next = plot.x + ((i as i32 + 1) as f32 * plot.w as f32 / n.max(1) as f32) as i32;
            let bw2 = (next - bx - sc(3)).max(sc(2));
            let by = plot.bottom() - bh2;
            let color = if d.day == last_day { theme::ACCENT } else { theme::ACCENT_BG };
            p.round(Rect::new(bx, by, bw2, bh2), sc(2), color, None);
        }
        y += ch + sc(10);
    }

    // Header row: title, budget, export.
    let hh = sc(30);
    let (tv, tu) = fmt::bytes(snap.today_bytes);
    p.text(Rect::new(inner.x, y, sc(300), hh), &format!("LAST 30 DAYS \u{b7} today {tv} {tu}"), p.fonts.small, theme::FAINT);
    let bw = p.text_width("Export CSV", p.fonts.small) + sc(24);
    let br = Rect::new(inner.right() - bw, y, bw, sc(26));
    chrome::button(p, ui, br, "Export CSV", Act::ExportUsage, chrome::BtnStyle::Ghost);
    ui.tip("Write airo-usage.csv beside the exe: one row per app per day");
    let budget_label = if snap.budget_mb > 0 { "Budget\u{2026}" } else { "Set a budget\u{2026}" };
    let gw = p.text_width(budget_label, p.fonts.small) + sc(24);
    chrome::button(p, ui, Rect::new(br.x - sc(8) - gw, y, gw, sc(26)), budget_label, Act::BudgetEdit, chrome::BtnStyle::Ghost);
    ui.tip("Monthly budget bar, counted on the wire (a VPN does not double it)");
    let list_top = y + hh;

    // Per-app totals over the window, biggest first.
    let q = ui.search().to_lowercase();
    let mut top = usage.top_apps(200);
    // Share is of all usage, not of the search subset.
    let grand_all: u64 = top.iter().map(|(_, _, d, u)| d + u).sum();
    if !q.is_empty() {
        top.retain(|(path, name, _, _)| name.to_lowercase().contains(&q) || path.to_lowercase().contains(&q));
    }

    let rh = sc(40);
    let list = Rect::new(inner.x, list_top, inner.w, (inner.bottom() - list_top).max(0));
    if top.is_empty() {
        if !q.is_empty() {
            chrome::empty(p, ui, list, &format!("No usage matches \u{201c}{}\u{201d}", ui.search()), "Search matches app names and paths.");
        } else {
            chrome::empty(p, ui, list, "No usage recorded yet", "Bytes are counted per app and per day while Airo runs, and kept for 30 days.");
        }
        return;
    }

    // Column headings.
    let head_h = sc(24);
    let cols = usage_cols(list, s);
    p.text(Rect::new(cols.app.x, list.y, cols.app.w, head_h), "APP", p.fonts.small, theme::FAINT);
    p.text_right(Rect::new(cols.down.x, list.y, cols.down.w, head_h), "DOWN", p.fonts.small, theme::FAINT);
    p.text_right(Rect::new(cols.up.x, list.y, cols.up.w, head_h), "UP", p.fonts.small, theme::FAINT);
    p.text_right(Rect::new(cols.total.x, list.y, cols.total.w, head_h), "TOTAL", p.fonts.small, theme::FAINT);
    p.line(list.x, list.y + head_h - 1, list.right(), list.y + head_h - 1, theme::BORDER);

    let rows = Rect::new(list.x, list.y + head_h, list.w, (list.h - head_h).max(0));
    let scroll = ui.scroll[4].clamp(0, layout::max_scroll(rows.h, rh, top.len()));
    ui.scroll[4] = scroll;
    let (first, count) = layout::visible_range(rows.h, rh, scroll, top.len());
    let saved = p.save();
    p.clip(rows);
    ui.clip = Some(rows);
    let grand = grand_all;
    for vi in 0..count {
        let i = first + vi;
        let (path, name, down, up) = &top[i];
        let rr = Rect::new(rows.x, rows.y + vi as i32 * rh - (scroll % rh), rows.w, rh);
        if rr.bottom() <= rows.y || rr.y >= rows.bottom() {
            continue;
        }
        let idx = ui.next();
        let hov = ui.hovered(idx);
        if path.is_empty() {
            ui.push(rr, Act::None);
        } else {
            ui.push(rr, Act::AppDetail(path.clone()));
            ui.tip(format!("{path} — click for detail and rules"));
        }
        if hov {
            p.round(Rect::new(rr.x, rr.y + sc(2), rr.w, rr.h - sc(4)), sc(7), theme::SURFACE, None);
        }
        // Boundary-safe: a name from the history file may end
        // in a multi-byte character where len-4 would split it.
        let display = name
            .get(..name.len().saturating_sub(4))
            .filter(|_| name.len() > 4 && name.to_lowercase().ends_with(".exe"))
            .unwrap_or(name.as_str());
        let share = if grand > 0 { (down + up) as f64 / grand as f64 * 100.0 } else { 0.0 };
        p.text(
            Rect::new(cols.app.x, rr.y, cols.app.w, rh),
            &format!("{display}  \u{b7}  {share:.0}%"),
            p.fonts.text,
            theme::TEXT,
        );
        let (dv, du) = fmt::bytes(*down);
        let (uv, uu) = fmt::bytes(*up);
        let (tv, tu) = fmt::bytes(down + up);
        p.text_right(Rect::new(cols.down.x, rr.y, cols.down.w, rh), &format!("{dv} {du}"), p.fonts.num, theme::DOWN_C);
        p.text_right(Rect::new(cols.up.x, rr.y, cols.up.w, rh), &format!("{uv} {uu}"), p.fonts.num, theme::UP_C);
        p.text_right(Rect::new(cols.total.x, rr.y, cols.total.w, rh), &format!("{tv} {tu}"), p.fonts.num, theme::TEXT);
    }
    ui.clip = None;
    p.restore(saved);
    chrome::scrollbar(p, ui, Rect::new(rows.x, rows.y, rows.w + sc(14), rows.h), top.len() as i32 * rh, scroll);
}

struct UsageCols {
    app: Rect,
    down: Rect,
    up: Rect,
    total: Rect,
}

fn usage_cols(list: Rect, s: f32) -> UsageCols {
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let gap = sc(14);
    let col = sc(110);
    let total = Rect::new(list.right() - col, 0, col, 0);
    let up = Rect::new(total.x - gap - col, 0, col, 0);
    let down = Rect::new(up.x - gap - col, 0, col, 0);
    let app = Rect::new(list.x, 0, (down.x - gap - list.x).max(0), 0);
    UsageCols { app, down, up, total }
}
