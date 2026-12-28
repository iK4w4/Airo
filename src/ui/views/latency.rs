//! Latency: ping now in large type with its grade and what it
//! is good for, the supporting numbers in one row, a two-minute
//! graph, and the Guard.

use windows_sys::Win32::Foundation::COLORREF;

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::model::{Grade, LatencySnap, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{block_top, Act, ListStop, UiState};
use super::super::theme;

fn grade_color(g: Grade) -> COLORREF {
    match g {
        Grade::APlus | Grade::A => theme::GOOD,
        Grade::B => theme::ACCENT_SOFT,
        Grade::C => theme::WARN,
        _ => theme::BAD,
    }
}

fn verdict(l: &LatencySnap) -> &'static str {
    let lossy = l.loss_pct >= 2.0;
    // A high idle ping with little added by load is a far
    // server or a long route, not a busy line: say which.
    let far = l.idle_ms >= 70.0 && Grade::from_extra(l.extra_ms) <= Grade::B;
    match l.effective_grade() {
        _ if lossy && l.loss_pct >= 5.0 => {
            "Packets are being lost \u{2014} expect drops and stutter"
        }
        Grade::APlus | Grade::A if !lossy => "Great for gaming, calls and streaming",
        Grade::APlus | Grade::A | Grade::B => {
            "Fine for calls and streaming, a little slow for competitive games"
        }
        Grade::C if far => {
            "High base ping \u{2014} streaming and calls are fine, games will feel delayed"
        }
        Grade::C => "Busy line \u{2014} streaming is fine, calls and games will lag",
        _ if far => "Very high base ping \u{2014} streaming is fine, games will feel delayed",
        _ => "Very busy line \u{2014} everything interactive will lag",
    }
}

