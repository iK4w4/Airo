//! Usage: bytes per day and per app over the last 31 days, the
//! monthly budget bar, and a CSV export. One surface for the
//! question "what has been using my connection".

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::usage;
use crate::model::Snapshot;

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, ListStop, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, usage: &usage::Usage) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    // Reserve the scrollbar gutter: content ends before it,
    // the thumb never paints over values.
    let inner = Rect::new(
        body.x + pad,
        body.y + sc(14),
        body.w - pad * 2 - sc(14),
        (body.h - sc(14)).max(0),
    );
    if inner.w <= 0 || inner.h <= 0 {
        return;
    }
    // Fixed cards compress (the chart yields first) in a
    // clamped window, so nothing paints under the status
    // bar; the clip is the belt to that brace.
    let (budget_h, chart_h, header_h, card_gap, _list_h) =
        layout::usage_flow(inner.h, s, snap.budget_mb > 0, usage.days.len() > 1);
    let saved_all = p.save();
    p.clip(inner);
    ui.clip = Some(inner);

    // Budget bar, when a budget is set.
    let mut y = inner.y;
    if snap.budget_mb > 0 {
        let bh = budget_h;
        let bar = Rect::new(inner.x, y, inner.w, bh);
        p.round(bar, sc(10), theme::SURFACE, Some(theme::BORDER));
        let budget_bytes = snap.budget_mb as u64 * 1_000_000;
        let used = snap.month_bytes;
        let frac = (used as f64 / budget_bytes as f64).clamp(0.0, 1.0);
        let over = used > budget_bytes;
        // Label and track are one block (18 + 4 gap + 8)
        // centered in the card at every height, compressed
        // or not, instead of fixed offsets that painted the
        // track past a shorter card's border.
        let label_y = (bh - sc(30)) / 2;
        p.text(
            Rect::new(bar.x + sc(16), bar.y + label_y, sc(120), sc(18)),
            "THIS MONTH",
            p.fonts.small,
            theme::FAINT,
        );
        // The line carries percent and what is left too, so it
        // gets the card's width past the label, not a fixed box
        // it would ellipsize in.
        let line_w = (bar.w - sc(152)).max(0);
        p.text_right(
            Rect::new(
                bar.right() - sc(16) - line_w,
                bar.y + label_y,
                line_w,
                sc(18),
            ),
            &usage::budget_line(used, budget_bytes),
            p.fonts.small,
            if over { theme::BAD } else { theme::MUTED },
        );
        let track = Rect::new(
            bar.x + sc(16),
            bar.y + label_y + sc(22),
            bar.w - sc(32),
            sc(8),
        );
        p.round(track, sc(4), theme::SURFACE_HI, None);
        let fill_w = ((track.w as f64 * frac) as i32).max(if frac > 0.0 { sc(4) } else { 0 });
        if fill_w > 0 {
            p.round(
                Rect::new(track.x, track.y, fill_w, track.h),
                sc(4),
                if over {
                    theme::BAD
                } else if frac > 0.8 {
                    theme::WARN
                } else {
                    theme::ACCENT
                },
                None,
            );
        }
        y += bh + card_gap;
    }

    // 31-day chart: one bar per day, wire bytes, today lit.
    // The shape of the month at a glance — a spike day should
    // not need a spreadsheet to notice.
    if usage.days.len() > 1 && chart_h > 0 {
        let ch = chart_h;
        let card = Rect::new(inner.x, y, inner.w, ch);
        p.round(card, sc(10), theme::SURFACE, Some(theme::BORDER));
        let max = usage
            .days
            .iter()
            .map(|d| d.total())
            .max()
            .unwrap_or(0)
            .max(1);
        let (mv, mu) = fmt::bytes(max);
        p.text(
            Rect::new(card.x + sc(16), card.y + sc(8), sc(240), sc(16)),
            "PER DAY",
            p.fonts.small,
            theme::FAINT,
        );
        p.text_right(
            Rect::new(
                card.right() - sc(16) - sc(240),
                card.y + sc(8),
                sc(240),
                sc(16),
            ),
            &format!("busiest {mv} {mu}"),
            p.fonts.small,
            theme::FAINT,
        );
        let plot = Rect::new(
            card.x + sc(16),
            card.y + sc(30),
            card.w - sc(32),
            ch - sc(42),
        );
        let n = usage.days.len() as i32;
        let last_day = usage.days.iter().map(|d| d.day).max().unwrap_or(0);
        for (i, d) in usage.days.iter().enumerate() {
            let frac = d.total() as f64 / max as f64;
            let bh2 = ((plot.h as f64 * frac) as i32).max(sc(2));
            // Gaps only between bars: the first bar starts at
            // the plot's left edge and the last ends flush
            // with its right edge, under the labels.
            let (bx, bw2) = layout::bar_slot(plot, n, i as i32, sc(3), sc(2));
            let by = plot.bottom() - bh2;
            // ACCENT_DIM, not ACCENT_BG: the tint measured
            // 1.18:1 on the card and the bars were nearly
            // invisible (see core::palette).
            let color = if d.day == last_day {
                theme::ACCENT
            } else {
                theme::ACCENT_DIM
            };
            p.round(Rect::new(bx, by, bw2, bh2), sc(2), color, None);
            // A bar names its day and split, on hover and by
            // keyboard: the chart is one Tab stop and Left /
            // Right walk the days (see Act::InfoDay). The
            // region spans the full plot height so a near-zero
            // day is as easy to point at as the busiest.
            ui.push(Rect::new(bx, plot.y, bw2, plot.h), Act::InfoDay(d.day));
            ui.tip(usage::day_tip(d));
        }
        y += ch + card_gap;
    }

    // Header row: title, budget, export.
    let hh = header_h;
    let (tv, tu) = fmt::bytes(snap.today_bytes);
    // The title yields to the buttons: its fixed sc(300)
    // box painted under them in a clamped window, and the
    // buttons then covered the ellipsized tail.
    let export_w = p.text_width("Export CSV", p.fonts.small) + sc(24);
    let budget_w = p.text_width(
        if snap.budget_mb > 0 {
            "Budget\u{2026}"
        } else {
            "Set a budget\u{2026}"
        },
        p.fonts.small,
    ) + sc(24);
    let title_w = (inner.w - export_w - budget_w - sc(20)).clamp(0, sc(300));
    p.text(
        Rect::new(inner.x, y, title_w, hh),
        &format!("LAST 31 DAYS \u{b7} today {tv} {tu}"),
        p.fonts.small,
        theme::FAINT,
    );
    // Header buttons center in the header band: top-aligned
    // in a sc(30) band they sat high against the title,
    // which centers in the full band height.
    let header = Rect::new(inner.x, y, inner.w, hh);
    let bw = p.text_width("Export CSV", p.fonts.small) + sc(24);
    let br = Rect::new(inner.right() - bw, 0, bw, sc(26)).center_in(header, sc(26));
    chrome::button(
        p,
        ui,
        br,
        "Export CSV",
        Act::ExportUsage,
        chrome::BtnStyle::Ghost,
    );
    ui.tip("Write airo-usage.csv beside the exe: one row per app per day");
    let budget_label = if snap.budget_mb > 0 {
        "Budget\u{2026}"
    } else {
        "Set a budget\u{2026}"
    };
    let gw = p.text_width(budget_label, p.fonts.small) + sc(24);
    chrome::button(
        p,
        ui,
        Rect::new(br.x - sc(8) - gw, 0, gw, sc(26)).center_in(header, sc(26)),
        budget_label,
        Act::BudgetEdit,
        chrome::BtnStyle::Ghost,
    );
    ui.tip("Monthly budget bar, counted on the wire (a VPN does not double it)");
    let list_top = y + hh;

    // Per-app totals over the window, biggest first.
    let q = ui.search().to_lowercase();
    // Every recorded app, filtered in core: share is of all
    // usage, not of the search subset or a busiest-200 cut.
    let (top, grand_all) = usage.ranked_apps(&q);

    let rh = sc(40);
    let list = Rect::new(
        inner.x,
        list_top,
        inner.w,
        (inner.bottom() - list_top).max(0),
    );
    if top.is_empty() {
        if !q.is_empty() {
            chrome::empty(
                p,
                ui,
                list,
                &format!("No usage matches \u{201c}{}\u{201d}", ui.search()),
                "Search matches app names and paths.",
            );
        } else {
            chrome::empty(
                p,
                ui,
                list,
                "No usage recorded yet",
                "Bytes are counted per app and per day while Airo runs, and kept for 31 days.",
            );
        }
        ui.clip = None;
        p.restore(saved_all);
        return;
    }

    // Column headings explain themselves in plain words, on
    // hover and on Tab alike, like the Connections headings.
    // The ring hugs the measured label, not the whole column.
    let head_h = sc(24);
    let cols = usage_cols(list, s);
    let head_cols = [
        (cols.app, false),
        (cols.down, true),
        (cols.up, true),
        (cols.total, true),
    ];
    for (hi, ((col, right), (label, tip))) in
        head_cols.into_iter().zip(fmt::USAGE_HEADINGS).enumerate()
    {
        let r = Rect::new(col.x, list.y, col.w, head_h);
        if right {
            p.text_right(r, label, p.fonts.small, theme::FAINT);
        } else {
            p.text(r, label, p.fonts.small, theme::FAINT);
        }
        let tw = p.text_width(label, p.fonts.small).min(r.w);
        let ring =
            Rect::new(if right { r.right() - tw } else { r.x }, 0, tw, sc(16)).center_in(r, sc(16));
        ui.push_ring(
            r,
            Act::Info(
                [
                    "usage-heading-0",
                    "usage-heading-1",
                    "usage-heading-2",
                    "usage-heading-3",
                ][hi],
            ),
            ring,
        );
        ui.tip(tip);
    }
    p.line(
        list.x,
        list.y + head_h - 1,
        list.right(),
        list.y + head_h - 1,
        theme::BORDER,
    );

    let rows = Rect::new(list.x, list.y + head_h, list.w, (list.h - head_h).max(0));
    let scroll = ui.scroll[4].clamp(0, layout::max_scroll(rows.h, rh, top.len()));
    ui.scroll[4] = scroll;
    // Every row is a recorded Tab stop, painted or not, so
    // Tab follows focus below the fold (see ListStop).
    for (i, (path, ..)) in top.iter().enumerate() {
        // Only apps the live snapshot knows can open the
        // detail panel: a history-only app (used yesterday,
        // no rule, not seen this session) set `detail` and
        // the next paint silently cleared it — a dead click
        // the tip promised would show rules.
        if !path.is_empty() && snap.apps.iter().any(|a| &a.path == path) {
            ui.list_stops.push(ListStop {
                act: Act::AppDetail(path.clone()),
                col: 0,
                top: i as i32 * rh,
                h: rh,
                view_h: rows.h,
                max_scroll: layout::max_scroll(rows.h, rh, top.len()),
                slot: 4,
            });
        }
    }
    ui.list_clip = Some(rows);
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
        // Boundary-safe: a name from the history file may end
        // in a multi-byte character where len-4 would split it.
        let display = name
            .get(..name.len().saturating_sub(4))
            .filter(|_| name.len() > 4 && name.to_lowercase().ends_with(".exe"))
            .unwrap_or(name.as_str());
        // Saturating: planted history rows can sit at the
        // u64 edge (see core::usage); the share and total
        // must stop there, never wrap small.
        let share = if grand > 0 {
            down.saturating_add(*up) as f64 / grand as f64 * 100.0
        } else {
            0.0
        };
        let label = format!("{display}  \u{b7}  {}", share_label(share));
        let idx = ui.next();
        let hov = ui.hovered(idx);
        if path.is_empty() {
            ui.push(rr, Act::None);
        } else if !snap.apps.iter().any(|a| &a.path == path) {
            ui.push(rr, Act::None);
            ui.tip(format!(
                "{path} \u{2014} not seen this session, so there are no live rules to show. It appears in Apps when it runs or has a rule."
            ));
        } else {
            // The whole row clicks; the ring hugs the
            // measured name and share, centered in the row,
            // not the full app column over empty room.
            let nw = p.text_width(&label, p.fonts.text).min(cols.app.w);
            let ring = Rect::new(cols.app.x, 0, nw, sc(20)).center_in(rr, sc(20));
            ui.push_ring(rr, Act::AppDetail(path.clone()), ring);
            ui.tip(format!("{path} — click for detail and rules"));
        }
        if hov {
            p.round(
                Rect::new(rr.x, rr.y + sc(2), rr.w, rr.h - sc(4)),
                sc(7),
                theme::SURFACE,
                None,
            );
        }
        p.text(
            Rect::new(cols.app.x, rr.y, cols.app.w, rh),
            &label,
            p.fonts.text,
            theme::TEXT,
        );
        let (dv, du) = fmt::bytes(*down);
        let (uv, uu) = fmt::bytes(*up);
        let (tv, tu) = fmt::bytes(down.saturating_add(*up));
        p.text_right(
            Rect::new(cols.down.x, rr.y, cols.down.w, rh),
            &format!("{dv} {du}"),
            p.fonts.num,
            theme::DOWN_C,
        );
        p.text_right(
            Rect::new(cols.up.x, rr.y, cols.up.w, rh),
            &format!("{uv} {uu}"),
            p.fonts.num,
            theme::UP_C,
        );
        p.text_right(
            Rect::new(cols.total.x, rr.y, cols.total.w, rh),
            &format!("{tv} {tu}"),
            p.fonts.num,
            theme::TEXT,
        );
    }
    ui.clip = None;
    p.restore(saved);
    p.restore(saved_all);
    chrome::scrollbar(
        p,
        ui,
        Rect::new(rows.x, rows.y, rows.w + sc(14), rows.h),
        top.len() as i32 * rh,
        scroll,
    );
}