/// No answer for long enough that "waiting for replies"
/// stops being the truth: offline, or the test pings are
/// being blocked. The first seconds after probing starts
/// (or restarts) are still honestly waiting.
fn no_replies(l: &LatencySnap) -> bool {
    !l.probe_alive && l.since_reply_secs >= 15.0
}

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let l = &snap.latency;
    let alive = l.probe_alive;
    let inner_h = body.h - pad * 2;
    if body.w - pad * 2 <= 0 || inner_h <= 0 {
        return;
    }
    // Sequential flow, scrolling when clamped: the graph
    // fills a tall window, and in a short one the view
    // scrolls instead of the tiles painting over the Guard
    // row (200% on a 1024x600 work area overlapped itself).
    let (hero_h, tile_h, graph_h, guard_h, gap, total) = layout::latency_flow(inner_h, s);
    let scrollable = total > inner_h;
    // Reserve the scrollbar gutter only when it scrolls:
    // content ends before it, the thumb never paints over
    // the tiles or the Guard switch.
    let inner = Rect::new(
        body.x + pad,
        body.y + pad,
        body.w - pad * 2 - if scrollable { sc(14) } else { 0 },
        inner_h,
    );
    let scroll = ui.scroll[2].clamp(0, (total - inner_h).max(0));
    ui.scroll[2] = scroll;
    let saved = p.save();
    p.clip(body);
    ui.clip = Some(body);
    let top = inner.y - scroll;

    // Hero card: ping now, grade, verdict.
    let hero = Rect::new(inner.x, top, inner.w, hero_h);
    p.round(hero, sc(10), theme::SURFACE, Some(theme::BORDER));
    let hx = hero.x + sc(22);
    let (label_y, num_y, badge_y, unit_y) = layout::hero_tops(hero_h, s);
    p.text(
        Rect::new(hx, hero.y + label_y, sc(200), sc(18)),
        "PING NOW",
        p.fonts.small,
        theme::FAINT,
    );
    let now = if alive {
        fmt::ms(l.now_ms as f64)
    } else {
        "\u{2014}".into()
    };
    let nw = p.text_width(&now, p.fonts.hero);
    let num_r = Rect::new(hx, hero.y + num_y, nw + sc(4), sc(56));
    p.text(num_r, &now, p.fonts.hero, theme::TEXT);
    if alive {
        p.text(
            Rect::new(num_r.right() + sc(4), hero.y + unit_y, sc(40), sc(24)),
            "ms",
            p.fonts.text,
            theme::MUTED,
        );
        // Grade badge.
        let gc = grade_color(l.effective_grade());
        let br = Rect::new(num_r.right() + sc(44), hero.y + badge_y, sc(42), sc(28));
        p.round(br, sc(7), theme::SURFACE_HI, Some(gc));
        p.text_center(br, l.effective_grade().label(), p.fonts.title, gc);
        let vx = br.right() + sc(14);
        let vw = (hero.right() - sc(22) - vx).max(0);
        let verdict = verdict(l);
        p.text(
            Rect::new(vx, br.y, vw, br.h),
            verdict,
            p.fonts.text,
            theme::MUTED,
        );
        // An ellipsized verdict keeps its full text one
        // hover — or one Tab — away.
        if p.text_width(verdict, p.fonts.text) > vw {
            ui.push(Rect::new(vx, br.y, vw, br.h), Act::Info("latency-verdict"));
            ui.tip(verdict);
        }
    } else {
        let vx = num_r.right() + sc(16);
        let vw = (hero.right() - sc(22) - vx).max(0);
        let waiting = if no_replies(l) {
            "No replies \u{2014} check your connection (test pings may be blocked)"
        } else {
            "Waiting for replies from the test servers\u{2026}"
        };
        p.text(
            Rect::new(vx, hero.y + badge_y, vw, sc(28)),
            waiting,
            p.fonts.text,
            theme::WARN,
        );
        if p.text_width(waiting, p.fonts.text) > vw {
            ui.push(
                Rect::new(vx, hero.y + badge_y, vw, sc(28)),
                Act::Info("latency-verdict"),
            );
            ui.tip(waiting);
        }
    }

    // Stats row: five equal tiles.
    let ty = hero.bottom() + gap;
    let th = tile_h;
    let dash = || "\u{2014}".to_string();
    let stats: [(&str, String, &str, COLORREF); 5] = [
        (
            fmt::LATENCY_TILES[0].0,
            if l.idle_ms > 0.0 {
                fmt::ms(l.idle_ms as f64)
            } else {
                dash()
            },
            "ms",
            theme::TEXT,
        ),
        (
            fmt::LATENCY_TILES[1].0,
            if alive {
                fmt::ms(l.extra_ms as f64)
            } else {
                dash()
            },
            "ms",
            if alive {
                grade_color(Grade::from_extra(l.extra_ms))
            } else {
                theme::TEXT
            },
        ),
        (
            fmt::LATENCY_TILES[2].0,
            if alive {
                fmt::ms(l.jitter_ms as f64)
            } else {
                dash()
            },
            "ms",
            theme::TEXT,
        ),
        (
            fmt::LATENCY_TILES[3].0,
            // Once replies have stopped long enough to say
            // so, the loss number is the story (every probe
            // timing out is 100%): a dash hid exactly that.
            if alive || no_replies(l) {
                format!("{:.1}", l.loss_pct)
            } else {
                dash()
            },
            "%",
            if (alive || no_replies(l)) && l.loss_pct >= 2.0 {
                theme::BAD
            } else {
                theme::TEXT
            },
        ),
        (
            fmt::LATENCY_TILES[4].0,
            l.gateway_ms.map(|g| fmt::ms(g as f64)).unwrap_or_else(dash),
            "ms",
            theme::TEXT,
        ),
    ];
    let n = stats.len() as i32;
    for (i, (label, value, unit, color)) in stats.iter().enumerate() {
        // Equal tiles: the leftover pixels spread one per
        // tile instead of all landing on the last one.
        let (tx, tw) = layout::bar_slot(inner, n, i as i32, gap, 0);
        let r = Rect::new(tx, ty, tw, th);
        p.round(r, sc(10), theme::SURFACE, Some(theme::BORDER));
        // A tile explains itself in plain words, on hover
        // and on Tab alike: the meaning lives only in the
        // tooltip, so hover alone left it keyboard-dead.
        ui.push(
            r,
            Act::Info(
                [
                    "latency-tile-0",
                    "latency-tile-1",
                    "latency-tile-2",
                    "latency-tile-3",
                    "latency-tile-4",
                ][i],
            ),
        );
        ui.tip(fmt::LATENCY_TILES[i].1);
        // Label and value centered as one block (16 + 2 gap
        // + 26) in the 64px tile: separate scaled offsets
        // sat the block a pixel low at 125%/175%. The label
        // keeps sc(14) on both sides, not sc(6) at right.
        let label_y = block_top(th, sc(16) + sc(2) + sc(26));
        let value_y = label_y + sc(16) + sc(2);
        p.text(
            Rect::new(r.x + sc(14), r.y + label_y, r.w - sc(28), sc(16)),
            label,
            p.fonts.small,
            theme::FAINT,
        );
        let vw = p.text_width(value, p.fonts.num_big);
        p.text(
            Rect::new(r.x + sc(14), r.y + value_y, vw + 2, sc(26)),
            value,
            p.fonts.num_big,
            *color,
        );
        if value != "\u{2014}" {
            p.text(
                Rect::new(
                    r.x + sc(14) + vw + sc(4),
                    r.y + value_y + sc(4),
                    sc(30),
                    sc(22),
                ),
                unit,
                p.fonts.small,
                theme::MUTED,
            );
        }
    }

    // Graph card, then the Guard row after it in flow —
    // never anchored to the bottom where the tiles could
    // paint over it in a clamped window.
    let gy = ty + th + gap;
    let by = gy + graph_h + gap;
    let bottom_h = guard_h;
    {
        // The Guard row always shows, state included: with
        // rate controls off it used to vanish outright, so
        // a Guard left on read as gone. Disabled it takes
        // no click and no Tab stop, only its tooltip.
        let engine_ok = chrome::engine_ok(snap);
        let gw = p.text_width("Latency Guard", p.fonts.text) + sc(8) + sc(36);
        let gr = Rect::new(inner.x, by, gw, bottom_h);
        if engine_ok {
            chrome::switch_labeled(p, ui, gr, "Latency Guard", l.guard_on, Act::Guard);
            ui.tip("While Focus is on, trims the background budget whenever their traffic raises your ping, and gives it back when the line is clean.");
            // In a clamped window the Guard sits below the
            // fold: record it as a list stop so Tab scrolls
            // it into view instead of wrapping past it.
            ui.list_clip = Some(body);
            ui.list_stops.push(ListStop {
                act: Act::Guard,
                col: 0,
                top: by - top,
                h: bottom_h,
                view_h: inner_h,
                max_scroll: (total - inner_h).max(0),
                slot: 2,
            });
        } else {
            let sr = Rect::new(
                gr.right() - sc(36),
                gr.y + (gr.h - sc(20)) / 2,
                sc(36),
                sc(20),
            );
            chrome::draw_switch(p, ui, sr, l.guard_on, false);
            p.text(
                Rect::new(gr.x, gr.y, (gr.w - sc(36) - sc(8)).max(0), gr.h),
                "Latency Guard",
                p.fonts.text,
                theme::MUTED,
            );
            // The explanation is a Tab stop too, like the
            // tiles: hover alone left it keyboard-dead.
            ui.push_ring(gr, Act::Info("guard-off"), sr);
            ui.tip("Rate controls are off, so the Guard cannot trim anything right now.");
        }
        let status = if !engine_ok {
            if l.guard_on {
                "On, but rate controls are off \u{2014} it cannot trim background traffic right now"
                    .to_string()
            } else {
                "Off \u{2014} and rate controls are off, so it cannot trim background traffic"
                    .to_string()
            }
        } else if !l.guard_on {
            "Off \u{2014} Focus keeps its full background budget".to_string()
        } else if !snap.focus {
            "Works while Focus is on: trims background traffic when it raises your ping".to_string()
        } else if l.guard_mult < 0.995 {
            format!(
                "Protecting ping \u{2014} background trimmed to {}%",
                (l.guard_mult * 100.0).round() as i32
            )
        } else {
            "Watching \u{2014} the line is clean".to_string()
        };
        let status_r = Rect::new(
            gr.right() + sc(16),
            by,
            (inner.right() - gr.right() - sc(16)).max(0),
            bottom_h,
        );
        p.text(status_r, &status, p.fonts.small, theme::MUTED);
        if p.text_width(&status, p.fonts.small) > status_r.w {
            ui.push(status_r, Act::Info("guard-status"));
            ui.tip(status);
        }
    }

    // Graph card fills what is left, or its readable
    // minimum while the view scrolls.
    let gh = graph_h;
    if gh >= sc(90) {
        let gr = Rect::new(inner.x, gy, inner.w, gh);
        p.round(gr, sc(10), theme::SURFACE, Some(theme::BORDER));
        p.text(
            Rect::new(gr.x + sc(16), gr.y + sc(10), sc(240), sc(18)),
            "LAST 2 MINUTES",
            p.fonts.small,
            theme::FAINT,
        );
        // Legend, right. Each swatch centers on its label's
        // rect: a fixed sc(17) top sat it 1.5px high at
        // 125%/175%, where the label box rounds the other way.
        let lx = gr.right() - sc(16) - sc(190);
        let legend_label = Rect::new(lx + sc(16), gr.y + sc(10), sc(60), sc(18));
        p.round(
            Rect::new(lx, 0, sc(10), sc(3)).center_in(legend_label, sc(3)),
            1,
            theme::MUTED,
            None,
        );
        p.text(legend_label, "Idle", p.fonts.small, theme::FAINT);
        let legend_label = Rect::new(lx + sc(80), gr.y + sc(10), sc(110), sc(18));
        p.round(
            Rect::new(lx + sc(64), 0, sc(10), sc(3)).center_in(legend_label, sc(3)),
            1,
            theme::ACCENT,
            None,
        );
        p.text(legend_label, "Under load", p.fonts.small, theme::FAINT);
        let plot = Rect::new(
            gr.x + sc(16),
            gr.y + sc(36),
            gr.w - sc(32),
            gr.h - sc(36) - sc(14),
        );
        graph(p, l, plot);
    }
    ui.clip = None;
    p.restore(saved);
    if scrollable {
        chrome::scrollbar(p, ui, body, total + pad * 2, scroll);
    }
}

fn graph(p: &Paint, l: &LatencySnap, r: Rect) {
    if r.w <= 10 || r.h <= 20 {
        return;
    }
    // A tidy scale: the next step above the highest sample.
    let peak = l
        .ring
        .iter()
        .filter_map(|(_, v, _)| *v)
        .fold(0.0f32, f32::max)
        .max(l.idle_ms * 1.5);
    let steps = [
        20.0, 40.0, 60.0, 100.0, 150.0, 200.0, 300.0, 500.0, 1000.0, 2000.0,
    ];
    let max_ms = steps.iter().copied().find(|&s| s >= peak).unwrap_or(2000.0);
    let y = |ms: f32| r.bottom() - ((ms / max_ms).clamp(0.0, 1.0) * r.h as f32) as i32;
    let lw = p.fonts.s(54);
    for f in [1.0f32, 0.5] {
        let gy = y(max_ms * f);
        p.line(r.x, gy, r.right() - lw, gy, theme::BORDER);
        p.text_right(
            Rect::new(
                r.right() - lw + p.fonts.s(4),
                gy - p.fonts.s(8),
                lw - p.fonts.s(4),
                p.fonts.s(16),
            ),
            &format!("{:.0} ms", max_ms * f),
            p.fonts.small,
            theme::FAINT,
        );
    }
    p.line(r.x, r.bottom(), r.right() - lw, r.bottom(), theme::BORDER);
    let plot_w = r.w - lw;
    if l.idle_ms > 0.0 {
        let by = y(l.idle_ms);
        p.dash_line(r.x, by, r.x + plot_w, by, theme::BORDER_HI);
    }
    if l.ring.is_empty() {
        return;
    }
    // Fixed time axis: newest sample at the right edge, each
    // sample placed by its real age, so the graph scrolls
    // instead of stretching when probes time out and the
    // cycle slows from about half a second to 1.4 s.
    let newest = l.ring.last().map(|(at, _, _)| *at).unwrap_or(0.0);
    // Segments break at timeouts and where load starts or stops,
    // so a line never bridges a gap or changes color mid-run.
    let mut seg: Vec<(i32, i32)> = Vec::new();
    let mut seg_loaded = false;
    let flush = |seg: &mut Vec<(i32, i32)>, loaded: bool| {
        if seg.len() >= 2 {
            p.polyline_aa(
                seg,
                if loaded { theme::ACCENT } else { theme::MUTED },
                if loaded { 2.0 } else { 1.5 },
            );
        } else if seg.len() == 1 {
            p.dot(
                seg[0].0,
                seg[0].1,
                1,
                if loaded { theme::ACCENT } else { theme::MUTED },
            );
        }
        seg.clear();
    };
    for (at, v, loaded) in l.ring.iter() {
        let Some(frac) = crate::core::rate::latency_x_frac(*at, newest) else {
            continue;
        };
        let x = r.x + (frac * (plot_w - 1).max(0) as f64) as i32;
        match v {
            Some(ms) => {
                if *loaded != seg_loaded && !seg.is_empty() {
                    let last = *seg.last().unwrap();
                    flush(&mut seg, seg_loaded);
                    seg.push(last); // join the two runs
                }
                seg_loaded = *loaded;
                seg.push((x, y(*ms)));
            }
            None => {
                flush(&mut seg, seg_loaded);
                // A lost probe: a short red tick on the baseline.
                p.line(x, r.bottom() - p.fonts.s(6), x, r.bottom(), theme::BAD);
            }
        }
    }
    flush(&mut seg, seg_loaded);
}