struct UsageCols {
    app: Rect,
    down: Rect,
    up: Rect,
    total: Rect,
}

/// Share of the whole window, never rounded into a lie:
/// a real share under 1% is not 0%, and 99.6% is not all
/// of it. One decimal under 10, whole numbers above.
fn share_label(share: f64) -> String {
    if !share.is_finite() || share <= 0.0 {
        "0%".to_string()
    } else if share < 1.0 {
        "<1%".to_string()
    } else if share < 10.0 {
        format!("{share:.1}%")
    } else if share < 100.0 {
        format!("{:.0}%", share.min(99.0))
    } else {
        "100%".to_string()
    }
}

fn usage_cols(list: Rect, s: f32) -> UsageCols {
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let gap = sc(14);
    // In a clamped window the fixed numeric columns left
    // the app column 86 logical px and the share ellipsized
    // away. Below the threshold the numbers take compact
    // columns (a value and unit still fit) and the app
    // column keeps the difference; right edges and gaps
    // stay exact either way.
    let col = if list.w < sc(520) { sc(72) } else { sc(110) };
    let total = Rect::new(list.right() - col, 0, col, 0);
    let up = Rect::new(total.x - gap - col, 0, col, 0);
    let down = Rect::new(up.x - gap - col, 0, col, 0);
    let app = Rect::new(list.x, 0, (down.x - gap - list.x).max(0), 0);
    UsageCols {
        app,
        down,
        up,
        total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_never_rounds_to_zero_or_all() {
        assert_eq!(share_label(0.0), "0%");
        assert_eq!(share_label(0.4), "<1%");
        assert_eq!(share_label(0.99), "<1%");
        assert_eq!(share_label(1.0), "1.0%");
        assert_eq!(share_label(4.26), "4.3%");
        assert_eq!(share_label(42.4), "42%");
        assert_eq!(share_label(99.6), "99%");
        assert_eq!(share_label(100.0), "100%");
    }

    #[test]
    fn numeric_cols_compact_before_the_app_col_starves() {
        // Wide: the old columns exactly.
        let wide = usage_cols(Rect::new(0, 0, 800, 0), 1.0);
        assert_eq!(wide.down.w, 110);
        assert_eq!(wide.app.w, 800 - 42 - 330);
        assert_eq!(wide.total.right(), 800);
        // Clamped (app was 86): compact numbers, app keeps
        // the difference, gaps and right edge exact.
        let narrow = usage_cols(Rect::new(0, 0, 458, 0), 1.0);
        assert_eq!(narrow.down.w, 72);
        assert_eq!(narrow.up.w, 72);
        assert_eq!(narrow.total.w, 72);
        assert_eq!(narrow.app.w, 200);
        assert_eq!(narrow.down.x - narrow.app.right(), 14);
        assert_eq!(narrow.up.x - narrow.down.right(), 14);
        assert_eq!(narrow.total.x - narrow.up.right(), 14);
        assert_eq!(narrow.total.right(), 458);
    }
}