#[cfg(test)]
mod tests {
    use super::super::super::state::{block_top, sc};
    use super::{no_replies, verdict};
    use crate::core::layout::Rect;
    use crate::model::LatencySnap;

    #[test]
    fn verdict_names_a_high_base_ping_not_a_busy_line() {
        let far = LatencySnap {
            idle_ms: 250.0,
            extra_ms: 2.0,
            now_ms: 252.0,
            ..LatencySnap::default()
        };
        assert_eq!(far.effective_grade(), crate::model::Grade::F);
        assert!(verdict(&far).contains("base ping"), "{}", verdict(&far));
        let busy = LatencySnap {
            idle_ms: 15.0,
            extra_ms: 500.0,
            now_ms: 515.0,
            ..LatencySnap::default()
        };
        assert!(verdict(&busy).contains("busy line"), "{}", verdict(&busy));
        let near = LatencySnap {
            idle_ms: 15.0,
            extra_ms: 2.0,
            now_ms: 17.0,
            ..LatencySnap::default()
        };
        assert!(verdict(&near).contains("Great for gaming"));
    }

    #[test]
    fn waiting_turns_into_no_replies_after_fifteen_seconds() {
        let mut l = LatencySnap::default();
        // Just started probing: honestly waiting.
        assert!(!no_replies(&l));
        l.since_reply_secs = 14.9;
        assert!(!no_replies(&l));
        // Nothing ever answered, long enough: say so.
        l.since_reply_secs = 15.0;
        assert!(no_replies(&l));
        // Answered before, then went quiet: same verdict.
        l.ever_answered = true;
        l.since_reply_secs = 120.0;
        assert!(no_replies(&l));
        // Answering again clears it at once.
        l.probe_alive = true;
        l.since_reply_secs = 0.0;
        assert!(!no_replies(&l));
    }

    #[test]
    fn stat_tile_block_and_legend_swatch_are_dead_center() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            // Tile sc(64), block sc(16)+sc(2)+sc(26): doubled
            // centers agree within the odd pixel (was a full
            // pixel low at 125%/175%).
            let th = sc(64, s);
            let label_y = block_top(th, sc(16, s) + sc(2, s) + sc(26, s));
            let value_y = label_y + sc(16, s) + sc(2, s);
            let block_center2 = label_y + value_y + sc(26, s);
            assert!((block_center2 - th).abs() <= 1, "scale {s}");
            assert!(th - (value_y + sc(26, s)) >= label_y, "scale {s}");
            // Legend swatch sc(3) centered in the label rect
            // (top sc(10), height sc(18)): was 1.5px high at
            // 125%/175% from a fixed sc(17) top.
            let label = Rect::new(0, sc(10, s), sc(60, s), sc(18, s));
            let swatch = Rect::new(0, 0, sc(10, s), sc(3, s)).center_in(label, sc(3, s));
            let swatch_center2 = 2 * swatch.y + swatch.h;
            let label_center2 = 2 * label.y + label.h;
            assert!((swatch_center2 - label_center2).abs() <= 1, "scale {s}");
        }
        // Exact tops: tile unchanged at 100%, a pixel up at
        // 125%/175%; swatch unchanged at 100%.
        assert_eq!(block_top(sc(64, 1.0), sc(44, 1.0)), 10);
        assert_eq!(
            block_top(sc(64, 1.25), sc(16, 1.25) + sc(2, 1.25) + sc(26, 1.25)),
            12
        );
        assert_eq!(
            block_top(sc(64, 1.75), sc(16, 1.75) + sc(2, 1.75) + sc(26, 1.75)),
            17
        );
    }
}
